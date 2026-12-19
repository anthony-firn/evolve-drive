//! Data tools of a spreadsheet: sort, filter, find and replace.
//!
//! Every operation is bounded (a sheet can come from another device or an imported file): sort touches at most
//! `MAX_SORT_CELLS` cells, a filter evaluates at most `MAX_FILTER_CELLS` cells, a search looks at no more than
//! `MAX_FIND_SCAN` cells and `MAX_FIND_BYTES` of their text and returns at most `MAX_FIND_HITS`, a search as you type
//! (`quick`) stops much sooner, and a replacement writes at most `MAX_TEXT_CHARS` characters per cell and
//! `MAX_REPLACE_BYTES` in all. Over the limit the call fails with a clear message before it changes anything (a filter
//! that is too large hides nothing and says so; a quick search says the sheet is large).
//!
//! Sort writes cell inputs and formats (one commit, so one undo step and one set of CRDT operations).
//! Row-relative references (`=B2*C2` in the row being moved, without `$` on the row) follow the row;
//! every other reference keeps pointing at the same address, so `=SUM(D2:D9)` still totals the range.
//!
//! The filter is stored in the layout map: `fl` is `<header row id>.<first column id>.<last column id>` and
//! `fv.<column id>` is the condition of a column. It syncs with the sheet. Hidden rows are computed from the data
//! on every device, never stored, so they follow edits.

use super::*;

pub const MAX_SORT_CELLS: usize = 300_000;
pub const MAX_FILTER_CELLS: usize = 300_000;
pub const MAX_FIND_SCAN: usize = 1_000_000;
/// Most bytes of cell text (stored and shown) one search examines.
pub const MAX_FIND_BYTES: usize = 32 * 1024 * 1024;
/// A search as you type gives up at these sizes; the page then asks for Enter, which searches everything.
pub const QUICK_FIND_SCAN: usize = 100_000;
pub const QUICK_FIND_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_FIND_HITS: usize = 10_000;
/// Most bytes one replacement writes in all.
pub const MAX_REPLACE_BYTES: usize = 32 * 1024 * 1024;
/// Longest replacement text.
pub const MAX_REPLACE_WITH_CHARS: usize = 10_000;
pub const MAX_QUERY_CHARS: usize = 200;
pub const MAX_COND_BYTES: usize = 100_000;
const MAX_COND_VALUES: usize = 10_000;
const MAX_DISTINCT: usize = 1_000;
/// Characters of a cell a search examines, and the longest cell a replacement writes (the size limit of other
/// spreadsheets, and of what a script may write).
pub const MAX_TEXT_CHARS: usize = 50_000;

// ---------------------------------------------------------------- text helpers

fn fold(s: &str) -> String {
    s.chars().take(MAX_TEXT_CHARS).map(|c| c.to_lowercase().next().unwrap_or(c)).collect()
}

/// Char ranges `(start, end)` of the non-overlapping matches of `q` in `text`.
fn matches_in(text: &str, q: &str, case: bool) -> Vec<(usize, usize)> {
    if q.is_empty() {
        return Vec::new();
    }
    let (hay, needle): (String, String) = if case { (text.chars().take(MAX_TEXT_CHARS).collect(), q.to_string()) } else { (fold(text), fold(q)) };
    let nlen = needle.chars().count();
    let byte_to_char: HashMap<usize, usize> = hay.char_indices().enumerate().map(|(i, (b, _))| (b, i)).collect();
    hay.match_indices(needle.as_str()).filter_map(|(b, _)| byte_to_char.get(&b).map(|&i| (i, i + nlen))).collect()
}

#[derive(Debug, Clone, Copy, Default, serde::Deserialize)]
pub struct FindOpts {
    /// match case
    #[serde(default)]
    pub case: bool,
    /// the whole cell must match
    #[serde(default)]
    pub whole: bool,
    /// search the formulas (A1 text) instead of the shown values
    #[serde(default)]
    pub formulas: bool,
    /// a search as you type: stop at `QUICK_FIND_SCAN` cells or `QUICK_FIND_BYTES` and report `large` instead
    #[serde(default)]
    pub quick: bool,
}

fn text_hit(text: &str, q: &str, o: &FindOpts) -> bool {
    if text.is_empty() {
        return false;
    }
    if o.whole {
        if o.case { text == q } else { fold(text) == fold(q) && text.chars().count() <= MAX_TEXT_CHARS }
    } else if o.case {
        text.chars().take(MAX_TEXT_CHARS).collect::<String>().contains(q)
    } else {
        fold(text).contains(&fold(q))
    }
}

// ---------------------------------------------------------------- conditions of a filter

#[derive(Debug, Clone, PartialEq)]
enum Cond {
    /// show only these values (the empty string stands for blank cells)
    In(HashSet<String>),
    Contains(String),
    NotContains(String),
    Begins(String),
    Ends(String),
    Equals(String),
    Empty,
    NotEmpty,
}

fn parse_cond(s: &str) -> Option<Cond> {
    if s.len() > MAX_COND_BYTES {
        return None;
    }
    let (kind, arg) = s.split_once(':')?;
    let text = || (arg.chars().count() <= MAX_QUERY_CHARS).then(|| fold(arg));
    Some(match kind {
        "in" => {
            let v: Vec<String> = serde_json::from_str(arg).ok()?;
            if v.len() > MAX_COND_VALUES {
                return None;
            }
            Cond::In(v.into_iter().collect())
        }
        "ct" => Cond::Contains(text()?),
        "nc" => Cond::NotContains(text()?),
        "bw" => Cond::Begins(text()?),
        "ew" => Cond::Ends(text()?),
        "eq" => Cond::Equals(text()?),
        "em" => Cond::Empty,
        "nm" => Cond::NotEmpty,
        _ => return None,
    })
}

fn cond_ok(c: &Cond, shown: &str) -> bool {
    match c {
        Cond::In(set) => set.contains(shown),
        Cond::Empty => shown.is_empty(),
        Cond::NotEmpty => !shown.is_empty(),
        _ => {
            let f = fold(shown);
            match c {
                Cond::Contains(x) => f.contains(x.as_str()),
                Cond::NotContains(x) => !f.contains(x.as_str()),
                Cond::Begins(x) => f.starts_with(x.as_str()),
                Cond::Ends(x) => f.ends_with(x.as_str()),
                Cond::Equals(x) => f == *x,
                _ => true,
            }
        }
    }
}

// ---------------------------------------------------------------- sort keys

#[derive(Debug, Clone, PartialEq)]
enum SortKey {
    Num(f64),
    Text(String),
    Bool(bool),
    Err(String),
    Blank,
}

fn rank(k: &SortKey) -> u8 {
    match k {
        SortKey::Num(_) => 0,
        SortKey::Text(_) => 1,
        SortKey::Bool(_) => 2,
        SortKey::Err(_) => 3,
        SortKey::Blank => 4,
    }
}

