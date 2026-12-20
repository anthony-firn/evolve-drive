//! Copy and paste with formats, moving a range and the fill handle.
//!
//! `copy_block` gives a range as JSON: per cell its input (A1 form), the value a formula shows (as text that types
//! back to the same value), the shown text and the formats. `paste_block` writes such a block, or tab separated text,
//! at a cell: everything, values only or formats only, optionally transposed, as one commit (one undo step). A pasted
//! block can come from any page (the clipboard is shared), so it is checked like a file: at most `MAX_CLIP_CELLS`
//! cells of at most `MAX_TEXT_CHARS` characters, and every format through `CellP::set`.
//!
//! `move_block` moves a range as cut and paste does: the moved formulas keep pointing at the same cells, and formulas
//! anywhere that point into the range follow it. `fill_to` is the fill handle: number and date series, text ending in
//! a number counts on, formulas move their relative references, and formats repeat.

use super::data::MAX_TEXT_CHARS;
use super::*;

/// Most cells one copy, paste, move or fill handles. A paste counts the whole area it writes (rows x columns, the same
/// for every mode, for tab separated text and transposed), not only the cells that have something in them.
pub const MAX_CLIP_CELLS: usize = 100_000;

/// One pasted cell: input, the value to type instead (values only, or a formula that cannot be transposed), formats.
struct Clip {
    i: String,
    v: Option<String>,
    p: Option<CellP>,
}

/// The number formats a value keeps when pasted alone, so a date stays a date.
fn keeps_format(p: &CellP) -> bool {
    matches!(p.nf.as_deref(), Some("date" | "time" | "dt" | "dur"))
}

/// What to type into a cell to get the value a formula shows: numbers in full precision, and text with a leading `'`
/// when it would otherwise read as a number, a truth value or a formula.
fn typed_value(model: &Model<'static>, si: u32, r: i32, c: i32) -> Option<String> {
    Some(match model.get_cell_value_by_index(si, r, c).ok()? {
        CellValue::Number(n) => format!("{n}"),
        CellValue::Boolean(b) => (if b { "TRUE" } else { "FALSE" }).into(),
        CellValue::String(s) => {
            let t = s.trim();
            let other = s.starts_with(['=', '\'']) || t.parse::<f64>().is_ok() || t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("false");
            if other {
                format!("'{s}")
            } else {
                s
            }
        }
        CellValue::None => String::new(),
    })
}

fn parse_block(v: &serde_json::Value) -> Result<Vec<Vec<Clip>>> {
    let bad = || Error("nothing to paste".into());
    let rows = v.get("cells").and_then(|c| c.as_array()).ok_or_else(bad)?;
    let mut n = 0usize;
    let mut out = Vec::new();
    for row in rows {
        let row = row.as_array().ok_or_else(bad)?;
        n += row.len().max(1);
        if n > MAX_CLIP_CELLS {
            return err("that is too much to paste at once (100,000 cells)");
        }
        let mut line = Vec::with_capacity(row.len());
        for c in row {
            let text = |k: &str| c.get(k).and_then(|x| x.as_str());
            let (i, val) = (text("i").unwrap_or("").to_string(), text("v").map(String::from));
            if i.chars().count() > MAX_TEXT_CHARS || val.as_ref().is_some_and(|x| x.chars().count() > MAX_TEXT_CHARS) {
                return err("a pasted cell has more than 50,000 characters");
            }
            let p = c.get("p").and_then(|p| p.as_object()).map(|m| {
                let mut p = CellP::default();
                for (k, x) in m.iter().take(fmt::PROPS.len()) {
                    if let Some(x) = x.as_str() {
                        p.set(k, x);
                    }
                }
                p
            });
            line.push(Clip { i, v: val, p });
        }
        out.push(line);
    }
    Ok(out)
}

/// Least squares line through (0, y0), (1, y1), ...: `(a, b)` for `a + b x`.
fn trend(ys: &[f64]) -> (f64, f64) {
    let n = ys.len() as f64;
    let mx = (n - 1.0) / 2.0;
    let my = ys.iter().sum::<f64>() / n;
    let (mut sxy, mut sxx) = (0.0, 0.0);
    for (x, y) in ys.iter().enumerate() {
        sxy += (x as f64 - mx) * (y - my);
        sxx += (x as f64 - mx) * (x as f64 - mx);
    }
    let b = if sxx == 0.0 { 0.0 } else { sxy / sxx };
    (my - b * mx, b)
}

/// A number without the noise of binary fractions (0.1 * 3 is 0.3).
fn clean(v: f64) -> String {
    let r = if v.abs() < 1e15 { (v * 1e10).round() / 1e10 } else { v };
    format!("{}", if r == 0.0 { 0.0 } else { r })
}

/// Days since 1970-01-01 of a civil date (H. Hinnant's algorithm, public domain).
pub(super) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Days since 1970-01-01 of an ISO date `YYYY-MM-DD` that exists.
pub(super) fn iso_days(s: &str) -> Option<i64> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let (y, m, d) = (s[0..4].parse().ok()?, s[5..7].parse().ok()?, s[8..10].parse().ok()?);
    let n = days_from_civil(y, m, d);
    (civil_from_days(n) == (y, m, d)).then_some(n)
}

/// How a line of the fill handle's source continues.
enum Series {
    Num(f64, f64),
    Date(f64, f64),
    /// text before the number, digits shown (leading zeros kept), the line
    Text(String, usize, f64, f64),
}