fn cmp_keys(a: &SortKey, b: &SortKey, asc: bool) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    // empty cells go last in both directions
    match (a, b) {
        (SortKey::Blank, SortKey::Blank) => return Equal,
        (SortKey::Blank, _) => return Greater,
        (_, SortKey::Blank) => return Less,
        _ => {}
    }
    let o = match (a, b) {
        (SortKey::Num(x), SortKey::Num(y)) => x.total_cmp(y),
        (SortKey::Text(x), SortKey::Text(y)) => x.cmp(y),
        (SortKey::Bool(x), SortKey::Bool(y)) => x.cmp(y),
        (SortKey::Err(x), SortKey::Err(y)) => x.cmp(y),
        _ => rank(a).cmp(&rank(b)),
    };
    if asc { o } else { o.reverse() }
}

/// `stored` with the references to row `from` (relative ones, on this tab) pointing at row `to`.
fn retarget_row(stored: &str, cur: &str, from: &str, to: &str) -> String {
    let mut p = scan_id(stored);
    let mut hit = false;
    for x in p.iter_mut() {
        if let Id::Ref { tab, row, rabs: false, .. } = x {
            if tab.as_deref().map_or(true, |t| t == cur) && row == from {
                *row = to.to_string();
                hit = true;
            }
        }
    }
    if hit { id_text(&p) } else { stored.to_string() }
}

#[derive(Serialize, Debug, Clone)]
pub struct FilterInfo {
    /// header row, first and last column
    pub range: [usize; 3],
    /// `[column, condition]`
    pub conds: Vec<(usize, String)>,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Hit {
    pub tab: String,
    pub r: usize,
    pub c: usize,
}

#[derive(Serialize, Debug, Clone)]
pub struct FindResult {
    pub hits: Vec<Hit>,
    /// more matches than `MAX_FIND_HITS`
    pub more: bool,
    /// a quick search stopped because the sheet is large (no hits): search again without `quick`
    pub large: bool,
}

#[derive(Serialize, Debug, Clone, Default)]
pub struct ReplaceResult {
    pub replaced: usize,
    /// matches that were the result of a formula (only "search formulas" can change those)
    pub skipped: usize,
    /// matches only in how a value is shown (a number or date format), not in what was typed: left alone
    pub shown: usize,
    /// matching cells longer than `MAX_TEXT_CHARS`: left alone, never cut
    pub long: usize,
}

impl SheetDoc {
    /// The shown text of a cell (as `view` shows it).
    fn shown_text(&self, h: &TabH, model: &Model<'static>, fm: &TabFmt, lay: &Layouts, t: &TabLayout, ix: usize, r: usize, c: usize) -> String {
        let key = format!("{}.{}", t.rows[r], t.cols[c]);
        let raw = vstr(h.cells.get(&key)).unwrap_or_default();
        if raw.is_empty() {
            return String::new();
        }
        let p = fm.cells.get(&key);
        let nf = p.and_then(|p| p.nf.as_deref()).unwrap_or("");
        if nf == "txt" {
            return if raw.starts_with('=') { id_to_a1(&raw, &t.id, lay) } else { raw };
        }
        display(model, ix as u32, r as i32 + 1, c as i32 + 1, nf, p.and_then(|p| p.dp)).0
    }

    // ---------------------------------------------------------------- sort

    /// Sorts the rows `r0..=r1` of the columns `c0..=c1` by column `key` (inside the range). `header`: the first row
    /// of the range stays where it is. Returns how many rows moved. Blank cells go last, numbers before text.
    pub fn sort_range(&mut self, tab: &str, r0: usize, c0: usize, r1: usize, c1: usize, key: usize, asc: bool, header: bool) -> Result<usize> {
        let ix = self.tab_ix(tab)?;
        self.ensure_model()?;
        self.ensure_fmt(tab)?;
        let t = self.layout.as_ref().unwrap().1.tabs[ix].clone();
        if t.rows.is_empty() || t.cols.is_empty() || r0 > r1 || c0 > c1 {
            return err("nothing to sort");
        }
        let (r1, c1) = (r1.min(t.rows.len() - 1), c1.min(t.cols.len() - 1));
        if r0 > r1 || c0 > c1 || !(c0..=c1).contains(&key) {
            return err("the sort column must be inside the range");
        }
        if (r1 - r0 + 1).saturating_mul(c1 - c0 + 1) > MAX_SORT_CELLS {
            return err("that range is too large to sort at once (300,000 cells)");
        }
        if resolve_merges(&self.fmts[tab].1, &t).iter().any(|(_, m)| m.r0 <= r1 && m.r1 >= r0 && m.c0 <= c1 && m.c1 >= c0) {
            return err("a range with merged cells cannot be sorted: unmerge them first");
        }
        let s0 = r0 + usize::from(header);
        if s0 >= r1 {
            return Ok(0);
        }
        let h = tab_handles(&self.doc, tab)?;
        let model = &self.calc.as_ref().unwrap().1;
        let keys: Vec<SortKey> = (s0..=r1)
            .map(|r| {
                let (si, row, col) = (ix as u32, r as i32 + 1, key as i32 + 1);
                match model.get_cell_value_by_index(si, row, col) {
                    Ok(CellValue::Number(n)) => SortKey::Num(n),
                    Ok(CellValue::Boolean(b)) => SortKey::Bool(b),
                    Ok(CellValue::String(s)) => {
                        if matches!(model.get_cell_type(si, row, col), Ok(CellType::ErrorValue)) { SortKey::Err(s) } else { SortKey::Text(fold(&s)) }
                    }
                    _ => SortKey::Blank,
                }
            })
            .collect();
        let mut perm: Vec<usize> = (0..keys.len()).collect();
        perm.sort_by(|&a, &b| cmp_keys(&keys[a], &keys[b], asc)); // stable: equal keys keep their order
        if perm.iter().enumerate().all(|(i, &p)| i == p) {
            return Ok(0);
        }
        // read everything first, then write
        struct Moved {
            key: String,
            raw: Option<String>,
            props: CellP,
        }
        let mut writes: Vec<Moved> = Vec::new();
        let mut moved_rows = 0;
        for (i, &p) in perm.iter().enumerate() {
            if i == p {
                continue;
            }
            moved_rows += 1;
            let (dst, src) = (s0 + i, s0 + p);
            for c in c0..=c1 {
                let skey = format!("{}.{}", t.rows[src], t.cols[c]);
                let raw = vstr(h.cells.get(&skey)).filter(|s| !s.is_empty());
                let raw = raw.map(|s| if s.starts_with('=') && s.contains(OPEN) { retarget_row(&s, tab, &t.rows[src], &t.rows[dst]) } else { s });
                writes.push(Moved { key: format!("{}.{}", t.rows[dst], t.cols[c]), raw, props: self.props_of(tab, &skey) });
            }
        }
        for w in &writes {
            match &w.raw {
                Some(v) => {
                    if vstr(h.cells.get(&w.key)).as_deref() != Some(v.as_str()) {
                        h.cells.insert(&w.key, v.as_str())?;
                    }
                }
                None => {
                    if h.cells.get(&w.key).is_some() {
                        h.cells.delete(&w.key)?;
                    }
                }
            }
            Self::write_cell(&h, &w.key, &w.props)?;
        }
        self.finish_edit(false, true);
        Ok(moved_rows)
    }