impl Series {
    /// `dated`: the one source cell is a number formatted as a date (a single date counts on by a day; a single
    /// number repeats, as in other spreadsheets).
    fn of(inputs: &[String], dated: bool) -> Option<Series> {
        if inputs.iter().any(|s| s.is_empty() || s.starts_with('=')) {
            return None;
        }
        let line = |ys: &[f64]| if ys.len() == 1 { (ys[0], 1.0) } else { trend(ys) };
        if let Some(ys) = inputs.iter().map(|s| s.trim().parse::<f64>().ok().filter(|n| n.is_finite())).collect::<Option<Vec<_>>>() {
            if ys.len() == 1 && !dated {
                return None;
            }
            let (a, b) = line(&ys);
            return Some(Series::Num(a, b));
        }
        if let Some(ds) = inputs.iter().map(|s| iso_days(s).map(|d| d as f64)).collect::<Option<Vec<_>>>() {
            let (a, b) = line(&ds);
            return Some(Series::Date(a, b));
        }
        let split = |s: &str| {
            let digits = s.len() - s.trim_end_matches(|c: char| c.is_ascii_digit()).len();
            (digits > 0 && digits <= 15).then(|| (s[..s.len() - digits].to_string(), digits, s[s.len() - digits..].parse::<f64>().unwrap_or(0.0)))
        };
        let parts = inputs.iter().map(|s| split(s)).collect::<Option<Vec<_>>>()?;
        if parts.iter().any(|p| p.0 != parts[0].0) {
            return None;
        }
        let (a, b) = line(&parts.iter().map(|p| p.2).collect::<Vec<_>>());
        Some(Series::Text(parts[0].0.clone(), parts.iter().map(|p| p.1).min().unwrap_or(1), a, b))
    }
    fn at(&self, x: f64) -> String {
        match self {
            Series::Num(a, b) => clean(a + b * x),
            Series::Date(a, b) => {
                let (y, m, d) = civil_from_days((a + b * x).round() as i64);
                format!("{y:04}-{m:02}-{d:02}")
            }
            Series::Text(pre, w, a, b) => {
                let n = (a + b * x).round();
                if n < 0.0 {
                    format!("{pre}{n}")
                } else {
                    format!("{pre}{:0w$}", n as u64)
                }
            }
        }
    }
}