    // ---------------------------------------------------------------- filter

    /// The bounding block of data around a cell: `(first row, first column, last row, last column)`, found by
    /// following runs of non-empty rows and columns. Used to pick what a filter covers.
    pub fn data_region(&mut self, tab: &str, row: usize, col: usize) -> Result<(usize, usize, usize, usize)> {
        let ix = self.tab_ix(tab)?;
        let h = tab_handles(&self.doc, tab)?;
        let t = &self.lay().tabs[ix];
        let mut cells: Vec<(usize, usize)> = Vec::new();
        let mut scanned = 0usize;
        let mut over = false;
        h.cells.for_each(|k, v| {
            scanned += 1;
            if scanned > MAX_FIND_SCAN {
                over = true;
                return;
            }
            if matches!(v, ValueOrContainer::Value(LoroValue::String(s)) if !s.is_empty()) {
                if let Some((r, c)) = k.split_once('.') {
                    if let (Some(&r), Some(&c)) = (t.row_ix.get(r), t.col_ix.get(c)) {
                        cells.push((r, c));
                    }
                }
            }
        });
        if over {
            return err("this sheet is too large to find its data region");
        }
        let rows: HashSet<usize> = cells.iter().map(|x| x.0).collect();
        if !rows.contains(&row) {
            return err("select a cell inside your data");
        }
        let (mut a, mut b) = (row, row);
        while a > 0 && rows.contains(&(a - 1)) {
            a -= 1;
        }
        while rows.contains(&(b + 1)) {
            b += 1;
        }
        let cols: HashSet<usize> = cells.iter().filter(|x| (a..=b).contains(&x.0)).map(|x| x.1).collect();
        let (mut x, mut y) = (col, col);
        if !cols.contains(&col) {
            // the cell is empty: use the whole block
            x = *cols.iter().min().unwrap_or(&col);
            y = *cols.iter().max().unwrap_or(&col);
        } else {
            while x > 0 && cols.contains(&(x - 1)) {
                x -= 1;
            }
            while cols.contains(&(y + 1)) {
                y += 1;
            }
        }
        Ok((a, x, b, y))
    }

    /// Sets the filter: `header` row, columns `c0..=c1`. Conditions of an earlier filter are dropped.
    pub fn set_filter(&mut self, tab: &str, header: usize, c0: usize, c1: usize) -> Result<()> {
        let ix = self.tab_ix(tab)?;
        let t = self.lay().tabs[ix].clone();
        if c0 > c1 || c1 >= t.cols.len() || header >= t.rows.len() {
            return err("that range is outside the sheet");
        }
        let h = tab_handles(&self.doc, tab)?;
        Self::drop_filter_keys(&h)?;
        h.lp.insert("fl", format!("{}.{}.{}", t.rows[header], t.cols[c0], t.cols[c1]).as_str())?;
        self.gen += 1;
        self.commit_same_layout();
        Ok(())
    }

    fn drop_filter_keys(h: &TabH) -> Result<()> {
        let mut old = Vec::new();
        h.lp.for_each(|k, _| {
            if k == "fl" || k.starts_with("fv.") {
                old.push(k.to_string());
            }
        });
        for k in old {
            h.lp.delete(&k)?;
        }
        Ok(())
    }

    pub fn clear_filter(&mut self, tab: &str) -> Result<()> {
        self.tab_ix(tab)?;
        Self::drop_filter_keys(&tab_handles(&self.doc, tab)?)?;
        self.gen += 1;
        self.commit_same_layout();
        Ok(())
    }

    /// Sets the condition of one column of the filter: `in:["a","b"]`, `ct:x` (contains), `nc:`, `bw:`, `ew:`, `eq:`,
    /// `em:`, `nm:`; empty text removes it.
    pub fn set_filter_condition(&mut self, tab: &str, col: usize, cond: &str) -> Result<()> {
        let ix = self.tab_ix(tab)?;
        self.ensure_fmt(tab)?;
        let t = self.lay().tabs[ix].clone();
        let Some(def) = self.fmts[tab].1.filter.clone() else { return err("there is no filter on this tab") };
        let (Some(&c0), Some(&c1)) = (t.col_ix.get(&def[1]), t.col_ix.get(&def[2])) else { return err("the filter is damaged") };
        let (c0, c1) = (c0.min(c1), c0.max(c1));
        if !(c0..=c1).contains(&col) {
            return err("that column is not in the filter");
        }
        if !cond.is_empty() && parse_cond(cond).is_none() {
            return err("that filter condition is not valid or is too large");
        }
        let h = tab_handles(&self.doc, tab)?;
        let k = format!("fv.{}", t.cols[col]);
        if cond.is_empty() {
            if h.lp.get(&k).is_some() {
                h.lp.delete(&k)?;
            }
        } else {
            h.lp.insert(&k, cond)?;
        }
        self.gen += 1;
        self.commit_same_layout();
        Ok(())
    }

    /// The filter and its conditions in positions (None without a filter).
    pub fn filter_info(&mut self, tab: &str) -> Result<Option<FilterInfo>> {
        let ix = self.tab_ix(tab)?;
        self.ensure_fmt(tab)?;
        let t = &self.layout.as_ref().unwrap().1.tabs[ix];
        let f = &self.fmts[tab].1;
        let Some(def) = &f.filter else { return Ok(None) };
        let (Some(&hr), Some(&a), Some(&b)) = (t.row_ix.get(&def[0]), t.col_ix.get(&def[1]), t.col_ix.get(&def[2])) else { return Ok(None) };
        let mut conds: Vec<(usize, String)> = f.fconds.iter().filter_map(|(id, s)| Some((*t.col_ix.get(id)?, s.clone()))).collect();
        conds.sort();
        Ok(Some(FilterInfo { range: [hr, a.min(b), a.max(b)], conds }))
    }