impl SheetDoc {
    /// A range as JSON for the clipboard: `{"rows","cols","src":[r,c],"cells":[[{"i","v","d","k","p"}]]}` (empty
    /// fields left out; `v` only for formulas, `d` only when the shown text differs from the input, `k` only for
    /// numbers, truth values and errors).
    pub fn copy_block(&mut self, tab: &str, r0: usize, c0: usize, r1: usize, c1: usize) -> Result<String> {
        if r0 > r1 || c0 > c1 {
            return Ok(r#"{"rows":0,"cols":0,"cells":[]}"#.into());
        }
        if (r1 - r0 + 1).saturating_mul(c1 - c0 + 1) > MAX_CLIP_CELLS {
            return err("that selection is too large to copy with its formats (100,000 cells)");
        }
        let views = self.view(tab, r0, r1 + 1, c0, c1 + 1)?;
        let ix = self.tab_ix(tab)?;
        let (lay, model, fm) = (&self.layout.as_ref().unwrap().1, &self.calc.as_ref().unwrap().1, &self.fmts[tab].1);
        let t = &lay.tabs[ix];
        let mut cells = Vec::with_capacity(views.len());
        for (i, line) in views.iter().enumerate() {
            let mut row = Vec::with_capacity(line.len());
            for (j, cv) in line.iter().enumerate() {
                let (r, c) = (r0 + i, c0 + j);
                let mut o = serde_json::Map::new();
                if !cv.i.is_empty() {
                    o.insert("i".into(), cv.i.clone().into());
                }
                if !cv.d.is_empty() && cv.d != cv.i {
                    o.insert("d".into(), cv.d.clone().into());
                }
                if matches!(cv.k, 'n' | 'b' | 'e') {
                    o.insert("k".into(), cv.k.to_string().into());
                }
                if cv.i.starts_with('=') {
                    if let Some(v) = typed_value(model, ix as u32, r as i32 + 1, c as i32 + 1) {
                        o.insert("v".into(), v.into());
                    }
                }
                if let Some(p) = fm.cells.get(&format!("{}.{}", t.rows[r], t.cols[c])).filter(|p| !p.is_empty()) {
                    o.insert("p".into(), serde_json::Value::Object(p.pairs().into_iter().map(|(k, v)| (k.to_string(), v.into())).collect()));
                }
                row.push(serde_json::Value::Object(o));
            }
            cells.push(serde_json::Value::Array(row));
        }
        let cols = views.first().map(|l| l.len()).unwrap_or(0);
        Ok(serde_json::json!({ "rows": views.len(), "cols": cols, "src": [r0, c0], "cells": cells }).to_string())
    }

    /// Pastes at (r0, c0) a block from `copy_block` (`src` set: formulas move their relative references; `"f": true`:
    /// it carries formats, which replace the cells' own) or from the page's parser of another app's HTML, or `{"tsv":
    /// text}`. `mode`: `all`, `values` (values only; the cells keep their formats, and dates their date format) or
    /// `formats`. `transpose` swaps rows and columns (see `transpose_formula`). Returns (rows, cols) pasted.
    pub fn paste_block(&mut self, tab: &str, r0: usize, c0: usize, json: &str, mode: &str, transpose: bool) -> Result<(usize, usize)> {
        if !matches!(mode, "all" | "values" | "formats") {
            return err("unknown paste mode");
        }
        let v: serde_json::Value = serde_json::from_str(json).map_err(|_| Error("nothing to paste".into()))?;
        let grid: Vec<Vec<Clip>> = match v.get("tsv").and_then(|t| t.as_str()) {
            Some(t) => {
                let data = csv::parse(t.strip_suffix("\r\n").or_else(|| t.strip_suffix('\n')).unwrap_or(t), '\t');
                if data.iter().map(|r| r.len().max(1)).sum::<usize>() > MAX_CLIP_CELLS {
                    return err("that is too much to paste at once (100,000 cells)");
                }
                data.into_iter().map(|r| r.into_iter().map(|i| Clip { i, v: None, p: None }).collect()).collect()
            }
            None => parse_block(&v)?,
        };
        let src = v.get("src").and_then(|s| s.as_array()).and_then(|a| Some((a.first()?.as_u64()? as usize, a.get(1)?.as_u64()? as usize))).filter(|(r, c)| *r < MAX_ROWS && *c < MAX_COLS);
        let with_fmt = v.get("f").and_then(|x| x.as_bool()) == Some(true);
        let (h0, w0) = (grid.len(), grid.iter().map(|r| r.len()).max().unwrap_or(0));
        if h0 == 0 || w0 == 0 {
            return Ok((0, 0));
        }
        if h0.saturating_mul(w0) > MAX_CLIP_CELLS {
            return err("that is too much to paste at once (100,000 cells: rows times columns)");
        }
        let (rows, cols) = if transpose { (w0, h0) } else { (h0, w0) };
        if r0 + rows > MAX_ROWS || c0 + cols > MAX_COLS {
            return err("the sheet would be too large (100,000 rows, 702 columns)");
        }
        // the source cell of a target offset, and the source offset
        let at = |ti: usize, tj: usize| {
            let (si, sj) = if transpose { (tj, ti) } else { (ti, tj) };
            grid.get(si).and_then(|r| r.get(sj)).map(|c| (c, si, sj))
        };
        let text = |c: &Clip, si: usize, sj: usize, tr: usize, tc: usize| -> String {
            if mode == "values" {
                return c.v.clone().unwrap_or_else(|| c.i.clone());
            }
            match src {
                Some((sr, sc)) if c.i.starts_with('=') => {
                    let (fr, fc) = (sr + si, sc + sj);
                    if transpose {
                        transpose_formula(&c.i, fr, fc, tr, tc).unwrap_or_else(|| c.v.clone().unwrap_or_default())
                    } else {
                        shift_formula(&c.i, tr as i64 - fr as i64, tc as i64 - fc as i64)
                    }
                }
                _ => c.i.clone(),
            }
        };
        if mode == "formats" {
            self.grow(tab, r0 + rows, c0 + cols)?;
            self.ensure_layout();
        } else {
            let data: Vec<Vec<String>> = (0..rows)
                .map(|ti| {
                    // a ragged row of text leaves the cells past its end alone; a transposed one clears them
                    let w = if transpose { cols } else { grid[ti].len() };
                    (0..w).map(|tj| at(ti, tj).map(|(c, si, sj)| text(c, si, sj, r0 + ti, c0 + tj)).unwrap_or_default()).collect()
                })
                .collect();
            self.write_cells(tab, r0, c0, &data)?;
        }
        if with_fmt || mode == "values" {
            let ix = self.tab_ix(tab)?;
            self.ensure_fmt(tab)?;
            let h = tab_handles(&self.doc, tab)?;
            let t = &self.layout.as_ref().unwrap().1.tabs[ix];
            for ti in 0..rows {
                for tj in 0..cols {
                    let Some((c, ..)) = at(ti, tj) else { continue };
                    let key = format!("{}.{}", t.rows[r0 + ti], t.cols[c0 + tj]);
                    let new = match (mode, &c.p) {
                        ("values", Some(p)) if keeps_format(p) => CellP { nf: p.nf.clone(), dp: p.dp, ..self.props_of(tab, &key) },
                        ("values", _) => continue,
                        (_, p) => p.clone().unwrap_or_default(),
                    };
                    if !new.is_empty() || self.fmts[tab].1.cells.contains_key(&key) {
                        Self::write_cell(&h, &key, &new)?;
                    }
                }
            }
        }
        self.commit_same_layout();
        self.gen += 1;
        Ok((rows, cols))
    }

    /// Moves `r0..=r1 x c0..=c1` so its top left is (tr, tc), as cut and paste does: inputs and formats move, what the
    /// range leaves behind is cleared, the moved formulas keep pointing at the same cells, and formulas in every tab
    /// that point into the range follow it (a range only when all of it is inside; one that is partly inside keeps
    /// its shape). Conditional formatting rules whose range is all inside move too. Formulas that pointed at the
    /// destination keep pointing there and now read the moved cells (other spreadsheets show `#REF!`); merged areas
    /// do not move. One undo step.
    #[allow(clippy::too_many_arguments)]
    pub fn move_block(&mut self, tab: &str, r0: usize, c0: usize, r1: usize, c1: usize, tr: usize, tc: usize) -> Result<()> {
        if r0 > r1 || c0 > c1 || (tr, tc) == (r0, c0) {
            return Ok(());
        }
        let (nr, nc) = (r1 - r0 + 1, c1 - c0 + 1);
        if nr.saturating_mul(nc) > MAX_CLIP_CELLS {
            return err("that range is too large to move at once (100,000 cells)");
        }
        self.grow(tab, (tr + nr).max(r1 + 1), (tc + nc).max(c1 + 1))?;
        self.ensure_layout();
        self.ensure_fmt(tab)?;
        let ix = self.tab_ix(tab)?;
        let lay = self.layout.as_ref().unwrap().1.clone();
        let t = &lay.tabs[ix];
        let rmap: HashMap<&str, &str> = (0..nr).map(|i| (t.rows[r0 + i].as_str(), t.rows[tr + i].as_str())).collect();
        let cmap: HashMap<&str, &str> = (0..nc).map(|j| (t.cols[c0 + j].as_str(), t.cols[tc + j].as_str())).collect();
        // a reference into the block follows it; a range follows only when all of it is inside (both corners), so
        // SUM(A1:A10) keeps its shape when A1:A2 moves, as in other spreadsheets
        let follow = |s: &str, cell_tab: &str| -> Option<String> {
            let mut p = scan_id(s);
            let target = |x: &Id| match x {
                Id::Ref { tab: rt, row, col, .. } if rt.as_deref().unwrap_or(cell_tab) == tab => Some((*rmap.get(row.as_str())?, *cmap.get(col.as_str())?)),
                _ => None,
            };
            let mut hit = false;
            let mut i = 0;
            while i < p.len() {
                let range = matches!(p.get(i + 1), Some(Id::Lit(l)) if l == ":") && matches!(p.get(i + 2), Some(Id::Ref { .. })) && matches!(p[i], Id::Ref { .. });
                let ends = if range { vec![i, i + 2] } else { vec![i] };
                let to: Vec<_> = ends.iter().map(|&k| target(&p[k])).collect();
                if to.iter().all(Option::is_some) {
                    for (&k, t) in ends.iter().zip(to) {
                        let (nr, nc) = t.unwrap();
                        if let Id::Ref { row, col, .. } = &mut p[k] {
                            (*row, *col, hit) = (nr.to_string(), nc.to_string(), true);
                        }
                    }
                }
                i += if range { 3 } else { 1 };
            }
            hit.then(|| id_text(&p))
        };
        let inside = |r: usize, c: usize, a: usize, b: usize| r >= a && r < a + nr && c >= b && c < b + nc;
        // formulas outside the two areas
        for other in &lay.tabs {
            let Ok(h) = tab_handles(&self.doc, &other.id) else { continue };
            let mut edits = Vec::new();
            h.cells.for_each(|k, v| {
                let ValueOrContainer::Value(LoroValue::String(s)) = v else { return };
                if !s.starts_with('=') || !s.contains(OPEN) {
                    return;
                }
                if other.id == tab {
                    let pos = k.split_once('.').and_then(|(r, c)| Some((*t.row_ix.get(r)?, *t.col_ix.get(c)?)));
                    if pos.is_some_and(|(r, c)| inside(r, c, r0, c0) || inside(r, c, tr, tc)) {
                        return;
                    }
                }
                if let Some(new) = follow(&s, &other.id) {
                    edits.push((k.to_string(), new));
                }
            });
            for (k, v) in edits {
                h.cells.insert(&k, v.as_str())?;
            }
        }
        // conditional formatting whose range is all inside the block moves with it
        let h = tab_handles(&self.doc, tab)?;
        for (k, mut rule) in cond::moved(&self.fmts[tab].1, t, (r0, c0, r1, c1), (tr, tc)) {
            if rule.k == "fx" {
                rule.a = follow(&rule.a, tab).unwrap_or(rule.a);
            }
            h.lp.insert(&k, rule.to_json().as_str())?;
        }
        // the range: read it all first (the two areas may overlap), then clear what it leaves and write it
        let key = |r: usize, c: usize| format!("{}.{}", t.rows[r], t.cols[c]);
        let has_fmt = |k: &str| self.fmts[tab].1.cells.contains_key(k);
        let block: Vec<(Option<String>, Option<CellP>)> = (0..nr * nc)
            .map(|n| {
                let k = key(r0 + n / nc, c0 + n % nc);
                (vstr(h.cells.get(&k)), has_fmt(&k).then(|| self.props_of(tab, &k)))
            })
            .collect();
        for n in 0..nr * nc {
            let (r, c) = (r0 + n / nc, c0 + n % nc);
            if inside(r, c, tr, tc) {
                continue;
            }
            let k = key(r, c);
            if h.cells.get(&k).is_some() {
                h.cells.delete(&k)?;
            }
            if has_fmt(&k) {
                Self::write_cell(&h, &k, &CellP::default())?;
            }
        }
        for (n, (text, p)) in block.iter().enumerate() {
            let k = key(tr + n / nc, tc + n % nc);
            match text {
                Some(s) if !s.is_empty() => {
                    let s = if s.starts_with('=') { follow(s, tab).unwrap_or_else(|| s.clone()) } else { s.clone() };
                    h.cells.insert(&k, s.as_str())?;
                }
                _ => {
                    if h.cells.get(&k).is_some() {
                        h.cells.delete(&k)?;
                    }
                }
            }
            if p.is_some() || has_fmt(&k) {
                Self::write_cell(&h, &k, &p.clone().unwrap_or_default())?;
            }
        }
        self.commit_same_layout();
        self.gen += 1;
        Ok(())
    }

    /// The fill handle: extends `from` (`[r0, c0, r1, c1]`) to `to`, a larger range that shares three of its sides.
    /// Each line along the fill continues as a series when its cells are all numbers (a linear trend; a single number
    /// repeats unless it is formatted as a date), all ISO dates (a single one counts on by a day) or all text ending in
    /// a number after the same beginning ("Item 1" gives "Item 2"); otherwise its cells repeat in turn, formulas moving
    /// their relative references. Formats repeat with the cells. One undo step.
    pub fn fill_to(&mut self, tab: &str, from: [usize; 4], to: [usize; 4]) -> Result<()> {
        let ([r0, c0, r1, c1], [tr0, tc0, tr1, tc1]) = (from, to);
        let (down, up, right, left) = (tr1 > r1, tr0 < r0, tc1 > c1, tc0 < c0);
        let vertical = down || up;
        let one_way = [down, up, right, left].iter().filter(|x| **x).count() == 1;
        let sides = if vertical { (tc0, tc1) == (c0, c1) && tr0 <= r0 && tr1 >= r1 } else { (tr0, tr1) == (r0, r1) && tc0 <= c0 && tc1 >= c1 };
        if r0 > r1 || c0 > c1 || !one_way || !sides {
            return err("fill from one side of the selection at a time");
        }
        if (tr1 - tr0 + 1).saturating_mul(tc1 - tc0 + 1) > MAX_CLIP_CELLS {
            return err("that is too much to fill at once (100,000 cells)");
        }
        self.grow(tab, tr1 + 1, tc1 + 1)?;
        self.ensure_layout();
        self.ensure_fmt(tab)?;
        let (n, lines) = if vertical { (r1 - r0 + 1, c1 - c0 + 1) } else { (c1 - c0 + 1, r1 - r0 + 1) };
        let count = if down { tr1 - r1 } else if up { r0 - tr0 } else if right { tc1 - c1 } else { c0 - tc0 };
        // the new area (written as one block) and where a line's k-th new cell is: (row, col, place along the series)
        let (ar, ac) = if down { (r1 + 1, c0) } else if up { (tr0, c0) } else if right { (r0, c1 + 1) } else { (r0, tc0) };
        let (aw, ah) = if vertical { (lines, count) } else { (count, lines) };
        let mut data = vec![vec![String::new(); aw]; ah];
        let mut formats = Vec::new();
        for l in 0..lines {
            let cell = |q: usize| if vertical { (r0 + q, c0 + l) } else { (r0 + l, c0 + q) };
            let mut inputs = Vec::with_capacity(n);
            let mut props = Vec::with_capacity(n);
            for q in 0..n {
                let (r, c) = cell(q);
                inputs.push(self.input(tab, r, c)?);
                let ix = self.tab_ix(tab)?;
                let t = &self.layout.as_ref().unwrap().1.tabs[ix];
                props.push(self.props_of(tab, &format!("{}.{}", t.rows[r], t.cols[c])));
            }
            let series = Series::of(&inputs, n == 1 && matches!(props[0].nf.as_deref(), Some("date" | "dt")));
            for k in 1..=count {
                let x = if down || right { (n - 1 + k) as i64 } else { -(k as i64) };
                let (r, c) = if vertical { ((r0 as i64 + x) as usize, c0 + l) } else { (r0 + l, (c0 as i64 + x) as usize) };
                let q = x.rem_euclid(n as i64) as usize;
                let (sr, sc) = cell(q);
                data[r - ar][c - ac] = match &series {
                    Some(s) => s.at(x as f64),
                    None => shift_formula(&inputs[q], r as i64 - sr as i64, c as i64 - sc as i64),
                };
                formats.push((r, c, props[q].clone()));
            }
        }
        self.write_cells(tab, ar, ac, &data)?;
        let ix = self.tab_ix(tab)?;
        let h = tab_handles(&self.doc, tab)?;
        let t = &self.layout.as_ref().unwrap().1.tabs[ix];
        for (r, c, p) in formats {
            let key = format!("{}.{}", t.rows[r], t.cols[c]);
            if !p.is_empty() || self.fmts[tab].1.cells.contains_key(&key) {
                Self::write_cell(&h, &key, &p)?;
            }
        }
        self.commit_same_layout();
        self.gen += 1;
        Ok(())
    }

    /// Moves `n` rows or columns starting at `at` so they start at `to` (a position in the order after the move).
    /// Everything that refers to them by id (formulas, formats, merged areas, rules, the filter) follows. One undo step.
    pub fn move_lines(&mut self, tab: &str, axis: Axis, at: usize, n: usize, to: usize) -> Result<()> {
        let ix = self.tab_ix(tab)?;
        let len = {
            let t = &self.lay().tabs[ix];
            if axis == Axis::Row { t.rows.len() } else { t.cols.len() }
        };
        if n == 0 || at + n > len || to + n > len {
            return err("cannot move those lines there");
        }
        if to == at {
            return Ok(());
        }
        let h = tab_handles(&self.doc, tab)?;
        let list = if axis == Axis::Row { h.rows } else { h.cols };
        if list.len() != len {
            return err("this tab is still syncing: try again in a moment");
        }
        // moving down, the last line goes first (and up, the first), so each lands next to the ones already moved
        let ks: Vec<usize> = if to > at { (0..n).rev().collect() } else { (0..n).collect() };
        for k in ks {
            list.mov(at + k, to + k)?;
        }
        self.doc.commit();
        self.gen += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sheet() -> (SheetDoc, String) {
        let mut s = SheetDoc::create("Sheet1").unwrap();
        let tab = s.tabs()[0].id.clone();
        (s, tab)
    }
    fn inp(s: &mut SheetDoc, tab: &str, r: usize, c: usize) -> String {
        s.input(tab, r, c).unwrap()
    }
    fn shown(s: &mut SheetDoc, tab: &str, r: usize, c: usize) -> String {
        s.view(tab, r, r + 1, c, c + 1).unwrap()[0][0].d.clone()
    }
    fn tokens(s: &mut SheetDoc, tab: &str, r: usize, c: usize) -> String {
        s.view(tab, r, r + 1, c, c + 1).unwrap()[0][0].f.clone()
    }

    #[test]
    fn copy_then_paste_carries_formulas_and_formats_in_one_undo_step() {
        let (mut s, tab) = sheet();
        s.set_cell(&tab, 0, 0, "2").unwrap();
        s.set_cell(&tab, 1, 0, "=A1*3").unwrap();
        s.format_range(&tab, 1, 0, 1, 0, "toggle:b").unwrap();
        s.format_range(&tab, 1, 0, 1, 0, "set:bg:#ffcc00").unwrap();
        let block = s.copy_block(&tab, 0, 0, 1, 0).unwrap();
        let v: serde_json::Value = serde_json::from_str(&block).unwrap();
        assert_eq!(v["cells"][1][0]["i"], "=A1*3");
        assert_eq!(v["cells"][1][0]["v"], "6");
        assert_eq!(v["cells"][1][0]["p"]["bg"], "#ffcc00");
        assert_eq!(v["src"], serde_json::json!([0, 0]));
        let mut v = v;
        v["f"] = true.into();
        assert_eq!(s.paste_block(&tab, 4, 2, &v.to_string(), "all", false).unwrap(), (2, 1));
        assert_eq!(inp(&mut s, &tab, 5, 2), "=C5*3");
        assert_eq!(shown(&mut s, &tab, 5, 2), "6");
        assert_eq!(tokens(&mut s, &tab, 5, 2), "b");
        assert!(s.undo().unwrap());
        assert_eq!(inp(&mut s, &tab, 4, 2), "");
        assert_eq!(inp(&mut s, &tab, 5, 2), "");
        assert_eq!(tokens(&mut s, &tab, 5, 2), "");
    }

    #[test]
    fn paste_values_only_keeps_the_target_formats_and_a_date_stays_a_date() {
        let (mut s, tab) = sheet();
        s.set_cell(&tab, 0, 0, "=1+1").unwrap();
        s.set_cell(&tab, 0, 1, "=\"007\"").unwrap();
        s.set_cell(&tab, 0, 2, "46000").unwrap();
        s.format_range(&tab, 0, 2, 0, 2, "num:date").unwrap();
        s.format_range(&tab, 0, 0, 0, 0, "toggle:i").unwrap();
        s.format_range(&tab, 3, 0, 3, 0, "toggle:b").unwrap();
        let block = s.copy_block(&tab, 0, 0, 0, 2).unwrap();
        s.paste_block(&tab, 3, 0, &block, "values", false).unwrap();
        assert_eq!(inp(&mut s, &tab, 3, 0), "2");
        assert_eq!(tokens(&mut s, &tab, 3, 0), "b", "the target keeps its own formats, the source's italic does not come");
        assert_eq!(inp(&mut s, &tab, 3, 1), "'007", "text that reads as a number stays text");
        assert_eq!(shown(&mut s, &tab, 3, 1), "007");
        assert_eq!(shown(&mut s, &tab, 3, 2), shown(&mut s, &tab, 0, 2));
    }

    #[test]
    fn paste_formats_only_leaves_the_values() {
        let (mut s, tab) = sheet();
        s.set_cell(&tab, 0, 0, "a").unwrap();
        s.format_range(&tab, 0, 0, 0, 0, "toggle:b").unwrap();
        s.set_cell(&tab, 2, 0, "keep").unwrap();
        let mut v: serde_json::Value = serde_json::from_str(&s.copy_block(&tab, 0, 0, 0, 0).unwrap()).unwrap();
        v["f"] = true.into();
        s.paste_block(&tab, 2, 0, &v.to_string(), "formats", false).unwrap();
        assert_eq!(inp(&mut s, &tab, 2, 0), "keep");
        assert_eq!(tokens(&mut s, &tab, 2, 0), "b");
    }

    #[test]
    fn transposed_paste_swaps_rows_and_columns_and_keeps_running_formulas() {
        let (mut s, tab) = sheet();
        for (c, t) in ["1", "=A1+1", "=B1+1"].iter().enumerate() {
            s.set_cell(&tab, 0, c, t).unwrap();
        }
        s.set_cell(&tab, 1, 0, "=$A1*2").unwrap();
        let block = s.copy_block(&tab, 0, 0, 1, 2).unwrap();
        assert_eq!(s.paste_block(&tab, 4, 4, &block, "all", true).unwrap(), (3, 2));
        assert_eq!(inp(&mut s, &tab, 4, 4), "1");
        assert_eq!(inp(&mut s, &tab, 5, 4), "=E5+1");
        assert_eq!(inp(&mut s, &tab, 6, 4), "=E6+1");
        assert_eq!(shown(&mut s, &tab, 6, 4), "3");
        assert_eq!(inp(&mut s, &tab, 4, 5), "2", "a mixed reference has no exact transposed form: its value is pasted");
    }

    #[test]
    fn transpose_formula_rules() {
        assert_eq!(transpose_formula("=A1+$C$9", 0, 1, 5, 0).as_deref(), Some("=A5+$C$9"));
        assert_eq!(transpose_formula("=SUM(A1:C1)", 0, 3, 0, 0).as_deref(), Some("=SUM(#REF!:#REF!)"));
        assert_eq!(transpose_formula("=A$1", 0, 0, 0, 0), None);
        assert_eq!(transpose_formula("plain", 0, 0, 3, 3).as_deref(), Some("plain"));
    }

    #[test]
    fn a_hostile_block_is_refused_or_cleaned() {
        let (mut s, tab) = sheet();
        let huge = serde_json::json!({ "cells": vec![vec![serde_json::json!({"i": "x"}); 1000]; 101] }).to_string();
        assert!(s.paste_block(&tab, 0, 0, &huge, "all", false).is_err());
        let long = serde_json::json!({ "cells": [[{"i": "y".repeat(50_001)}]] }).to_string();
        assert!(s.paste_block(&tab, 0, 0, &long, "all", false).is_err());
        assert!(s.paste_block(&tab, 0, 0, "not json", "all", false).is_err());
        assert!(s.paste_block(&tab, 0, 0, r#"{"cells":[[{"i":"a"}]]}"#, "everything", false).is_err());
        let odd = r##"{"f":true,"cells":[[{"i":"ok","p":{"fc":"url(javascript:alert(1))","bg":"#00FF00","b":"1","zz":"1","fs":"9999"}}]]}"##;
        s.paste_block(&tab, 0, 0, odd, "all", false).unwrap();
        let v = s.view(&tab, 0, 1, 0, 1).unwrap()[0][0].clone();
        let p = v.p.unwrap();
        assert_eq!((v.i.as_str(), v.f.as_str(), p.fc, p.bg.as_deref(), p.fs), ("ok", "b", None, Some("#00ff00"), None));
        assert_eq!(s.paste_block(&tab, 0, 0, r#"{"cells":[]}"#, "all", false).unwrap(), (0, 0));
        // few cells with something in them, but rows x columns over the limit: refused in every mode, transposed too
        let mut rows = vec![serde_json::json!([{"i": "x"}]); 99_000];
        rows.push(serde_json::json!(vec![serde_json::json!({"i": "y"}); 701]));
        let wide = serde_json::json!({ "cells": rows }).to_string();
        for mode in ["all", "values", "formats"] {
            for transpose in [false, true] {
                assert!(s.paste_block(&tab, 0, 0, &wide, mode, transpose).is_err(), "{mode} {transpose}");
            }
        }
        let tsv = serde_json::json!({ "tsv": format!("{}{}", "x\n".repeat(99_000), "y\t".repeat(700)) }).to_string();
        for transpose in [false, true] {
            assert!(s.paste_block(&tab, 0, 0, &tsv, "all", transpose).is_err());
        }
        let many = serde_json::json!({ "tsv": "z\n".repeat(100_001) }).to_string();
        assert!(s.paste_block(&tab, 0, 0, &many, "all", false).is_err(), "text has the same limit");
        assert_eq!(s.lay().tabs[0].rows.len(), 1000, "nothing refused grew the sheet");
    }

    #[test]
    fn tab_separated_text_pastes_as_before() {
        let (mut s, tab) = sheet();
        s.format_range(&tab, 0, 0, 0, 0, "toggle:b").unwrap();
        let tsv = serde_json::json!({ "tsv": "a\tb\n\"c\nd\"\t=A1\n" }).to_string();
        assert_eq!(s.paste_block(&tab, 0, 0, &tsv, "all", false).unwrap(), (2, 2));
        assert_eq!((inp(&mut s, &tab, 0, 1), inp(&mut s, &tab, 1, 0), inp(&mut s, &tab, 1, 1)), ("b".into(), "c\nd".into(), "=A1".into()));
        assert_eq!(tokens(&mut s, &tab, 0, 0), "b", "plain text leaves the formats alone");
        assert_eq!(s.paste_block(&tab, 0, 5, &tsv, "all", true).unwrap(), (2, 2));
        assert_eq!(inp(&mut s, &tab, 1, 5), "b");
    }

    #[test]
    fn moving_a_range_takes_formulas_that_point_into_it_along() {
        let (mut s, tab) = sheet();
        s.set_cell(&tab, 0, 0, "5").unwrap();
        s.set_cell(&tab, 0, 1, "=A1*2").unwrap();
        s.set_cell(&tab, 1, 0, "=A1+1").unwrap();
        s.format_range(&tab, 0, 0, 0, 0, "toggle:b").unwrap();
        let other = s.add_tab("Other").unwrap();
        s.set_cell(&other, 0, 0, "=Sheet1!A1").unwrap();
        s.move_block(&tab, 0, 0, 1, 0, 3, 3).unwrap();
        assert_eq!(inp(&mut s, &tab, 0, 0), "");
        assert_eq!(tokens(&mut s, &tab, 0, 0), "");
        assert_eq!(inp(&mut s, &tab, 3, 3), "5");
        assert_eq!(tokens(&mut s, &tab, 3, 3), "b");
        assert_eq!(inp(&mut s, &tab, 4, 3), "=D4+1", "a moved formula that points into the moved range follows it");
        assert_eq!(inp(&mut s, &tab, 0, 1), "=D4*2");
        assert_eq!(inp(&mut s, &other, 0, 0), "=Sheet1!D4");
        assert_eq!(shown(&mut s, &tab, 0, 1), "10");
        assert!(s.undo().unwrap());
        assert_eq!(inp(&mut s, &tab, 0, 0), "5");
        assert_eq!(inp(&mut s, &tab, 0, 1), "=A1*2");
        // overlapping areas: one row down
        s.move_block(&tab, 0, 0, 1, 0, 1, 0).unwrap();
        assert_eq!((inp(&mut s, &tab, 0, 0), inp(&mut s, &tab, 1, 0), inp(&mut s, &tab, 2, 0)), ("".into(), "5".into(), "=A2+1".into()));
    }

    #[test]
    fn a_range_partly_inside_a_move_keeps_its_shape() {
        let (mut s, tab) = sheet();
        for r in 0..10 {
            s.set_cell(&tab, r, 0, &(r + 1).to_string()).unwrap();
        }
        s.set_cell(&tab, 0, 2, "=SUM(A1:A10)").unwrap();
        s.set_cell(&tab, 1, 2, "=SUM(A1:A2)+A2").unwrap();
        s.cond_set(&tab, r##"{"range":"A1:A2","k":"fx","a":"=A1>1","bg":"#ff0000"}"##).unwrap();
        s.cond_set(&tab, r##"{"range":"A1:A5","k":"gt","a":"0","fc":"#00ff00"}"##).unwrap();
        s.move_block(&tab, 0, 0, 1, 0, 0, 4).unwrap();
        assert_eq!(inp(&mut s, &tab, 0, 2), "=SUM(A1:A10)", "partly inside: unchanged, as in other spreadsheets");
        assert_eq!(inp(&mut s, &tab, 1, 2), "=SUM(E1:E2)+E2", "all inside: follows");
        assert_eq!(shown(&mut s, &tab, 0, 2), "52");
        let rules = s.cond_rules(&tab).unwrap();
        assert_eq!((rules[0].range.as_str(), rules[0].rule.a.as_str()), ("E1:E2", "=E1>1"), "a rule all inside moves, its formula too");
        assert_eq!(rules[1].range, "A1:A5", "a rule only partly inside stays");
        assert!(s.undo().unwrap());
        assert_eq!(s.cond_rules(&tab).unwrap()[0].range, "A1:A2");
    }

    #[test]
    fn the_fill_handle_continues_series() {
        let (mut s, tab) = sheet();
        let set = |s: &mut SheetDoc, c: usize, vals: &[&str]| for (r, v) in vals.iter().enumerate() { s.set_cell(&tab, r, c, v).unwrap() };
        set(&mut s, 0, &["1", "3"]);
        set(&mut s, 1, &["7"]);
        set(&mut s, 2, &["2026-01-30"]);
        set(&mut s, 3, &["Item 09"]);
        set(&mut s, 4, &["=A1*10"]);
        set(&mut s, 5, &["a", "b"]);
        s.format_range(&tab, 0, 5, 0, 5, "toggle:b").unwrap();
        s.fill_to(&tab, [0, 0, 0, 5], [0, 0, 3, 6]).unwrap_err();
        s.fill_to(&tab, [0, 0, 0, 5], [0, 1, 3, 5]).unwrap_err();
        s.fill_to(&tab, [0, 0, 1, 0], [0, 0, 4, 0]).unwrap();
        s.fill_to(&tab, [0, 1, 0, 5], [0, 1, 3, 5]).unwrap();
        let col = |s: &mut SheetDoc, c: usize| (0..4).map(|r| inp(s, &tab, r, c)).collect::<Vec<_>>();
        assert_eq!(col(&mut s, 0), ["1", "3", "5", "7"]);
        assert_eq!(inp(&mut s, &tab, 4, 0), "9");
        assert_eq!(col(&mut s, 1), ["7", "7", "7", "7"]);
        assert_eq!(col(&mut s, 2), ["2026-01-30", "2026-01-31", "2026-02-01", "2026-02-02"]);
        assert_eq!(col(&mut s, 3), ["Item 09", "Item 10", "Item 11", "Item 12"]);
        assert_eq!(col(&mut s, 4), ["=A1*10", "=A2*10", "=A3*10", "=A4*10"]);
        assert_eq!(col(&mut s, 5), ["a", "a", "a", "a"]);
        assert_eq!(tokens(&mut s, &tab, 3, 5), "b", "formats repeat");
        // upwards and leftwards
        s.set_cell(&tab, 10, 0, "3").unwrap();
        s.set_cell(&tab, 11, 0, "4").unwrap();
        s.fill_to(&tab, [10, 0, 11, 0], [8, 0, 11, 0]).unwrap();
        assert_eq!((inp(&mut s, &tab, 8, 0), inp(&mut s, &tab, 9, 0)), ("1".into(), "2".into()));
        s.set_cell(&tab, 12, 3, "0.1").unwrap();
        s.set_cell(&tab, 12, 4, "0.2").unwrap();
        s.fill_to(&tab, [12, 3, 12, 4], [12, 3, 12, 6]).unwrap();
        assert_eq!(inp(&mut s, &tab, 12, 6), "0.4");
        assert!(s.undo().unwrap());
        assert_eq!(inp(&mut s, &tab, 12, 6), "");
    }

    #[test]
    fn moving_rows_reorders_them_and_formulas_follow() {
        let (mut s, tab) = sheet();
        for (r, v) in ["a", "b", "c", "d"].iter().enumerate() {
            s.set_cell(&tab, r, 0, v).unwrap();
        }
        s.set_cell(&tab, 0, 1, "=A1").unwrap();
        s.move_lines(&tab, Axis::Row, 0, 1, 2).unwrap();
        assert_eq!((0..4).map(|r| inp(&mut s, &tab, r, 0)).collect::<Vec<_>>(), ["b", "c", "a", "d"]);
        assert_eq!(inp(&mut s, &tab, 2, 1), "=A3");
        s.move_lines(&tab, Axis::Row, 2, 2, 0).unwrap();
        assert_eq!((0..4).map(|r| inp(&mut s, &tab, r, 0)).collect::<Vec<_>>(), ["a", "d", "b", "c"]);
        s.move_lines(&tab, Axis::Col, 0, 1, 1).unwrap();
        assert_eq!(inp(&mut s, &tab, 0, 1), "a");
        assert!(s.move_lines(&tab, Axis::Row, 0, 2, 999).is_err());
        assert!(s.undo().unwrap());
        assert_eq!(inp(&mut s, &tab, 0, 0), "a");
    }

    #[test]
    fn iso_dates_round_trip() {
        assert_eq!(iso_days("1970-01-01"), Some(0));
        assert_eq!(iso_days("2024-02-29").map(civil_from_days), Some((2024, 2, 29)));
        assert_eq!(iso_days("2023-02-29"), None);
        assert_eq!(iso_days("2023-2-28"), None);
    }
}