    /// Distinct shown values in the data rows of a filter column with their counts, most `MAX_DISTINCT`.
    pub fn filter_values(&mut self, tab: &str, col: usize) -> Result<(Vec<(String, usize)>, bool)> {
        let Some(info) = self.filter_info(tab)? else { return err("there is no filter on this tab") };
        if !(info.range[1]..=info.range[2]).contains(&col) {
            return err("that column is not in the filter");
        }
        let ix = self.tab_ix(tab)?;
        self.ensure_model()?;
        let t = self.layout.as_ref().unwrap().1.tabs[ix].clone();
        if col >= t.cols.len() || info.range[0] >= t.rows.len() {
            return err("the filter is damaged");
        }
        let last = self.last_data_row(tab, &t, info.range[0], info.range[1], info.range[2])?;
        let h = tab_handles(&self.doc, tab)?;
        let lay = &self.layout.as_ref().unwrap().1;
        let model = &self.calc.as_ref().unwrap().1;
        let fm = &self.fmts[tab].1;
        let mut count: HashMap<String, usize> = HashMap::new();
        let mut more = false;
        for r in info.range[0] + 1..=last.min(t.rows.len().saturating_sub(1)) {
            let d = self.shown_text(&h, model, fm, lay, &t, ix, r, col);
            if count.len() >= MAX_DISTINCT && !count.contains_key(&d) {
                more = true;
                continue;
            }
            *count.entry(d).or_default() += 1;
        }
        let mut v: Vec<(String, usize)> = count.into_iter().collect();
        v.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()).then(a.0.cmp(&b.0)));
        Ok((v, more))
    }

    /// Last row of the filter's data: the run of rows below the header that have content in the columns `c0..=c1`
    /// (the first empty row ends it, so a total below a blank row is not filtered).
    fn last_data_row(&mut self, tab: &str, t: &TabLayout, header: usize, c0: usize, c1: usize) -> Result<usize> {
        let h = tab_handles(&self.doc, tab)?;
        let mut rows: HashSet<usize> = HashSet::new();
        h.cells.for_each(|k, v| {
            if matches!(v, ValueOrContainer::Value(LoroValue::String(s)) if !s.is_empty()) {
                if let Some((r, c)) = k.split_once('.') {
                    if let (Some(&r), Some(&c)) = (t.row_ix.get(r), t.col_ix.get(c)) {
                        if (c0..=c1).contains(&c) && r > header {
                            rows.insert(r);
                        }
                    }
                }
            }
        });
        let mut last = header;
        while rows.contains(&(last + 1)) {
            last += 1;
        }
        Ok(last)
    }

    /// `(filter range, columns with a condition, rows hidden by the filter, too large to apply)`.
    pub(super) fn filter_state(&mut self, tab: &str) -> Result<(Option<[usize; 3]>, Vec<usize>, Vec<usize>, bool)> {
        let Some(info) = self.filter_info(tab)? else { return Ok((None, Vec::new(), Vec::new(), false)) };
        let ix = self.tab_ix(tab)?;
        let t = self.layout.as_ref().unwrap().1.tabs[ix].clone();
        let conds: Vec<(usize, Cond)> = info.conds.iter().filter(|(c, _)| (info.range[1]..=info.range[2]).contains(c)).filter_map(|(c, s)| Some((*c, parse_cond(s)?))).collect();
        let range = Some(info.range);
        let fcols: Vec<usize> = conds.iter().map(|x| x.0).collect();
        if conds.is_empty() {
            return Ok((range, fcols, Vec::new(), false));
        }
        let last = self.last_data_row(tab, &t, info.range[0], info.range[1], info.range[2])?;
        let rows = last.saturating_sub(info.range[0]);
        if rows.saturating_mul(conds.len()) > MAX_FILTER_CELLS {
            return Ok((range, fcols, Vec::new(), true));
        }
        self.ensure_model()?;
        let h = tab_handles(&self.doc, tab)?;
        let lay = &self.layout.as_ref().unwrap().1;
        let model = &self.calc.as_ref().unwrap().1;
        let fm = &self.fmts[tab].1;
        let mut hidden = Vec::new();
        for r in info.range[0] + 1..=last {
            if !conds.iter().all(|(c, cond)| cond_ok(cond, &self.shown_text(&h, model, fm, lay, &t, ix, r, *c))) {
                hidden.push(r);
            }
        }
        Ok((range, fcols, hidden, false))
    }

    // ---------------------------------------------------------------- find and replace

    /// Cells matching `query`, in tab order then row by row. `tab`: one tab, or all tabs when None.
    pub fn find(&mut self, tab: Option<&str>, query: &str, o: &FindOpts) -> Result<FindResult> {
        if query.chars().count() > MAX_QUERY_CHARS {
            return err("the search text is too long (200 characters)");
        }
        if query.is_empty() {
            return Ok(FindResult { hits: Vec::new(), more: false, large: false });
        }
        let (max_cells, max_bytes) = if o.quick { (QUICK_FIND_SCAN, QUICK_FIND_BYTES) } else { (MAX_FIND_SCAN, MAX_FIND_BYTES) };
        self.ensure_model()?;
        self.ensure_layout();
        let tabs: Vec<TabLayout> = match tab {
            Some(id) => vec![self.lay().by_id(id).cloned().ok_or_else(|| Error("tab not found".into()))?],
            None => self.lay().tabs.clone(),
        };
        let mut hits = Vec::new();
        let mut more = false;
        let (mut scanned, mut bytes) = (0usize, 0usize);
        for t in &tabs {
            let ix = self.tab_ix(&t.id)?;
            self.ensure_fmt(&t.id)?;
            let h = tab_handles(&self.doc, &t.id)?;
            let lay = &self.layout.as_ref().unwrap().1;
            let model = &self.calc.as_ref().unwrap().1;
            let fm = &self.fmts[&t.id].1;
            let mut found: Vec<(usize, usize)> = Vec::new();
            let mut over = false;
            h.cells.for_each(|k, v| {
                if over {
                    return;
                }
                scanned += 1;
                if scanned > max_cells {
                    over = true;
                    return;
                }
                let ValueOrContainer::Value(LoroValue::String(raw)) = v else { return };
                if raw.is_empty() {
                    return;
                }
                let Some((r, c)) = k.split_once('.') else { return };
                let (Some(&r), Some(&c)) = (t.row_ix.get(r), t.col_ix.get(c)) else { return };
                let text = if o.formulas {
                    if raw.starts_with('=') { id_to_a1(&raw, &t.id, lay) } else { raw.to_string() }
                } else {
                    self.shown_text(&h, model, fm, lay, t, ix, r, c)
                };
                bytes = bytes.saturating_add(raw.len() + text.len());
                if bytes > max_bytes {
                    over = true;
                    return;
                }
                if text_hit(&text, query, o) {
                    found.push((r, c));
                }
            });
            if over {
                if o.quick {
                    return Ok(FindResult { hits: Vec::new(), more: false, large: true });
                }
                return err(if scanned > max_cells {
                    "this sheet is too large to search (1,000,000 cells)"
                } else {
                    "this sheet holds too much text to search at once (32 MB)"
                });
            }
            found.sort_unstable();
            for (r, c) in found {
                if hits.len() >= MAX_FIND_HITS {
                    more = true;
                    break;
                }
                hits.push(Hit { tab: t.id.clone(), r, c });
            }
        }
        Ok(FindResult { hits, more, large: false })
    }

    /// Replaces in the cells that match: all of them, or only `only` (tab, row, col). One undo step.
    ///
    /// Without "search formulas" a match is found in the shown text but replaced in what was typed. A match only in the
    /// shown text (a number or date format) is left alone and counted in `shown`; a cell longer than `MAX_TEXT_CHARS`
    /// is left alone and counted in `long` (it is never cut). A result longer than `MAX_TEXT_CHARS` in any cell, or more
    /// than `MAX_REPLACE_BYTES` in all, fails before anything is written.
    pub fn replace(&mut self, tab: Option<&str>, query: &str, with: &str, o: &FindOpts, only: Option<(&str, usize, usize)>) -> Result<ReplaceResult> {
        let with_chars = with.chars().count();
        if with_chars > MAX_REPLACE_WITH_CHARS {
            return err("the replacement text is too long (10,000 characters)");
        }
        let o = &FindOpts { quick: false, ..*o };
        let found = self.find(tab, query, o)?;
        if found.more && only.is_none() {
            return err("too many matches to replace at once (10,000): narrow the search");
        }
        let (mut res, mut edits, mut bytes) = (ReplaceResult::default(), Vec::new(), 0usize);
        for hit in found.hits.iter().filter(|h| only.map_or(true, |(t, r, c)| h.tab == t && h.r == r && h.c == c)) {
            let input = self.input(&hit.tab, hit.r, hit.c)?;
            if input.starts_with('=') && !o.formulas {
                res.skipped += 1;
                continue;
            }
            let new = if o.whole {
                with.to_string()
            } else {
                if input.chars().count() > MAX_TEXT_CHARS {
                    res.long += 1;
                    continue;
                }
                let chars: Vec<char> = input.chars().collect();
                let at = matches_in(&input, query, o.case);
                if at.is_empty() {
                    res.shown += 1;
                    continue;
                }
                let cut: usize = at.iter().map(|(a, b)| b - a).sum();
                if chars.len() - cut + at.len() * with_chars > MAX_TEXT_CHARS {
                    let name = self.lay().by_id(&hit.tab).map(|t| t.name.clone()).unwrap_or_default();
                    return err(&format!("replacing would make {name}!{}{} longer than 50,000 characters: nothing was changed", col_name(hit.c), hit.r + 1));
                }
                let mut out = String::new();
                let mut from = 0;
                for (a, b) in at {
                    out.extend(&chars[from..a]);
                    out.push_str(with);
                    from = b;
                }
                out.extend(&chars[from..]);
                out
            };
            bytes = bytes.saturating_add(new.len());
            if bytes > MAX_REPLACE_BYTES {
                return err("replacing would write more than 32 MB at once: nothing was changed (narrow the search)");
            }
            if new != input {
                edits.push((hit.tab.clone(), hit.r, hit.c, new));
            }
        }
        res.replaced = edits.len();
        self.set_many(&edits)?;
        Ok(res)
    }

    /// Writes many cell inputs in several tabs with one commit (one undo step).
    pub fn set_many(&mut self, edits: &[(String, usize, usize, String)]) -> Result<()> {
        if edits.is_empty() {
            return Ok(());
        }
        let mut need: HashMap<String, (usize, usize)> = HashMap::new();
        self.ensure_layout();
        {
            let lay = &self.layout.as_ref().unwrap().1;
            for (tab, r, c, text) in edits {
                let e = need.entry(tab.clone()).or_insert((0, 0));
                e.0 = e.0.max(r + 1);
                e.1 = e.1.max(c + 1);
                if text.starts_with('=') {
                    for (t, (r, c)) in needed_sizes(text, tab, lay) {
                        let e = need.entry(t).or_insert((0, 0));
                        e.0 = e.0.max(r);
                        e.1 = e.1.max(c);
                    }
                }
            }
        }
        for (t, (r, c)) in &need {
            self.grow(t, *r, *c)?;
        }
        self.ensure_layout();
        let lay = self.layout.as_ref().unwrap().1.clone();
        for (tab, r, c, text) in edits {
            let t = lay.by_id(tab).ok_or_else(|| Error("tab not found".into()))?;
            let h = tab_handles(&self.doc, tab)?;
            let key = format!("{}.{}", t.rows[*r], t.cols[*c]);
            if text.is_empty() {
                if h.cells.get(&key).is_some() {
                    h.cells.delete(&key)?;
                }
            } else {
                let stored = if text.starts_with('=') { a1_to_stored(text, tab, &lay) } else { text.clone() };
                h.cells.insert(&key, stored.as_str())?;
            }
        }
        self.commit_same_layout();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flush(from: &mut SheetDoc, to: &mut SheetDoc) {
        while let Some(u) = from.prepare_update().unwrap() {
            to.import(&u).unwrap();
            from.ack();
        }
    }
    fn pair() -> (SheetDoc, SheetDoc, String) {
        let mut a = SheetDoc::create("Sheet1").unwrap();
        let mut b = SheetDoc::empty();
        flush(&mut a, &mut b);
        let tab = a.tabs()[0].id.clone();
        (a, b, tab)
    }
    fn col(s: &mut SheetDoc, tab: &str, c: usize, n: usize) -> Vec<String> {
        (0..n).map(|r| s.values(tab).unwrap().get(r).and_then(|x| x.get(c)).cloned().unwrap_or_default()).collect()
    }
    /// Header, then fruit / quantity / total (=B*C relative to the row), and a total row below.
    fn table(s: &mut SheetDoc, tab: &str) {
        let rows = [["Item", "Qty", "Price", "Total"], ["pear", "3", "2", "=B2*C2"], ["Apple", "10", "1", "=B3*C3"], ["fig", "", "5", "=B4*C4"], ["banana", "7", "3", "=B5*C5"]];
        for (r, row) in rows.iter().enumerate() {
            for (c, t) in row.iter().enumerate() {
                s.set_cell(tab, r, c, t).unwrap();
            }
        }
        s.set_cell(tab, 6, 3, "=SUM(D2:D5)").unwrap();
        s.set_cell(tab, 6, 0, "=A3").unwrap();
    }

    #[test]
    fn sort_with_header_blanks_last_and_formulas() {
        let (mut a, mut b, tab) = pair();
        table(&mut a, &tab);
        a.format_range(&tab, 3, 0, 3, 0, "set:bg:#ff0000").unwrap(); // the fig row's colour travels with it
        // quantity ascending: blank last, header stays
        assert_eq!(a.sort_range(&tab, 0, 0, 4, 3, 1, true, true).unwrap(), 3);
        assert_eq!(col(&mut a, &tab, 0, 5), ["Item", "pear", "banana", "Apple", "fig"]);
        // the row's own formula follows the row: pear is still 3 x 2
        assert_eq!(col(&mut a, &tab, 3, 5), ["Total", "6", "21", "10", "0"]);
        assert_eq!(a.input(&tab, 1, 3).unwrap(), "=B2*C2");
        // the total keeps summing the whole range; a reference from outside keeps its address
        assert_eq!(a.values(&tab).unwrap()[6][3], "37");
        assert_eq!(a.input(&tab, 6, 0).unwrap(), "=A3");
        assert_eq!(a.values(&tab).unwrap()[6][0], "banana");
        // the format moved with the data
        let v = a.view(&tab, 4, 5, 0, 1).unwrap();
        assert_eq!(v[0][0].p.as_ref().and_then(|p| p.bg.clone()).as_deref(), Some("#ff0000"));
        // descending text, case-insensitive; one undo step puts everything back
        a.sort_range(&tab, 0, 0, 4, 3, 0, false, true).unwrap();
        assert_eq!(col(&mut a, &tab, 0, 5), ["Item", "pear", "fig", "banana", "Apple"]);
        assert!(a.undo().unwrap());
        assert_eq!(col(&mut a, &tab, 0, 5), ["Item", "pear", "banana", "Apple", "fig"]);
        // the other device converges to the same sheet
        flush(&mut a, &mut b);
        assert_eq!(a.values(&tab).unwrap(), b.values(&tab).unwrap());
        // without a header the header row sorts too (text after numbers)
        a.sort_range(&tab, 0, 0, 4, 0, 0, true, false).unwrap();
        assert_eq!(col(&mut a, &tab, 0, 5), ["Apple", "banana", "fig", "Item", "pear"]);
    }

    #[test]
    fn sort_partial_columns_leaves_the_others_and_is_bounded() {
        let (mut a, _b, tab) = pair();
        for (r, v) in ["c", "a", "b"].iter().enumerate() {
            a.set_cell(&tab, r, 0, v).unwrap();
            a.set_cell(&tab, r, 1, &format!("n{r}")).unwrap();
        }
        a.sort_range(&tab, 0, 0, 2, 0, 0, true, false).unwrap();
        assert_eq!(col(&mut a, &tab, 0, 3), ["a", "b", "c"]);
        assert_eq!(col(&mut a, &tab, 1, 3), ["n0", "n1", "n2"]);
        // merged cells, a key outside the range and hostile sizes are refused, never a panic
        a.merge(&tab, 0, 3, 1, 4, "all").unwrap();
        assert!(a.sort_range(&tab, 0, 0, 2, 4, 0, true, false).is_err());
        assert!(a.sort_range(&tab, 0, 0, 2, 0, 5, true, false).is_err());
        a.ensure_size(&tab, 20_000, 26).unwrap();
        assert!(a.sort_range(&tab, 0, 0, 99_999, 701, 0, true, false).unwrap_err().0.contains("too large"));
        assert!(a.sort_range(&tab, 5, 5, 1, 1, 5, true, false).is_err());
        assert_eq!(a.sort_range(&tab, 0, 0, 0, 0, 0, true, true).unwrap(), 0);
    }

    #[test]
    fn filter_hides_rows_in_the_view_only_and_syncs() {
        let (mut a, mut b, tab) = pair();
        table(&mut a, &tab);
        let (r0, c0, r1, c1) = a.data_region(&tab, 2, 1).unwrap();
        assert_eq!((r0, c0, r1, c1), (0, 0, 4, 3)); // the total row below the blank row is another block
        assert!(a.data_region(&tab, 5, 0).is_err());
        a.set_filter(&tab, 0, 0, 3).unwrap();
        a.set_filter_condition(&tab, 0, r#"in:["pear","fig"]"#).unwrap();
        let s = a.tab_size(&tab).unwrap();
        assert_eq!((s.flt, s.fcols.clone(), s.fh.clone()), (Some([0, 0, 3]), vec![0], vec![2, 4]));
        // data is untouched
        assert_eq!(a.input(&tab, 2, 0).unwrap(), "Apple");
        // the other device sees the same filter and the same hidden rows
        flush(&mut a, &mut b);
        assert_eq!(b.tab_size(&tab).unwrap().fh, vec![2, 4]);
        // the values list, text conditions, and edits that change what matches
        let (vals, more) = a.filter_values(&tab, 0).unwrap();
        assert!(!more);
        assert_eq!(vals.iter().map(|v| v.0.as_str()).collect::<Vec<_>>(), ["Apple", "banana", "fig", "pear"]);
        a.set_filter_condition(&tab, 0, "ct:AN").unwrap();
        assert_eq!(a.tab_size(&tab).unwrap().fh, vec![1, 2, 3]);
        a.set_cell(&tab, 2, 0, "Mango").unwrap();
        assert_eq!(a.tab_size(&tab).unwrap().fh, vec![1, 3]);
        // clearing from the other device clears it here
        flush(&mut a, &mut b);
        b.clear_filter(&tab).unwrap();
        flush(&mut b, &mut a);
        let s = a.tab_size(&tab).unwrap();
        assert_eq!((s.flt, s.fh), (None, vec![]));
        assert_eq!(a.input(&tab, 2, 0).unwrap(), "Mango");
    }

    #[test]
    fn filter_is_bounded_and_hostile_conditions_are_ignored() {
        let (mut a, _b, tab) = pair();
        a.ensure_size(&tab, 5000, 3).unwrap();
        for r in 0..5000 {
            a.set_cell(&tab, r, 0, if r % 2 == 0 { "x" } else { "y" }).unwrap();
        }
        a.set_filter(&tab, 0, 0, 2).unwrap();
        assert!(a.set_filter(&tab, 0, 2, 1).is_err());
        assert!(a.set_filter(&tab, 99_999, 0, 1).is_err());
        assert!(a.set_filter_condition(&tab, 5, "ct:x").is_err());
        assert!(a.set_filter_condition(&tab, 0, "nonsense").is_err());
        assert!(a.set_filter_condition(&tab, 0, &format!("ct:{}", "x".repeat(300))).is_err());
        assert!(a.set_filter_condition(&tab, 0, &format!("in:[{}]", "\"a\",".repeat(MAX_COND_VALUES + 1) + "\"b\"")).is_err());
        a.set_filter_condition(&tab, 0, "eq:x").unwrap();
        assert_eq!(a.tab_size(&tab).unwrap().fh.len(), 2500);
        // a condition written straight into the document by another device is read with the same checks
        let h = tab_handles(&a.doc, &tab).unwrap();
        let t = a.lay().tabs[0].clone();
        h.lp.insert(&format!("fv.{}", t.cols[1]), "zz:bad").unwrap();
        h.lp.insert(&format!("fv.{}", t.cols[2]), "x".repeat(MAX_COND_BYTES + 1).as_str()).unwrap();
        h.lp.insert("fl", "not.ids!").unwrap();
        a.doc.commit();
        a.gen += 1;
        assert_eq!(a.tab_size(&tab).unwrap().flt, None);
        // too many cells to evaluate: nothing is hidden and the sheet says so
        let mut c = SheetDoc::create("S").unwrap();
        let t2 = c.tabs()[0].id.clone();
        c.ensure_size(&t2, 100_000, 4).unwrap();
        peer(&mut c, &t2, 100_000);
        c.set_filter(&t2, 0, 0, 3).unwrap();
        for k in 0..4 {
            c.set_filter_condition(&t2, k, "nm:").unwrap();
        }
        let s = c.tab_size(&t2).unwrap();
        assert!(s.fover && s.fh.is_empty());
    }

    /// Fills column 0..4 of the first `n` rows with text without going through the slow single-cell path.
    fn peer(s: &mut SheetDoc, tab: &str, n: usize) {
        let h = tab_handles(&s.doc, tab).unwrap();
        let t = s.lay().tabs[0].clone();
        for r in 0..n {
            for c in 0..4 {
                h.cells.insert(&format!("{}.{}", t.rows[r], t.cols[c]), "v").unwrap();
            }
        }
        s.doc.commit();
        s.gen += 1;
    }

    #[test]
    fn find_and_replace_options_scopes_and_one_undo() {
        let (mut a, mut b, tab) = pair();
        table(&mut a, &tab);
        let t2 = a.add_tab("Other").unwrap();
        a.set_cell(&t2, 0, 0, "APPLE pie").unwrap();
        a.set_cell(&t2, 1, 0, "=A1&\"!\"").unwrap();
        let o = FindOpts::default();
        let hits = |s: &mut SheetDoc, tab: Option<&str>, q: &str, o: &FindOpts| s.find(tab, q, o).unwrap().hits.iter().map(|h| (h.tab.clone(), h.r, h.c)).collect::<Vec<_>>();
        // this tab, case-insensitive: the Apple cell and the formula that shows Apple
        assert_eq!(hits(&mut a, Some(&tab), "apple", &o), [(tab.clone(), 2, 0), (tab.clone(), 6, 0)]);
        assert_eq!(hits(&mut a, None, "apple", &o).len(), 4);
        assert_eq!(hits(&mut a, Some(&tab), "apple", &FindOpts { case: true, ..o }).len(), 0);
        assert_eq!(hits(&mut a, Some(&tab), "Apple", &FindOpts { case: true, ..o }).len(), 2);
        assert_eq!(hits(&mut a, Some(&tab), "pple", &FindOpts { whole: true, ..o }).len(), 0);
        assert_eq!(hits(&mut a, Some(&tab), "APPLE", &FindOpts { whole: true, ..o }).len(), 2);
        // formulas: search the A1 text
        assert_eq!(hits(&mut a, Some(&tab), "B2*C2", &FindOpts { formulas: true, ..o }), [(tab.clone(), 1, 3)]);
        assert_eq!(hits(&mut a, Some(&tab), "B2*C2", &o).len(), 0);
        assert!(a.find(Some(&tab), "", &o).unwrap().hits.is_empty());
        // replace all in all tabs: constants change, a formula result is skipped
        let before = a.can_undo();
        let r = a.replace(None, "apple", "Plum", &o, None).unwrap();
        assert_eq!((r.replaced, r.skipped), (2, 2));
        assert_eq!(a.input(&tab, 2, 0).unwrap(), "Plum");
        assert_eq!(a.input(&t2, 0, 0).unwrap(), "Plum pie");
        assert_eq!(a.values(&t2).unwrap()[1][0], "Plum pie!");
        assert!(before);
        // one undo step for the whole replacement, on both tabs
        assert!(a.undo().unwrap());
        assert_eq!(a.input(&tab, 2, 0).unwrap(), "Apple");
        assert_eq!(a.input(&t2, 0, 0).unwrap(), "APPLE pie");
        // a single replacement; and replacing inside formulas rewrites the formula
        let r = a.replace(Some(&tab), "pear", "kiwi", &o, Some((&tab, 1, 0))).unwrap();
        assert_eq!(r.replaced, 1);
        a.replace(Some(&tab), "B2*C2", "B2+C2", &FindOpts { formulas: true, ..o }, None).unwrap();
        assert_eq!(a.input(&tab, 1, 3).unwrap(), "=B2+C2");
        assert_eq!(a.values(&tab).unwrap()[1][3], "5");
        // unicode and overlapping text
        a.set_cell(&tab, 8, 0, "aaa ÄÖ").unwrap();
        a.replace(Some(&tab), "aa", "b", &o, None).unwrap();
        assert_eq!(a.input(&tab, 8, 0).unwrap(), "ba ÄÖ");
        a.replace(Some(&tab), "äö", "x", &o, None).unwrap();
        assert_eq!(a.input(&tab, 8, 0).unwrap(), "ba x");
        // edits sync like any other
        flush(&mut a, &mut b);
        assert_eq!(a.values(&tab).unwrap(), b.values(&tab).unwrap());
    }

    #[test]
    fn find_and_replace_are_bounded() {
        let (mut a, _b, tab) = pair();
        let long = "q".repeat(MAX_QUERY_CHARS + 1);
        assert!(a.find(Some(&tab), &long, &FindOpts::default()).is_err());
        assert!(a.find(Some("nope"), "x", &FindOpts::default()).is_err());
        assert!(a.replace(Some(&tab), "x", &"y".repeat(10_001), &FindOpts::default(), None).is_err());
        // more matches than the hit limit: find says so, replace-all refuses, a single replace still works
        let mut c = SheetDoc::create("S").unwrap();
        let t = c.tabs()[0].id.clone();
        c.ensure_size(&t, MAX_FIND_HITS + 50, 1).unwrap();
        {
            let h = tab_handles(&c.doc, &t).unwrap();
            let lay = c.lay().tabs[0].clone();
            for r in 0..MAX_FIND_HITS + 50 {
                h.cells.insert(&format!("{}.{}", lay.rows[r], lay.cols[0]), "hit").unwrap();
            }
            c.doc.commit();
            c.gen += 1;
        }
        let f = c.find(Some(&t), "hit", &FindOpts::default()).unwrap();
        assert!(f.more && f.hits.len() == MAX_FIND_HITS);
        assert!(c.replace(Some(&t), "hit", "x", &FindOpts::default(), None).unwrap_err().0.contains("too many"));
        assert_eq!(c.replace(Some(&t), "hit", "x", &FindOpts::default(), Some((&t, 3, 0))).unwrap().replaced, 1);
        assert_eq!(c.input(&t, 3, 0).unwrap(), "x");
        // a cell with a huge text does not make a search slow or panic
        c.set_cell(&t, 0, 0, &"ab".repeat(200_000)).unwrap();
        let t0 = std::time::Instant::now();
        c.find(Some(&t), "ba", &FindOpts::default()).unwrap();
        assert!(t0.elapsed().as_secs() < 5);
    }

    #[test]
    fn replace_caps_its_output_and_fails_before_writing() {
        let (mut a, _b, tab) = pair();
        // 50,000 characters x a 10,000 character replacement would be 500 million: refused, nothing written
        a.set_cell(&tab, 0, 0, &"a".repeat(MAX_TEXT_CHARS)).unwrap();
        a.set_cell(&tab, 1, 0, "a small one").unwrap();
        let e = a.replace(Some(&tab), "a", &"b".repeat(MAX_REPLACE_WITH_CHARS), &FindOpts::default(), None).unwrap_err();
        assert!(e.0.contains("Sheet1!A1 longer than 50,000") && e.0.contains("nothing was changed"), "{e}");
        assert_eq!(a.input(&tab, 1, 0).unwrap(), "a small one");
        assert_eq!(a.input(&tab, 0, 0).unwrap().len(), MAX_TEXT_CHARS);
        // exactly at the cell limit is fine
        a.set_cell(&tab, 0, 0, &format!("{}x", "a".repeat(MAX_TEXT_CHARS - 1))).unwrap();
        assert_eq!(a.replace(Some(&tab), "x", "y", &FindOpts::default(), Some((&tab, 0, 0))).unwrap().replaced, 1);
        assert!(a.replace(Some(&tab), "y", "yz", &FindOpts::default(), Some((&tab, 0, 0))).is_err());
        assert!(a.replace(Some(&tab), "x", &"y".repeat(MAX_REPLACE_WITH_CHARS + 1), &FindOpts::default(), None).is_err());
        // the total of one replacement: 1,000 cells growing to 40,000 characters each is 40 MB, over the 32 MB cap
        let mut c = SheetDoc::create("S").unwrap();
        let t = c.tabs()[0].id.clone();
        let block: Vec<Vec<String>> = (0..1000).map(|_| vec!["q".repeat(4)]).collect();
        c.set_cells(&t, 0, 0, &block).unwrap();
        let e = c.replace(Some(&t), "q", &"w".repeat(MAX_REPLACE_WITH_CHARS), &FindOpts::default(), None).unwrap_err();
        assert!(e.0.contains("32 MB") && e.0.contains("nothing was changed"), "{e}");
        assert_eq!((c.input(&t, 0, 0).unwrap(), c.input(&t, 999, 0).unwrap()), ("qqqq".to_string(), "qqqq".to_string()));
    }

    #[test]
    fn replace_never_cuts_a_long_cell_or_claims_a_match_it_cannot_change() {
        let (mut a, _b, tab) = pair();
        // longer than the cell limit: left alone and counted, never truncated
        let long = format!("pear {}", "z".repeat(MAX_TEXT_CHARS));
        a.set_cell(&tab, 0, 0, &long).unwrap();
        a.set_cell(&tab, 1, 0, "pear").unwrap();
        let r = a.replace(Some(&tab), "pear", "kiwi", &FindOpts::default(), None).unwrap();
        assert_eq!((r.replaced, r.long), (1, 1));
        assert_eq!(a.input(&tab, 0, 0).unwrap(), long);
        assert_eq!(a.input(&tab, 1, 0).unwrap(), "kiwi");
        // a match only in how a number is shown (the format), not in what was typed: reported, not silently skipped
        a.set_cell(&tab, 2, 0, "1234.5").unwrap();
        a.format_range(&tab, 2, 0, 2, 0, "num:cur").unwrap();
        let shown = a.view(&tab, 2, 3, 0, 1).unwrap()[0][0].d.clone();
        assert!(shown.contains(','), "{shown}");
        assert_eq!(a.find(Some(&tab), ",", &FindOpts::default()).unwrap().hits.len(), 1);
        let r = a.replace(Some(&tab), ",", ";", &FindOpts::default(), None).unwrap();
        assert_eq!((r.replaced, r.shown), (0, 1));
        assert_eq!(a.input(&tab, 2, 0).unwrap(), "1234.5");
        // what was typed is still replaced where it holds the match
        let r = a.replace(Some(&tab), "234", "000", &FindOpts::default(), None).unwrap();
        assert_eq!((r.replaced, r.shown), (1, 0));
        assert_eq!(a.input(&tab, 2, 0).unwrap(), "1000.5");
    }

    #[test]
    fn quick_find_stops_on_a_large_sheet_and_a_full_find_is_bounded() {
        let mut c = SheetDoc::create("S").unwrap();
        let t = c.tabs()[0].id.clone();
        c.ensure_size(&t, 30_000, 4).unwrap();
        peer(&mut c, &t, 30_000); // 120,000 cells
        let quick = FindOpts { quick: true, ..FindOpts::default() };
        let f = c.find(Some(&t), "v", &quick).unwrap();
        assert!(f.large && f.hits.is_empty());
        let f = c.find(Some(&t), "v", &FindOpts::default()).unwrap();
        assert!(!f.large && f.more && f.hits.len() == MAX_FIND_HITS);
        // a small sheet is searched as you type
        let (mut a, _b, tab) = pair();
        table(&mut a, &tab);
        let f = a.find(Some(&tab), "apple", &quick).unwrap();
        assert!(!f.large && f.hits.len() == 2);
        // long cells use up the text budget: as you type it gives up, Enter searches them
        let mut d = SheetDoc::create("S").unwrap();
        let t = d.tabs()[0].id.clone();
        let block: Vec<Vec<String>> = (0..100).map(|_| vec!["y".repeat(30_000)]).collect();
        d.set_cells(&t, 0, 0, &block).unwrap();
        assert!(d.find(Some(&t), "x", &quick).unwrap().large);
        assert!(!d.find(Some(&t), "x", &FindOpts::default()).unwrap().large);
    }

    #[test]
    fn filter_values_checks_the_column_and_survives_a_damaged_tab() {
        let (mut a, _b, tab) = pair();
        table(&mut a, &tab);
        a.set_filter(&tab, 0, 0, 1).unwrap();
        assert!(a.filter_values(&tab, 1).is_ok());
        assert!(a.filter_values(&tab, 2).unwrap_err().0.contains("not in the filter"));
        assert!(a.filter_values(&tab, usize::MAX).is_err());
        // a tab another device left without columns, with a filter pointing nowhere
        let id = new_id();
        let m = a.doc.get_map("t").insert_container(&id, LoroMap::new()).unwrap();
        m.insert("name", "Empty").unwrap();
        m.insert_container("rows", LoroMovableList::new()).unwrap().push(new_id()).unwrap();
        m.insert_container("cols", LoroMovableList::new()).unwrap();
        for k in ["cells", "fmt", "colw"] {
            m.insert_container(k, LoroMap::new()).unwrap();
        }
        a.doc.get_movable_list("tabs").push(id.clone()).unwrap();
        a.doc.commit();
        let row = a.lay().by_id(&id).unwrap().rows[0].clone();
        tab_handles(&a.doc, &id).unwrap().lp.insert("fl", format!("{row}.x.y").as_str()).unwrap();
        a.doc.commit();
        a.gen += 1;
        for c in [0, 1, usize::MAX] {
            assert!(a.filter_values(&id, c).is_err());
        }
        assert!(a.filter_info(&id).unwrap().is_none());
    }
}
