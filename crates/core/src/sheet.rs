//! Spreadsheet documents. One sheet is one Loro document; IronCalc evaluates a model built from it.
//!
//! Layout of the document (see docs/DESIGN.md, "Phase 2"):
//! - `tabs`: movable list of tab ids (the order of the tabs);
//! - `t`: map tab id -> map `{name, rows, cols, cells, fmt, colw}` where `rows` and `cols` are movable
//!   lists of stable ids (their order is the order on screen), `cells` maps `"<row id>.<col id>"` to the
//!   user's input text, `fmt` maps the same key to a small format string (the first versions' format; still
//!   read, never written again) and `colw` maps a column id to a width;
//! - `fp_<tab>`: root map of the cell formats, one key per property, `"<row id>.<col id>.<prop>"` (see format.rs);
//! - `lp_<tab>`: root map of the layout properties: `rh.<row id>` height, `hr.<row id>` and `hc.<col id>` hidden,
//!   `mg.<id>` a merged area `"<row>.<col>.<row>.<col>"` (corner ids), `fr` and `fc` frozen counts, `gl` gridlines,
//!   `cf.<id>` a conditional formatting rule (JSON, see cond.rs).
//!   Root containers have fixed names, so two devices that both write the first format of a sheet never replace
//!   each other's container. Documents of the first versions have neither map and open unchanged.
//!
//! A formula is stored with its references as ids, `⟦row:col⟧` (or `⟦tab!row:col⟧`, flags `:R` and `:C`
//! for `$` rows and columns), and shown and evaluated as A1 text built from the current order.

use crate::csv;
use crate::crypto::random;
use crate::error::{err, Error, Result};
use crate::format::{self as fmt, CellP};
use ironcalc_base::cell::CellValue;
use ironcalc_base::types::{CellType, MergedCell, Style};
use ironcalc_base::Model;
use loro::{
    CounterSpan, Container, ExportMode, IdSpan, LoroDoc, LoroMap, LoroMovableList, LoroValue, UndoManager, ValueOrContainer,
    VersionVector,
};
use serde::Serialize;
use std::collections::{HashMap, HashSet};

mod scripts;
pub use scripts::*;

pub const DEFAULT_ROWS: usize = 1000;
pub const DEFAULT_COLS: usize = 26;
pub const MAX_ROWS: usize = 100_000;
pub const MAX_COLS: usize = 702;
/// Most cells one format command writes.
const MAX_FORMAT_CELLS: usize = 300_000;
/// Most frozen rows and columns (a pane that fills the screen is useless, and a page builds every frozen line).
pub const MAX_FREEZE_ROWS: usize = 50;
pub const MAX_FREEZE_COLS: usize = 26;
/// Most merged areas a tab honours (the first ones by id, the same on every device).
pub const MAX_MERGES: usize = 10_000;
/// Most distinct cell styles an exported file gets (IronCalc's style table is a linear scan).
const MAX_EXPORT_STYLES: usize = 2_000;
/// Most CRDT operations in one uploaded update, so one update stays well below the node's body limit.
const MAX_OPS_PER_UPDATE: i32 = 20_000;
const OPEN: char = '\u{27E6}';
const CLOSE: char = '\u{27E7}';

fn new_id() -> String {
    const A: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    random::<10>().iter().map(|b| A[(*b & 31) as usize] as char).collect()
}

fn vstr(v: Option<ValueOrContainer>) -> Option<String> {
    match v? {
        ValueOrContainer::Value(LoroValue::String(s)) => Some(s.to_string()),
        _ => None,
    }
}
fn child_map(m: &LoroMap, key: &str) -> Option<LoroMap> {
    match m.get(key)? {
        ValueOrContainer::Container(Container::Map(x)) => Some(x),
        _ => None,
    }
}
fn child_list(m: &LoroMap, key: &str) -> Option<LoroMovableList> {
    match m.get(key)? {
        ValueOrContainer::Container(Container::MovableList(x)) => Some(x),
        _ => None,
    }
}

// ---------------------------------------------------------------- A1 and id formulas

pub fn col_name(mut i: usize) -> String {
    let mut s = Vec::new();
    loop {
        s.push(b'A' + (i % 26) as u8);
        if i < 26 {
            break;
        }
        i = i / 26 - 1;
    }
    s.reverse();
    String::from_utf8(s).unwrap()
}

fn letters_to_col(l: &str) -> usize {
    l.bytes().fold(0usize, |a, b| a * 26 + (b.to_ascii_uppercase() - b'A') as usize + 1) - 1
}

#[derive(Debug, Clone, PartialEq)]
enum A1 {
    Lit(String),
    Ref { tab: Option<String>, row: usize, col: usize, rabs: bool, cabs: bool },
}

fn is_tok(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '.' || c == '$'
}

/// `(row, col, row absolute, col absolute)`, all zero based, for a token like `$B$12`.
fn parse_ref(tok: &str) -> Option<(usize, usize, bool, bool)> {
    let b = tok.as_bytes();
    let mut k = 0;
    let cabs = b.first() == Some(&b'$');
    if cabs {
        k = 1;
    }
    let ls = k;
    while k < b.len() && b[k].is_ascii_alphabetic() {
        k += 1;
    }
    let nl = k - ls;
    if nl == 0 || nl > 3 {
        return None;
    }
    let col = letters_to_col(&tok[ls..k]);
    let rabs = b.get(k) == Some(&b'$');
    if rabs {
        k += 1;
    }
    let ds = k;
    while k < b.len() && b[k].is_ascii_digit() {
        k += 1;
    }
    if k != b.len() || k == ds || k - ds > 7 {
        return None;
    }
    let row: usize = tok[ds..].parse().ok()?;
    if row == 0 || row > 1_048_576 || col > 16383 {
        return None;
    }
    Some((row - 1, col, rabs, cabs))
}

fn quote_tab(name: &str) -> String {
    let plain = !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_') && !name.chars().next().unwrap().is_ascii_digit();
    if plain {
        format!("{name}!")
    } else {
        format!("'{}'!", name.replace('\'', "''"))
    }
}

fn fmt_ref(tab: Option<&str>, row: usize, col: usize, rabs: bool, cabs: bool) -> String {
    format!("{}{}{}{}{}", tab.map(quote_tab).unwrap_or_default(), if cabs { "$" } else { "" }, col_name(col), if rabs { "$" } else { "" }, row + 1)
}

fn scan_a1(s: &str) -> Vec<A1> {
    let ch: Vec<char> = s.chars().collect();
    let n = ch.len();
    let mut out: Vec<A1> = Vec::new();
    let mut lit = String::new();
    let mut i = 0;
    let read_token = |mut j: usize| {
        let st = j;
        while j < n && is_tok(ch[j]) {
            j += 1;
        }
        (ch[st..j].iter().collect::<String>(), j)
    };
    macro_rules! flush {
        () => {
            if !lit.is_empty() {
                out.push(A1::Lit(std::mem::take(&mut lit)));
            }
        };
    }
    while i < n {
        let c = ch[i];
        if c == '"' {
            let st = i;
            i += 1;
            while i < n {
                if ch[i] == '"' {
                    if i + 1 < n && ch[i + 1] == '"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            lit.extend(&ch[st..i]);
            continue;
        }
        let tab: Option<String>;
        let st = i;
        if c == '\'' {
            let mut j = i + 1;
            let mut name = String::new();
            let mut closed = false;
            while j < n {
                if ch[j] == '\'' {
                    if j + 1 < n && ch[j + 1] == '\'' {
                        name.push('\'');
                        j += 2;
                        continue;
                    }
                    j += 1;
                    closed = true;
                    break;
                }
                name.push(ch[j]);
                j += 1;
            }
            if closed && j < n && ch[j] == '!' {
                tab = Some(name);
                i = j + 1;
            } else {
                lit.push(c);
                i += 1;
                continue;
            }
        } else if is_tok(c) {
            let (tok, end) = read_token(i);
            if end < n && ch[end] == '!' {
                tab = Some(tok);
                i = end + 1;
            } else {
                match parse_ref(&tok) {
                    Some((row, col, rabs, cabs)) if !(end < n && ch[end] == '(') => {
                        flush!();
                        out.push(A1::Ref { tab: None, row, col, rabs, cabs });
                    }
                    _ => lit.push_str(&tok),
                }
                i = end;
                continue;
            }
        } else {
            lit.push(c);
            i += 1;
            continue;
        }
        // after a sheet prefix: a reference must follow
        let (tok, end) = read_token(i);
        match parse_ref(&tok) {
            Some((row, col, rabs, cabs)) if !(end < n && ch[end] == '(') => {
                flush!();
                out.push(A1::Ref { tab, row, col, rabs, cabs });
                i = end;
            }
            _ => {
                lit.extend(&ch[st..i]);
            }
        }
    }
    flush!();
    // Sheet2!A1:B2: the second reference belongs to the same tab.
    for k in 2..out.len() {
        if let (A1::Ref { tab: t0, .. }, A1::Lit(l), A1::Ref { tab: None, .. }) = (&out[k - 2], &out[k - 1], &out[k]) {
            if l == ":" && t0.is_some() {
                let t = t0.clone();
                if let A1::Ref { tab, .. } = &mut out[k] {
                    *tab = t;
                }
            }
        }
    }
    out
}

fn a1_text(p: &[A1]) -> String {
    let mut s = String::new();
    for (k, x) in p.iter().enumerate() {
        match x {
            A1::Lit(l) => s.push_str(l),
            A1::Ref { tab, row, col, rabs, cabs } => {
                let inherited = k >= 2 && matches!(&p[k - 1], A1::Lit(l) if l == ":") && matches!(&p[k - 2], A1::Ref { tab: t0, .. } if t0 == tab);
                s.push_str(&fmt_ref(if inherited { None } else { tab.as_deref() }, *row, *col, *rabs, *cabs));
            }
        }
    }
    s
}

#[derive(Debug, Clone, PartialEq)]
enum Id {
    Lit(String),
    Ref { tab: Option<String>, row: String, col: String, rabs: bool, cabs: bool },
}

fn scan_id(s: &str) -> Vec<Id> {
    let mut out = Vec::new();
    let mut lit = String::new();
    let ch: Vec<char> = s.chars().collect();
    let n = ch.len();
    let mut i = 0;
    while i < n {
        let c = ch[i];
        if c == '"' {
            let st = i;
            i += 1;
            while i < n {
                if ch[i] == '"' {
                    if i + 1 < n && ch[i + 1] == '"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            lit.extend(&ch[st..i]);
        } else if c == OPEN {
            let Some(len) = ch[i + 1..].iter().position(|x| *x == CLOSE) else {
                lit.push(c);
                i += 1;
                continue;
            };
            let inner: String = ch[i + 1..i + 1 + len].iter().collect();
            let (tab, rest) = match inner.split_once('!') {
                Some((t, r)) => (Some(t.to_string()), r.to_string()),
                None => (None, inner.clone()),
            };
            let parts: Vec<&str> = rest.split(':').collect();
            if parts.len() >= 2 {
                if !lit.is_empty() {
                    out.push(Id::Lit(std::mem::take(&mut lit)));
                }
                let flags = parts.get(2).copied().unwrap_or("");
                out.push(Id::Ref { tab, row: parts[0].to_string(), col: parts[1].to_string(), rabs: flags.contains('R'), cabs: flags.contains('C') });
            } else {
                lit.extend(&ch[i..i + len + 2]);
            }
            i += len + 2;
        } else {
            lit.push(c);
            i += 1;
        }
    }
    if !lit.is_empty() {
        out.push(Id::Lit(lit));
    }
    out
}

fn id_text(p: &[Id]) -> String {
    let mut s = String::new();
    for x in p {
        match x {
            Id::Lit(l) => s.push_str(l),
            Id::Ref { tab, row, col, rabs, cabs } => {
                s.push(OPEN);
                if let Some(t) = tab {
                    s.push_str(t);
                    s.push('!');
                }
                s.push_str(row);
                s.push(':');
                s.push_str(col);
                if *rabs || *cabs {
                    s.push(':');
                    if *rabs {
                        s.push('R');
                    }
                    if *cabs {
                        s.push('C');
                    }
                }
                s.push(CLOSE);
            }
        }
    }
    s
}

#[derive(Debug, Clone)]
struct TabLayout {
    id: String,
    name: String,
    rows: Vec<String>,
    cols: Vec<String>,
    row_ix: HashMap<String, usize>,
    col_ix: HashMap<String, usize>,
}

#[derive(Debug, Clone, Default)]
struct Layouts {
    tabs: Vec<TabLayout>,
}

impl Layouts {
    fn by_id(&self, id: &str) -> Option<&TabLayout> {
        self.tabs.iter().find(|t| t.id == id)
    }
    fn by_name(&self, name: &str) -> Option<&TabLayout> {
        self.tabs.iter().find(|t| t.name.eq_ignore_ascii_case(name) || t.name.to_lowercase() == name.to_lowercase())
    }
    fn index_of(&self, id: &str) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }
}

/// Stored (id form) to A1 text as the user sees it and as IronCalc reads it.
fn id_to_a1(stored: &str, cur: &str, lay: &Layouts) -> String {
    if !stored.contains(OPEN) {
        return stored.to_string();
    }
    let p = scan_id(stored);
    let eff = |t: &Option<String>| t.clone().unwrap_or_else(|| cur.to_string());
    let mut out = String::new();
    for (k, x) in p.iter().enumerate() {
        match x {
            Id::Lit(l) => out.push_str(l),
            Id::Ref { tab, row, col, rabs, cabs } => {
                let te = eff(tab);
                let Some(t) = lay.by_id(&te) else {
                    out.push_str("#REF!");
                    continue;
                };
                let (Some(r), Some(c)) = (t.row_ix.get(row), t.col_ix.get(col)) else {
                    out.push_str("#REF!");
                    continue;
                };
                let inherited = k >= 2 && matches!(&p[k - 1], Id::Lit(l) if l == ":") && matches!(&p[k - 2], Id::Ref { tab: t0, .. } if eff(t0) == te);
                let prefix = if te != cur && !inherited { Some(t.name.as_str()) } else { None };
                out.push_str(&fmt_ref(prefix, *r, *c, *rabs, *cabs));
            }
        }
    }
    out
}

/// The sizes (rows, columns) each tab must have for every reference in `input` to resolve.
fn needed_sizes(input: &str, cur: &str, lay: &Layouts) -> HashMap<String, (usize, usize)> {
    let mut m: HashMap<String, (usize, usize)> = HashMap::new();
    for p in scan_a1(input) {
        if let A1::Ref { tab, row, col, .. } = p {
            let t = match &tab {
                Some(n) => lay.by_name(n),
                None => lay.by_id(cur),
            };
            if let Some(t) = t {
                if row < MAX_ROWS && col < MAX_COLS {
                    let e = m.entry(t.id.clone()).or_insert((0, 0));
                    e.0 = e.0.max(row + 1);
                    e.1 = e.1.max(col + 1);
                }
            }
        }
    }
    m
}

/// A1 text typed by the user to stored (id) form. References that cannot be resolved stay as text.
fn a1_to_stored(input: &str, cur: &str, lay: &Layouts) -> String {
    let pieces = scan_a1(input);
    if !pieces.iter().any(|p| matches!(p, A1::Ref { .. })) {
        return input.to_string();
    }
    let mut out = Vec::new();
    let mut k = 0;
    while k < pieces.len() {
        match &pieces[k] {
            A1::Lit(l) => out.push(Id::Lit(l.clone())),
            r @ A1::Ref { tab, row, col, rabs, cabs } => {
                let t = match tab {
                    Some(n) => lay.by_name(n),
                    None => lay.by_id(cur),
                };
                match t.and_then(|t| Some((t, t.rows.get(*row)?, t.cols.get(*col)?))) {
                    Some((t, rid, cid)) => out.push(Id::Ref {
                        tab: if t.id == cur { None } else { Some(t.id.clone()) },
                        row: rid.clone(),
                        col: cid.clone(),
                        rabs: *rabs,
                        cabs: *cabs,
                    }),
                    None => out.push(Id::Lit(a1_text(std::slice::from_ref(r)))),
                }
            }
        }
        k += 1;
    }
    // merge neighbouring literals so the stored text equals what scan_id would produce
    id_text(&out)
}

/// Shifts the relative references of an A1 formula by (dr, dc), as filling or pasting does.
pub fn shift_formula(input: &str, dr: i64, dc: i64) -> String {
    if !input.starts_with('=') {
        return input.to_string();
    }
    let mut p = scan_a1(input);
    for x in p.iter_mut() {
        if let A1::Ref { row, col, rabs, cabs, .. } = x {
            let nr = if *rabs { *row as i64 } else { *row as i64 + dr };
            let nc = if *cabs { *col as i64 } else { *col as i64 + dc };
            if !(0..1_048_576).contains(&nr) || !(0..16384).contains(&nc) {
                *x = A1::Lit("#REF!".into());
            } else {
                *row = nr as usize;
                *col = nc as usize;
            }
        }
    }
    a1_text(&p)
}

/// The formula of the cell at (`sr`, `sc`) pasted transposed at (`dr`, `dc`): a relative reference keeps pointing at
/// the same cell of the transposed block (its row and column offsets swap), an absolute one stays. `None` if a
/// reference is mixed (`$A1`, `A$1`): it has no exact transposed form, so the caller pastes the value instead.
pub fn transpose_formula(input: &str, sr: usize, sc: usize, dr: usize, dc: usize) -> Option<String> {
    if !input.starts_with('=') {
        return Some(input.to_string());
    }
    let mut p = scan_a1(input);
    for x in p.iter_mut() {
        if let A1::Ref { row, col, rabs, cabs, .. } = x {
            match (*rabs, *cabs) {
                (true, true) => {}
                (false, false) => {
                    let nr = dr as i64 + (*col as i64 - sc as i64);
                    let nc = dc as i64 + (*row as i64 - sr as i64);
                    if !(0..1_048_576).contains(&nr) || !(0..16384).contains(&nc) {
                        *x = A1::Lit("#REF!".into());
                    } else {
                        *row = nr as usize;
                        *col = nc as usize;
                    }
                }
                _ => return None,
            }
        }
    }
    Some(a1_text(&p))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Axis {
    Row,
    Col,
}

impl Axis {
    pub fn parse(s: &str) -> Result<Axis> {
        match s {
            "row" => Ok(Axis::Row),
            "col" => Ok(Axis::Col),
            _ => err("axis must be row or col"),
        }
    }
}

/// After deleting positions `a..b` of `axis` in tab `target` (order before deletion in `order`),
/// range ends that pointed at deleted lines move to the nearest surviving line; ranges with nothing left
/// become `#REF!`. Returns the new stored text.
fn shrink_ranges(stored: &str, cell_tab: &str, target: &str, axis: Axis, order: &[String], ix: &HashMap<String, usize>, a: usize, b: usize) -> String {
    let mut p = scan_id(stored);
    let key = |r: &Id| -> Option<(String, String)> {
        match r {
            Id::Ref { tab, row, col, .. } => Some((tab.clone().unwrap_or_else(|| cell_tab.to_string()), if axis == Axis::Row { row.clone() } else { col.clone() })),
            _ => None,
        }
    };
    let mut k = 0;
    while k + 2 < p.len() {
        let (Some((t1, id1)), true, Some((t2, id2))) = (key(&p[k]), matches!(&p[k + 1], Id::Lit(l) if l == ":"), key(&p[k + 2])) else {
            k += 1;
            continue;
        };
        let (Some(&p1), Some(&p2)) = (ix.get(&id1), ix.get(&id2)) else {
            k += 1;
            continue;
        };
        if t1 != target || t2 != target || !((a..b).contains(&p1) || (a..b).contains(&p2)) {
            k += 1;
            continue;
        }
        let (d1, d2) = ((a..b).contains(&p1), (a..b).contains(&p2));
        let new1 = if d1 { order.get(b).cloned() } else { Some(id1) };
        let new2 = if d2 { a.checked_sub(1).and_then(|x| order.get(x).cloned()) } else { Some(id2) };
        let (pos1, pos2) = (if d1 { b } else { p1 }, if d2 { a.saturating_sub(1) } else { p2 });
        match (new1, new2) {
            (Some(n1), Some(n2)) if pos1 <= pos2 => {
                if let Id::Ref { row, col, .. } = &mut p[k] {
                    *(if axis == Axis::Row { row } else { col }) = n1;
                }
                if let Id::Ref { row, col, .. } = &mut p[k + 2] {
                    *(if axis == Axis::Row { row } else { col }) = n2;
                }
                k += 3;
            }
            _ => {
                p.splice(k..k + 3, [Id::Lit("#REF!".into())]);
                k += 1;
            }
        }
    }
    id_text(&p)
}

// ---------------------------------------------------------------- formats and numbers

/// Number formats: `num` (1,234.50), `int` (1,235), `pct` (12.50%), `cur` ($1,234.50), `sci` (1.23E+3).
pub fn fmt_number(n: f64, code: &str) -> Option<String> {
    if !fmt::native_code(code) {
        return None;
    }
    fmt::fmt_number(n, code, None)
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct CellView {
    /// text shown
    pub d: String,
    /// input in A1 form
    pub i: String,
    /// format tokens: `b`, `i`, `f:<code>`
    pub f: String,
    /// kind: n number, s text, e error, b boolean, space empty
    pub k: char,
    /// the other formats, only those that are set
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p: Option<PView>,
    /// what conditional formatting adds on top of the cell's own formats (see cond.rs)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cf: Option<CfView>,
}

/// The formats of a cell besides bold, italic and the number format code.
#[derive(Serialize, Debug, Clone, PartialEq, Default)]
pub struct PView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub u: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fs: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ha: Option<char>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub va: Option<char>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wr: Option<char>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dp: Option<u8>,
    /// borders: `"<style>:<#rrggbb>"`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub br: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bb: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bl: Option<String>,
}

impl PView {
    fn of(p: &CellP) -> Option<PView> {
        let v = PView { u: p.u.filter(|x| *x), x: p.s.filter(|x| *x), fc: p.fc.clone(), bg: p.bg.clone(), fs: p.fs, ha: p.ha, va: p.va, wr: p.wr, dp: p.dp, bt: p.bd[0].clone(), br: p.bd[1].clone(), bb: p.bd[2].clone(), bl: p.bd[3].clone() };
        (v != PView::default()).then_some(v)
    }
}

#[derive(Serialize, Debug, Clone)]
pub struct TabInfo {
    pub id: String,
    pub name: String,
}

#[derive(Serialize, Debug, Clone)]
pub struct TabSize {
    pub rows: usize,
    pub cols: usize,
    pub widths: Vec<f64>,
    /// custom row heights `[row, height]`
    pub rh: Vec<(usize, f64)>,
    /// hidden rows and columns
    pub hr: Vec<usize>,
    pub hc: Vec<usize>,
    /// merged areas `[row0, col0, row1, col1]`
    pub mg: Vec<[usize; 4]>,
    /// frozen rows and columns
    pub fr: usize,
    pub fc: usize,
    /// show gridlines
    pub gl: bool,
    /// the filter `[header row, first column, last column]`, the columns that have a condition, the rows it hides
    /// (the view only: the data is untouched), and whether the filter was too large to apply
    pub flt: Option<[usize; 3]>,
    pub fcols: Vec<usize>,
    pub fh: Vec<usize>,
    pub fover: bool,
}

pub fn valid_tab_name(n: &str) -> Result<()> {
    let t = n.trim();
    if t.is_empty() || t.chars().count() > 31 || t.chars().any(|c| "[]:*?/\\".contains(c) || c.is_control()) || t.starts_with('\'') || t.ends_with('\'') {
        return err("tab names have 1 to 31 characters and cannot contain []:*?/\\");
    }
    Ok(())
}

struct TabH {
    rows: LoroMovableList,
    cols: LoroMovableList,
    cells: LoroMap,
    /// formats of the first versions (read only)
    fmt: LoroMap,
    colw: LoroMap,
    /// cell format properties and layout properties (root maps, see the module comment)
    fp: LoroMap,
    lp: LoroMap,
    name: LoroMap,
}

fn tab_handles(doc: &LoroDoc, id: &str) -> Result<TabH> {
    let m = child_map(&doc.get_map("t"), id).ok_or_else(|| Error("tab not found".into()))?;
    let bad = || Error("damaged sheet".into());
    Ok(TabH {
        rows: child_list(&m, "rows").ok_or_else(bad)?,
        cols: child_list(&m, "cols").ok_or_else(bad)?,
        cells: child_map(&m, "cells").ok_or_else(bad)?,
        fmt: child_map(&m, "fmt").ok_or_else(bad)?,
        colw: child_map(&m, "colw").ok_or_else(bad)?,
        fp: doc.get_map(format!("fp_{id}").as_str()),
        lp: doc.get_map(format!("lp_{id}").as_str()),
        name: m,
    })
}

/// Everything about formats and layout of one tab, read from the document (never trusted: each value is parsed).
#[derive(Default, Clone, Debug)]
struct TabFmt {
    /// `"<row id>.<col id>"` -> properties (the first versions' tokens folded in)
    cells: HashMap<String, CellP>,
    /// merge id -> corner ids `[row0, col0, row1, col1]`
    merges: Vec<(String, [String; 4])>,
    row_h: HashMap<String, f64>,
    hide_r: HashSet<String>,
    hide_c: HashSet<String>,
    fr: usize,
    fc: usize,
    grid: bool,
    /// the filter: `[header row id, first column id, last column id]`, and its conditions by column id (see data.rs)
    filter: Option<[String; 3]>,
    fconds: Vec<(String, String)>,
    /// conditional formatting rules by id, in their order (see cond.rs)
    cf: Vec<(String, cond::Rule)>,
}

fn read_fmt(h: &TabH) -> TabFmt {
    let mut f = TabFmt { grid: true, ..TabFmt::default() };
    h.fp.for_each(|k, v| {
        if let (Some((rc, prop)), ValueOrContainer::Value(LoroValue::String(s))) = (k.rsplit_once('.'), v) {
            f.cells.entry(rc.to_string()).or_default().set(prop, &s);
        }
    });
    let mut legacy = Vec::new();
    h.fmt.for_each(|k, v| {
        if let ValueOrContainer::Value(LoroValue::String(s)) = v {
            legacy.push((k.to_string(), s.to_string()));
        }
    });
    for (k, tokens) in legacy {
        let p = f.cells.remove(&k).unwrap_or_default().with_legacy(&tokens);
        f.cells.insert(k, p);
    }
    f.cells.retain(|_, p| !p.is_empty());
    h.lp.for_each(|k, v| {
        let ValueOrContainer::Value(v) = v else { return };
        let ids_ok = |s: &str| !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_alphanumeric());
        match (k.split_once('.'), v) {
            (Some(("rh", id)), LoroValue::Double(x)) if x.is_finite() => {
                f.row_h.insert(id.to_string(), x.clamp(MIN_ROW_H, MAX_ROW_H));
            }
            (Some(("hr", id)), LoroValue::Bool(true)) => {
                f.hide_r.insert(id.to_string());
            }
            (Some(("hc", id)), LoroValue::Bool(true)) => {
                f.hide_c.insert(id.to_string());
            }
            (Some(("mg", id)), LoroValue::String(s)) => {
                let p: Vec<&str> = s.split('.').collect();
                if p.len() == 4 && p.iter().all(|x| ids_ok(x)) {
                    f.merges.push((id.to_string(), [p[0].into(), p[1].into(), p[2].into(), p[3].into()]));
                }
            }
            (Some(("fv", id)), LoroValue::String(s)) if ids_ok(id) && s.len() <= data::MAX_COND_BYTES && f.fconds.len() < MAX_COLS => {
                f.fconds.push((id.to_string(), s.to_string()));
            }
            (None, LoroValue::String(s)) if k == "fl" => {
                let p: Vec<&str> = s.split('.').collect();
                if p.len() == 3 && p.iter().all(|x| ids_ok(x)) {
                    f.filter = Some([p[0].into(), p[1].into(), p[2].into()]);
                }
            }
            (None, LoroValue::I64(n)) if k == "fr" => f.fr = (n.max(0) as usize).min(MAX_FREEZE_ROWS),
            (None, LoroValue::I64(n)) if k == "fc" => f.fc = (n.max(0) as usize).min(MAX_FREEZE_COLS),
            (None, LoroValue::Bool(b)) if k == "gl" => f.grid = b,
            (Some(("cf", id)), LoroValue::String(s)) => {
                if let Some(r) = cond::Rule::parse(id, &s) {
                    f.cf.push((id.to_string(), r));
                }
            }
            _ => {}
        }
    });
    cond::order(&mut f.cf);
    f
}

pub const MIN_ROW_H: f64 = 8.0;
pub const MAX_ROW_H: f64 = 400.0;

mod clip;
mod cond;
mod data;
pub use clip::MAX_CLIP_CELLS;
pub use cond::{CfView, RuleView, MAX_RULES, MAX_RULE_CELLS};
pub use data::{FilterInfo, FindOpts, FindResult, Hit, ReplaceResult};

/// A merged area in positions, inclusive.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Merge {
    r0: usize,
    c0: usize,
    r1: usize,
    c1: usize,
}

/// The merges of a tab as positions: ones whose corners no longer exist or that cover one cell are dropped, only the
/// first `MAX_MERGES` by id are honoured, and of two that overlap the one with the smaller id wins (the same on every
/// device). Overlaps are found through buckets of 64 x 64 cells, so the cost does not grow with the square of the count.
fn resolve_merges(f: &TabFmt, t: &TabLayout) -> Vec<(String, Merge)> {
    const BUCKET: usize = 64;
    let mut all: Vec<(String, Merge)> = f
        .merges
        .iter()
        .filter_map(|(id, c)| {
            let (a, b) = (*t.row_ix.get(&c[0])?, *t.row_ix.get(&c[2])?);
            let (x, y) = (*t.col_ix.get(&c[1])?, *t.col_ix.get(&c[3])?);
            let m = Merge { r0: a.min(b), c0: x.min(y), r1: a.max(b), c1: x.max(y) };
            ((m.r0, m.c0) != (m.r1, m.c1)).then(|| (id.clone(), m))
        })
        .collect();
    all.sort_by(|a, b| a.0.cmp(&b.0));
    all.truncate(MAX_MERGES);
    let mut out: Vec<(String, Merge)> = Vec::new();
    // accepted areas are disjoint, so the buckets they fill are few (about their area / 4096 plus one each) and the total small
    let mut buckets: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
    for (id, m) in all {
        let cells = || (m.r0 / BUCKET..=m.r1 / BUCKET).flat_map(move |rb| (m.c0 / BUCKET..=m.c1 / BUCKET).map(move |cb| (rb, cb)));
        let hit = cells().any(|k| {
            buckets.get(&k).is_some_and(|v| v.iter().any(|&i| {
                let o = &out[i].1;
                o.r0 <= m.r1 && m.r0 <= o.r1 && o.c0 <= m.c1 && m.c0 <= o.c1
            }))
        });
        if !hit {
            for k in cells() {
                buckets.entry(k).or_default().push(out.len());
            }
            out.push((id, m));
        }
    }
    out
}

/// The ends of an area along an axis when the lines `a..b` are deleted: an end inside moves to the nearest surviving
/// line. `None` if neither end is deleted, `Some(None)` if nothing of the area is left, else the new (low, high) ends.
#[allow(clippy::type_complexity)]
fn surviving_ends(order: &[String], e0: (usize, &String), e1: (usize, &String), a: usize, b: usize) -> Option<Option<((usize, String), (usize, String))>> {
    let ((lo, lo_id), (hi, hi_id)) = if e0.0 <= e1.0 { (e0, e1) } else { (e1, e0) };
    let (lo_del, hi_del) = ((a..b).contains(&lo), (a..b).contains(&hi));
    if !lo_del && !hi_del {
        return None;
    }
    let new_lo = if lo_del { order.get(b).map(|x| (b, x.clone())) } else { Some((lo, lo_id.clone())) };
    let new_hi = if hi_del { a.checked_sub(1).and_then(|x| order.get(x)).map(|x| (a - 1, x.clone())) } else { Some((hi, hi_id.clone())) };
    Some(match (new_lo, new_hi) {
        (Some(l), Some(h)) if l.0 <= h.0 => Some((l, h)),
        _ => None,
    })
}

fn list_ids(l: &LoroMovableList) -> Vec<String> {
    let mut seen = HashSet::new();
    l.to_vec()
        .into_iter()
        .filter_map(|v| match v {
            LoroValue::String(s) => Some(s.to_string()),
            _ => None,
        })
        .filter(|s| seen.insert(s.clone()))
        .collect()
}

fn build_layouts(doc: &LoroDoc) -> Layouts {
    let tabs = doc.get_movable_list("tabs");
    let t = doc.get_map("t");
    let (mut seen, mut names) = (HashSet::new(), HashSet::new());
    let mut out = Vec::new();
    for id in list_ids(&tabs) {
        if !seen.insert(id.clone()) {
            continue;
        }
        let Some(m) = child_map(&t, &id) else { continue };
        let (Some(rl), Some(cl)) = (child_list(&m, "rows"), child_list(&m, "cols")) else { continue };
        let base = vstr(m.get("name")).unwrap_or_else(|| "Sheet".into());
        let mut name = base.clone();
        let mut n = 2;
        while !names.insert(name.to_lowercase()) {
            name = format!("{base} ({n})");
            n += 1;
        }
        let (rows, cols) = (list_ids(&rl), list_ids(&cl));
        let row_ix = rows.iter().enumerate().map(|(i, r)| (r.clone(), i)).collect();
        let col_ix = cols.iter().enumerate().map(|(i, c)| (c.clone(), i)).collect();
        out.push(TabLayout { id, name, rows, cols, row_ix, col_ix });
    }
    Layouts { tabs: out }
}

/// `formats` off: no styles at all (the values as they are, for CSV). `full`: also the formats, sizes, merges and panes (for xlsx export); otherwise only the number formats
/// that IronCalc displays (dates, durations and the like).
fn build_model(doc: &LoroDoc, lay: &Layouts, full: bool, formats: bool, rules: bool) -> Result<(Model<'static>, usize)> {
    let mut dropped = 0;
    let mut model = Model::new_empty("evolve", "en", "UTC", "en").map_err(Error)?;
    if let Some(first) = lay.tabs.first() {
        model.rename_sheet_by_index(0, &first.name).map_err(Error)?;
    }
    for t in lay.tabs.iter().skip(1) {
        model.add_sheet(&t.name).map_err(Error)?;
    }
    for (si, t) in lay.tabs.iter().enumerate() {
        let Ok(h) = tab_handles(doc, &t.id) else { continue };
        let mut items = Vec::new();
        h.cells.for_each(|k, v| {
            if let ValueOrContainer::Value(LoroValue::String(s)) = v {
                items.push((k.to_string(), s.to_string()));
            }
        });
        for (k, text) in items {
            let Some((r, c)) = k.split_once('.') else { continue };
            let (Some(&ri), Some(&ci)) = (t.row_ix.get(r), t.col_ix.get(c)) else { continue };
            let input = if text.starts_with('=') { id_to_a1(&text, &t.id, lay) } else { text };
            let _ = model.set_user_input(si as u32, ri as i32 + 1, ci as i32 + 1, input);
        }
        let f = read_fmt(&h);
        // IronCalc looks a style up by scanning its whole table, so the cost of a cell grows with the number of distinct
        // styles. The display model only needs number formats (one style per format code). The export dedupes: a style
        // seen before is copied by index from its first cell, and at most MAX_EXPORT_STYLES distinct ones are written.
        let mut entries: Vec<(&String, &CellP)> = f.cells.iter().collect();
        if full {
            entries.sort_by(|a, b| a.0.cmp(b.0));
        }
        let mut seen: HashMap<String, (i32, i32)> = HashMap::new();
        for (k, p) in entries {
            let Some((r, c)) = k.split_once('.') else { continue };
            let (Some(&ri), Some(&ci)) = (t.row_ix.get(r), t.col_ix.get(c)) else { continue };
            let (row, col) = (ri as i32 + 1, ci as i32 + 1);
            if !full {
                if formats && p.nf.as_deref().is_some_and(|n| !n.is_empty() && !fmt::native_code(n) && n != "txt") {
                    let num_only = Style { num_fmt: fmt::to_style(p).num_fmt, ..Style::default() };
                    let _ = model.set_cell_style(si as u32, row, col, &num_only);
                }
                continue;
            }
            let key = format!("{p:?}");
            if let Some(&(r0, c0)) = seen.get(&key) {
                let _ = model.copy_cell_style((si as u32, r0, c0), (si as u32, row, col));
            } else if seen.len() < MAX_EXPORT_STYLES {
                if model.set_cell_style(si as u32, row, col, &fmt::to_style(p)).is_ok() {
                    seen.insert(key, (row, col));
                }
            } else {
                dropped += 1;
            }
        }
        if full {
            let s = si as u32;
            let mut widths = Vec::new();
            h.colw.for_each(|k, v| {
                if let ValueOrContainer::Value(LoroValue::Double(w)) = v {
                    widths.push((k.to_string(), w));
                }
            });
            for (id, w) in widths {
                if let (Some(&ci), true) = (t.col_ix.get(&id), w.is_finite()) {
                    let _ = model.set_column_width(s, ci as i32 + 1, w.clamp(24.0, 800.0));
                }
            }
            for (id, hgt) in &f.row_h {
                if let Some(&ri) = t.row_ix.get(id) {
                    let _ = model.set_row_height(s, ri as i32 + 1, *hgt);
                }
            }
            for id in &f.hide_r {
                if let Some(&ri) = t.row_ix.get(id) {
                    let _ = model.set_row_hidden(s, ri as i32 + 1, true);
                }
            }
            for id in &f.hide_c {
                if let Some(&ci) = t.col_ix.get(id) {
                    let _ = model.set_column_hidden(s, ci as i32 + 1, true);
                }
            }
            for (_, m) in resolve_merges(&f, t) {
                model.workbook.worksheets[si].merged_cells.push(MergedCell { row: m.r0 as i32 + 1, column: m.c0 as i32 + 1, width: (m.c1 - m.c0 + 1) as i32, height: (m.r1 - m.r0 + 1) as i32 });
            }
            let _ = model.set_frozen_rows(s, f.fr as i32);
            let _ = model.set_frozen_columns(s, f.fc as i32);
            let _ = model.set_show_grid_lines(s, f.grid);
        }
        if formats && rules {
            cond::add_to_model(&mut model, si as u32, &f, t, lay);
        }
    }
    if full {
        // the file's default font is the size a cell has when none is set
        if let Some(f) = model.workbook.styles.fonts.first_mut() {
            f.sz = fmt::FS_DEFAULT as i32;
        }
    }
    model.evaluate();
    cond::evaluate(&mut model);
    Ok((model, dropped))
}

fn make_tab(doc: &LoroDoc, name: &str) -> Result<String> {
    let id = new_id();
    let t = doc.get_map("t");
    let m = t.insert_container(&id, LoroMap::new())?;
    m.insert("name", name)?;
    let rows = m.insert_container("rows", LoroMovableList::new())?;
    for _ in 0..DEFAULT_ROWS {
        rows.push(new_id())?;
    }
    let cols = m.insert_container("cols", LoroMovableList::new())?;
    for _ in 0..DEFAULT_COLS {
        cols.push(new_id())?;
    }
    m.insert_container("cells", LoroMap::new())?;
    m.insert_container("fmt", LoroMap::new())?;
    m.insert_container("colw", LoroMap::new())?;
    doc.get_movable_list("tabs").push(id.clone())?;
    Ok(id)
}

// ---------------------------------------------------------------- the document

pub struct SheetDoc {
    doc: LoroDoc,
    undo: UndoManager,
    acked: i32,
    inflight: i32,
    layout: Option<(VersionVector, Layouts)>,
    calc: Option<(VersionVector, Model<'static>)>,
    changed: bool,
    /// formats and layout read from the document, per tab, valid while `gen` is the generation they were read at
    fmts: HashMap<String, (u64, TabFmt)>,
    gen: u64,
    /// notes about what the last import left out
    warnings: Vec<String>,
    /// conditional formatting left out of the evaluation (`set_rules_off`)
    rules_off: bool,
}

impl SheetDoc {
    fn new_inner(doc: LoroDoc) -> SheetDoc {
        let mut undo = UndoManager::new(&doc);
        undo.set_merge_interval(0);
        undo.set_max_undo_steps(200);
        undo.add_exclude_origin_prefix("script:");
        SheetDoc { doc, undo, acked: 0, inflight: 0, layout: None, calc: None, changed: false, fmts: HashMap::new(), gen: 1, warnings: Vec::new(), rules_off: false }
    }

    /// A document that has not received its contents yet (an update from another device will fill it).
    pub fn empty() -> SheetDoc {
        SheetDoc::new_inner(LoroDoc::new())
    }

    /// Everything needed to rebuild this document later: the Loro peer id, the count of operations of this
    /// peer already uploaded, and a full snapshot. See `Drive::export_cache`.
    pub(crate) fn export_cache(&self) -> Result<(u64, i32, Vec<u8>)> {
        self.doc.commit();
        let snap = self.doc.export(ExportMode::Snapshot).map_err(|e| Error(format!("export: {e}")))?;
        Ok((self.doc.peer_id(), self.acked, snap))
    }

    /// The inverse of `export_cache`. The document keeps its old peer id so that its not yet uploaded operations
    /// are still this peer's next ones and are sent by the next `prepare_update`.
    pub(crate) fn from_cache(peer: u64, acked: i32, snapshot: &[u8]) -> Result<SheetDoc> {
        let doc = LoroDoc::new();
        doc.import(snapshot)?;
        doc.set_peer_id(peer)?;
        let mut s = SheetDoc::new_inner(doc);
        s.acked = acked;
        s.inflight = acked;
        Ok(s)
    }

    /// A new sheet with one tab.
    pub fn create(first_tab: &str) -> Result<SheetDoc> {
        let doc = LoroDoc::new();
        make_tab(&doc, first_tab)?;
        doc.commit();
        Ok(SheetDoc::new_inner(doc))
    }

    fn vv(&self) -> VersionVector {
        self.doc.oplog_vv()
    }

    fn ensure_layout(&mut self) {
        let vv = self.vv();
        if !matches!(&self.layout, Some((v, _)) if *v == vv) {
            self.layout = Some((vv, build_layouts(&self.doc)));
        }
    }
    fn lay(&mut self) -> &Layouts {
        self.ensure_layout();
        &self.layout.as_ref().unwrap().1
    }
    fn ensure_model(&mut self) -> Result<()> {
        let vv = self.vv();
        if !matches!(&self.calc, Some((v, _)) if *v == vv) {
            self.ensure_layout();
            let (m, _) = build_model(&self.doc, &self.layout.as_ref().unwrap().1, false, true, !self.rules_off)?;
            self.calc = Some((vv, m));
        }
        Ok(())
    }
    fn model_is_fresh(&self) -> bool {
        matches!(&self.calc, Some((v, _)) if *v == self.vv())
    }

    // ---- sync ----

    /// Loro bytes of the operations made here since the last `ack`, at most `MAX_OPS_PER_UPDATE`.
    pub fn prepare_update(&mut self) -> Result<Option<Vec<u8>>> {
        self.doc.commit();
        let peer = self.doc.peer_id();
        let end = self.doc.oplog_vv().get(&peer).copied().unwrap_or(0);
        if end <= self.acked {
            return Ok(None);
        }
        let stop = end.min(self.acked + MAX_OPS_PER_UPDATE);
        let span = IdSpan { peer, counter: CounterSpan { start: self.acked, end: stop } };
        let bytes = self.doc.export(ExportMode::updates_in_range(vec![span])).map_err(|e| Error(format!("export: {e}")))?;
        self.inflight = stop;
        Ok(Some(bytes))
    }
    pub fn ack(&mut self) {
        self.acked = self.inflight;
    }
    /// What the last import left out (taken: a second call returns nothing).
    pub fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    pub fn has_unsent(&self) -> bool {
        let peer = self.doc.peer_id();
        self.doc.oplog_vv().get(&peer).copied().unwrap_or(0) > self.acked
    }
    pub fn import(&mut self, bytes: &[u8]) -> Result<()> {
        let before = self.vv();
        self.doc.import(bytes)?;
        if self.vv() != before {
            self.changed = true;
            self.gen += 1;
        }
        Ok(())
    }
    /// True once if the document changed through an import since the last call.
    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    // ---- undo ----

    pub fn undo(&mut self) -> Result<bool> {
        self.doc.commit();
        self.gen += 1;
        Ok(self.undo.undo()?)
    }
    pub fn redo(&mut self) -> Result<bool> {
        self.doc.commit();
        self.gen += 1;
        Ok(self.undo.redo()?)
    }
    pub fn can_undo(&self) -> bool {
        self.undo.can_undo()
    }
    pub fn can_redo(&self) -> bool {
        self.undo.can_redo()
    }

    // ---- tabs ----

    pub fn tabs(&mut self) -> Vec<TabInfo> {
        self.lay().tabs.iter().map(|t| TabInfo { id: t.id.clone(), name: t.name.clone() }).collect()
    }

    fn tab_ix(&mut self, tab: &str) -> Result<usize> {
        self.lay().index_of(tab).ok_or_else(|| Error("tab not found".into()))
    }

    fn unique_tab_name(&mut self, wanted: &str) -> String {
        let base: String = wanted.trim().chars().filter(|c| !"[]:*?/\\".contains(*c) && !c.is_control()).take(31).collect();
        let base = if base.is_empty() { "Sheet".to_string() } else { base };
        let names: HashSet<String> = self.lay().tabs.iter().map(|t| t.name.to_lowercase()).collect();
        let mut name = base.clone();
        let mut n = 2;
        while names.contains(&name.to_lowercase()) {
            let suffix = format!(" ({n})");
            name = format!("{}{suffix}", base.chars().take(31 - suffix.len()).collect::<String>());
            n += 1;
        }
        name
    }

    pub fn add_tab(&mut self, name: &str) -> Result<String> {
        let name = self.unique_tab_name(name);
        let id = make_tab(&self.doc, &name)?;
        self.doc.commit();
        Ok(id)
    }

    pub fn rename_tab(&mut self, tab: &str, name: &str) -> Result<()> {
        valid_tab_name(name)?;
        let name = name.trim();
        let ix = self.tab_ix(tab)?;
        if self.lay().tabs.iter().enumerate().any(|(i, t)| i != ix && t.name.to_lowercase() == name.to_lowercase()) {
            return err("a tab with that name exists");
        }
        tab_handles(&self.doc, tab)?.name.insert("name", name)?;
        self.doc.commit();
        Ok(())
    }

    pub fn delete_tab(&mut self, tab: &str) -> Result<()> {
        let ix = self.tab_ix(tab)?;
        if self.lay().tabs.len() < 2 {
            return err("a spreadsheet needs at least one tab");
        }
        let list = self.doc.get_movable_list("tabs");
        let pos = list.to_vec().iter().position(|v| matches!(v, LoroValue::String(s) if s.to_string() == tab));
        if let Some(p) = pos {
            list.delete(p, 1)?;
        }
        let _ = ix;
        self.doc.commit();
        Ok(())
    }

    // ---- sizes ----

    pub fn tab_size(&mut self, tab: &str) -> Result<TabSize> {
        let ix = self.tab_ix(tab)?;
        self.ensure_fmt(tab)?;
        let (flt, fcols, fh, fover) = self.filter_state(tab)?;
        let h = tab_handles(&self.doc, tab)?;
        let t = &self.layout.as_ref().unwrap().1.tabs[ix];
        let f = &self.fmts[tab].1;
        let widths = t
            .cols
            .iter()
            .map(|c| match h.colw.get(c) {
                Some(ValueOrContainer::Value(LoroValue::Double(w))) if w.is_finite() => w.clamp(24.0, 800.0),
                _ => 100.0,
            })
            .collect();
        let mut rh: Vec<(usize, f64)> = f.row_h.iter().filter_map(|(id, x)| Some((*t.row_ix.get(id)?, *x))).collect();
        rh.sort_by_key(|x| x.0);
        let mut hr: Vec<usize> = f.hide_r.iter().filter_map(|id| t.row_ix.get(id).copied()).collect();
        hr.sort_unstable();
        let mut hc: Vec<usize> = f.hide_c.iter().filter_map(|id| t.col_ix.get(id).copied()).collect();
        hc.sort_unstable();
        // another device can hide everything (or concurrent hides add up to it): show the tab, the hiding stays stored
        if hr.len() >= t.rows.len() {
            hr.clear();
        }
        if hc.len() >= t.cols.len() {
            hc.clear();
        }
        let mut mg: Vec<[usize; 4]> = resolve_merges(f, t).into_iter().map(|(_, m)| [m.r0, m.c0, m.r1, m.c1]).collect();
        mg.sort_unstable();
        Ok(TabSize { rows: t.rows.len(), cols: t.cols.len(), widths, rh, hr, hc, mg, fr: f.fr.min(t.rows.len().saturating_sub(1)), fc: f.fc.min(t.cols.len().saturating_sub(1)), gl: f.grid, flt, fcols, fh, fover })
    }

    /// Reads the formats and layout of a tab again if the document changed since they were last read.
    fn ensure_fmt(&mut self, tab: &str) -> Result<()> {
        self.ensure_layout();
        if !matches!(self.fmts.get(tab), Some((g, _)) if *g == self.gen) {
            let h = tab_handles(&self.doc, tab)?;
            self.fmts.insert(tab.to_string(), (self.gen, read_fmt(&h)));
        }
        Ok(())
    }

    /// Grows the tab (no commit). Returns an error beyond the limits.
    fn grow(&mut self, tab: &str, rows: usize, cols: usize) -> Result<()> {
        if rows > MAX_ROWS || cols > MAX_COLS {
            return err("the sheet would be too large (100,000 rows, 702 columns)");
        }
        let ix = self.tab_ix(tab)?;
        let (nr, nc) = {
            let t = &self.lay().tabs[ix];
            (t.rows.len(), t.cols.len())
        };
        let h = tab_handles(&self.doc, tab)?;
        for _ in nr..rows {
            h.rows.push(new_id())?;
        }
        for _ in nc..cols {
            h.cols.push(new_id())?;
        }
        Ok(())
    }

    pub fn ensure_size(&mut self, tab: &str, rows: usize, cols: usize) -> Result<()> {
        self.grow(tab, rows, cols)?;
        self.doc.commit();
        Ok(())
    }

    /// Commits edits that did not change the order of rows, columns or tabs: the layout stays valid.
    fn commit_same_layout(&mut self) {
        self.doc.commit();
        let vv = self.vv();
        if let Some(l) = self.layout.as_mut() {
            l.0 = vv;
        }
    }

    pub fn set_col_width(&mut self, tab: &str, col: usize, width: f64) -> Result<()> {
        let ix = self.tab_ix(tab)?;
        let id = self.lay().tabs[ix].cols.get(col).cloned().ok_or_else(|| Error("no such column".into()))?;
        tab_handles(&self.doc, tab)?.colw.insert(&id, width.clamp(24.0, 800.0))?;
        self.commit_same_layout();
        Ok(())
    }

    // ---- reading ----

    /// The user's input of one cell, as A1 text.
    pub fn input(&mut self, tab: &str, row: usize, col: usize) -> Result<String> {
        let ix = self.tab_ix(tab)?;
        let h = tab_handles(&self.doc, tab)?;
        let lay = self.lay();
        let t = &lay.tabs[ix];
        let (Some(r), Some(c)) = (t.rows.get(row), t.cols.get(col)) else { return Ok(String::new()) };
        let raw = vstr(h.cells.get(&format!("{r}.{c}"))).unwrap_or_default();
        Ok(if raw.starts_with('=') { id_to_a1(&raw, tab, lay) } else { raw })
    }

    pub fn view(&mut self, tab: &str, r0: usize, r1: usize, c0: usize, c1: usize) -> Result<Vec<Vec<CellView>>> {
        self.ensure_model()?;
        let ix = self.tab_ix(tab)?;
        self.ensure_fmt(tab)?;
        let h = tab_handles(&self.doc, tab)?;
        let lay = &self.layout.as_ref().unwrap().1;
        let model = &self.calc.as_ref().unwrap().1;
        let fm = &self.fmts[tab].1;
        let t = &lay.tabs[ix];
        let areas: Vec<_> = if self.rules_off { Vec::new() } else { cond::active(fm, t, lay).into_iter().map(|x| x.2).collect() };
        let mut out = Vec::new();
        for r in r0..r1.min(t.rows.len()) {
            let mut line = Vec::new();
            for c in c0..c1.min(t.cols.len()) {
                let key = format!("{}.{}", t.rows[r], t.cols[c]);
                let raw = vstr(h.cells.get(&key)).unwrap_or_default();
                let p = fm.cells.get(&key);
                let i = if raw.starts_with('=') { id_to_a1(&raw, tab, lay) } else { raw.clone() };
                let nf = p.and_then(|p| p.nf.as_deref()).unwrap_or("");
                let dp = p.and_then(|p| p.dp);
                let (d, k) = if raw.is_empty() {
                    (String::new(), ' ')
                } else if nf == "txt" {
                    (i.clone(), 's')
                } else {
                    display(model, ix as u32, r as i32 + 1, c as i32 + 1, nf, dp)
                };
                let cf = if areas.iter().any(|a| r >= a.0 && r <= a.2 && c >= a.1 && c <= a.3) { cond::overlay(model, ix as u32, r as i32 + 1, c as i32 + 1) } else { None };
                line.push(CellView { d, i, f: p.map(|p| p.tokens()).unwrap_or_default(), k, p: p.and_then(PView::of), cf });
            }
            out.push(line);
        }
        Ok(out)
    }

    /// Used extent (rows, cols) of a tab: one past the last cell with content.
    pub fn used(&mut self, tab: &str) -> Result<(usize, usize)> {
        let ix = self.tab_ix(tab)?;
        let h = tab_handles(&self.doc, tab)?;
        let t = &self.lay().tabs[ix];
        let (mut mr, mut mc) = (0, 0);
        h.cells.for_each(|k, v| {
            if matches!(v, ValueOrContainer::Value(LoroValue::String(s)) if !s.is_empty()) {
                if let Some((r, c)) = k.split_once('.') {
                    if let (Some(r), Some(c)) = (t.row_ix.get(r), t.col_ix.get(c)) {
                        mr = mr.max(r + 1);
                        mc = mc.max(c + 1);
                    }
                }
            }
        });
        Ok((mr, mc))
    }

    /// Tab text in CSV, with computed values (not formulas) as IronCalc shows them without formats.
    /// Text that would run as a formula in another program is prefixed with `'` (the clipboard is not).
    pub fn export_csv(&mut self, tab: &str) -> Result<String> {
        let (nr, nc) = self.used(tab)?;
        let ix = self.tab_ix(tab)?;
        // values without any number format (as before formats existed): a model of its own, not the display one
        let (model, _) = build_model(&self.doc, &self.layout.as_ref().unwrap().1, false, false, false)?;
        let mut rows = Vec::with_capacity(nr);
        for r in 0..nr {
            rows.push((0..nc).map(|c| csv::neutralize(&model.get_formatted_cell_value(ix as u32, r as i32 + 1, c as i32 + 1).unwrap_or_default())).collect());
        }
        Ok(csv::write(&rows, ','))
    }

    /// The inputs (A1 form) of a range as TSV, for the clipboard.
    pub fn copy_text(&mut self, tab: &str, r0: usize, c0: usize, r1: usize, c1: usize) -> Result<String> {
        if r0 > r1 || c0 > c1 {
            return Ok(String::new());
        }
        if (r1 - r0 + 1).saturating_mul(c1 - c0 + 1) > MAX_FORMAT_CELLS {
            return err("that selection is too large to copy at once (300,000 cells)");
        }
        let mut rows = Vec::new();
        for r in r0..=r1 {
            let mut line = Vec::new();
            for c in c0..=c1 {
                line.push(self.input(tab, r, c)?);
            }
            rows.push(line);
        }
        Ok(csv::write(&rows, '\t'))
    }

    // ---- editing ----

    /// Writes a block of inputs at (r0, c0). Empty text clears. One undo step.
    pub fn set_cells(&mut self, tab: &str, r0: usize, c0: usize, data: &[Vec<String>]) -> Result<()> {
        let fresh = self.model_is_fresh();
        let Some((ix, model_edits)) = self.write_cells(tab, r0, c0, data)? else { return Ok(()) };
        self.commit_same_layout();
        if let (true, Some(model_edits)) = (fresh, model_edits) {
            let vv = self.vv();
            if let Some((cv, model)) = self.calc.as_mut() {
                for (r, c, input) in model_edits {
                    let _ = model.set_user_input(ix as u32, r as i32 + 1, c as i32 + 1, input);
                }
                model.evaluate();
                cond::evaluate(model);
                *cv = vv;
            }
        }
        Ok(())
    }

    /// The writes of `set_cells`, not committed. Returns the tab's index and, for a small block, the inputs to give the
    /// model in place (`None`: it is rebuilt), or nothing if the block is empty.
    #[allow(clippy::type_complexity)]
    fn write_cells(&mut self, tab: &str, r0: usize, c0: usize, data: &[Vec<String>]) -> Result<Option<(usize, Option<Vec<(usize, usize, String)>>)>> {
        let width = data.iter().map(|r| r.len()).max().unwrap_or(0);
        if data.is_empty() || width == 0 {
            return Ok(None);
        }
        self.tab_ix(tab)?;
        // Grow to hold the block and every reference the formulas make.
        let mut need: HashMap<String, (usize, usize)> = HashMap::new();
        need.insert(tab.to_string(), (r0 + data.len(), c0 + width));
        self.ensure_layout();
        {
            let lay = &self.layout.as_ref().unwrap().1;
            for text in data.iter().flatten().filter(|t| t.starts_with('=')) {
                for (t, (r, c)) in needed_sizes(text, tab, lay) {
                    let e = need.entry(t).or_insert((0, 0));
                    e.0 = e.0.max(r);
                    e.1 = e.1.max(c);
                }
            }
        }
        for (t, (r, c)) in &need {
            self.grow(t, *r, *c)?;
        }
        self.ensure_layout();
        let ix = self.tab_ix(tab)?;
        let h = tab_handles(&self.doc, tab)?;
        let small = data.len() * width <= 200;
        let mut model_edits = Vec::new();
        {
            let lay = &self.layout.as_ref().unwrap().1;
            let t = &lay.tabs[ix];
            for (i, row) in data.iter().enumerate() {
                for (j, text) in row.iter().enumerate() {
                    let key = format!("{}.{}", t.rows[r0 + i], t.cols[c0 + j]);
                    if text.is_empty() {
                        if h.cells.get(&key).is_some() {
                            h.cells.delete(&key)?;
                        }
                    } else {
                        let stored = if text.starts_with('=') { a1_to_stored(text, tab, lay) } else { text.clone() };
                        h.cells.insert(&key, stored.as_str())?;
                        if small {
                            model_edits.push((r0 + i, c0 + j, if text.starts_with('=') { id_to_a1(&stored, tab, lay) } else { text.clone() }));
                            continue;
                        }
                    }
                    if small {
                        model_edits.push((r0 + i, c0 + j, String::new()));
                    }
                }
            }
        }
        Ok(Some((ix, small.then_some(model_edits))))
    }

    pub fn set_cell(&mut self, tab: &str, row: usize, col: usize, text: &str) -> Result<()> {
        self.set_cells(tab, row, col, &[vec![text.to_string()]])
    }

    /// Keys (`row.col`) of the cells in a range that exist in the given maps; every position for small ranges.
    fn keys_in(&mut self, tab: &str, r0: usize, c0: usize, r1: usize, c1: usize, maps: &[&str]) -> Result<(TabH, Vec<String>)> {
        let ix = self.tab_ix(tab)?;
        let h = tab_handles(&self.doc, tab)?;
        let t = &self.lay().tabs[ix];
        let mut keys = Vec::new();
        if t.rows.is_empty() || t.cols.is_empty() || r0 > r1 || c0 > c1 {
            // a tab can lose all its rows or columns when two devices delete different halves at once
        } else if (r1 + 1 - r0) * (c1 + 1 - c0) <= 20_000 {
            for r in r0..=r1.min(t.rows.len().saturating_sub(1)) {
                for c in c0..=c1.min(t.cols.len().saturating_sub(1)) {
                    keys.push(format!("{}.{}", t.rows[r], t.cols[c]));
                }
            }
        } else {
            let mut seen = HashSet::new();
            for m in maps {
                let map = if *m == "cells" { &h.cells } else { &h.fmt };
                map.for_each(|k, _| {
                    if let Some((r, c)) = k.split_once('.') {
                        if let (Some(&r), Some(&c)) = (t.row_ix.get(r), t.col_ix.get(c)) {
                            if (r0..=r1).contains(&r) && (c0..=c1).contains(&c) && seen.insert(k.to_string()) {
                                keys.push(k.to_string());
                            }
                        }
                    }
                });
            }
        }
        Ok((h, keys))
    }

    pub fn clear_range(&mut self, tab: &str, r0: usize, c0: usize, r1: usize, c1: usize) -> Result<()> {
        let (h, keys) = self.keys_in(tab, r0, c0, r1, c1, &["cells"])?;
        for k in keys {
            if h.cells.get(&k).is_some() {
                h.cells.delete(&k)?;
            }
        }
        self.commit_same_layout();
        Ok(())
    }

    // ---- formats and layout ----

    /// Cell keys (`row.col`) of a range: every position (up to `MAX_FORMAT_CELLS`), or only the cells that
    /// have formats already (for clearing).
    fn fkeys(&mut self, tab: &str, r0: usize, c0: usize, r1: usize, c1: usize, existing_only: bool) -> Result<(TabH, Vec<String>)> {
        let ix = self.tab_ix(tab)?;
        self.ensure_fmt(tab)?;
        let h = tab_handles(&self.doc, tab)?;
        let t = &self.layout.as_ref().unwrap().1.tabs[ix];
        let (r1, c1) = (r1.min(t.rows.len().saturating_sub(1)), c1.min(t.cols.len().saturating_sub(1)));
        if t.rows.is_empty() || t.cols.is_empty() || r0 > r1 || c0 > c1 {
            return Ok((h, Vec::new()));
        }
        let mut keys = Vec::new();
        if existing_only {
            for k in self.fmts[tab].1.cells.keys() {
                if let Some((r, c)) = k.split_once('.') {
                    if let (Some(&r), Some(&c)) = (t.row_ix.get(r), t.col_ix.get(c)) {
                        if (r0..=r1).contains(&r) && (c0..=c1).contains(&c) {
                            keys.push(k.clone());
                        }
                    }
                }
            }
        } else {
            if (r1 - r0 + 1) * (c1 - c0 + 1) > MAX_FORMAT_CELLS {
                return err("that selection is too large to format at once (300,000 cells)");
            }
            for r in r0..=r1 {
                for c in c0..=c1 {
                    keys.push(format!("{}.{}", t.rows[r], t.cols[c]));
                }
            }
        }
        Ok((h, keys))
    }

    /// The properties a cell has now (the first versions' tokens included).
    fn props_of(&self, tab: &str, key: &str) -> CellP {
        self.fmts.get(tab).and_then(|f| f.1.cells.get(key)).cloned().unwrap_or_default()
    }

    /// Commits a format or layout edit. The model (values and number formats) is only rebuilt if `model_affected`.
    fn finish_edit(&mut self, was_fresh: bool, model_affected: bool) {
        self.commit_same_layout();
        self.gen += 1;
        if was_fresh && !model_affected {
            let vv = self.vv();
            if let Some((cv, _)) = self.calc.as_mut() {
                *cv = vv;
            }
        }
    }

    /// Writes the differences between a cell's stored properties and `new` (and drops the first versions' tokens).
    fn write_cell(h: &TabH, key: &str, new: &CellP) -> Result<()> {
        for p in fmt::PROPS {
            let (want, k) = (new.get(p), format!("{key}.{p}"));
            let have = vstr(h.fp.get(&k));
            if want != have {
                match want {
                    Some(v) => h.fp.insert(&k, v.as_str())?,
                    None if have.is_some() => h.fp.delete(&k)?,
                    None => {}
                }
            }
        }
        if h.fmt.get(key).is_some() {
            h.fmt.delete(key)?;
        }
        Ok(())
    }

    /// Changes formats in a range. `op`:
    /// `toggle:b|i|u|s` (on unless the first cell has it), `set:<prop>:<value>` (empty value: unset; props `fc`, `bg`,
    /// `fs`, `ha`, `va`, `wr`), `num:<code>` (empty: automatic), `dp:<n>` (decimal places), `bd:<where>:<style>:<#rrggbb>`
    /// (`where`: all, inner, horizontal, vertical, outer, left, top, right, bottom, clear), `clear` (all formats).
    pub fn format_range(&mut self, tab: &str, r0: usize, c0: usize, r1: usize, c1: usize, op: &str) -> Result<()> {
        let fresh = self.model_is_fresh();
        if let Some(rest) = op.strip_prefix("bd:") {
            self.set_borders(tab, r0, c0, r1, c1, rest)?;
            self.finish_edit(fresh, false);
            return Ok(());
        }
        let (h, keys) = self.fkeys(tab, r0, c0, r1, c1, op == "clear")?;
        let first = keys.first().map(|k| self.props_of(tab, k)).unwrap_or_default();
        let bad = |what: &str| Error(format!("unknown {what}"));
        let mut model_affected = false;
        let edit: Box<dyn Fn(&mut CellP)> = if let Some(flag) = op.strip_prefix("toggle:") {
            if !matches!(flag, "b" | "i" | "u" | "s") {
                return Err(bad("format"));
            }
            let on = first.get(flag).as_deref() != Some("1");
            let flag = flag.to_string();
            Box::new(move |p| {
                if on {
                    p.set(&flag, "1");
                } else {
                    p.unset(&flag);
                }
            })
        } else if let Some(rest) = op.strip_prefix("set:") {
            let (prop, v) = rest.split_once(':').ok_or_else(|| bad("format"))?;
            if !matches!(prop, "fc" | "bg" | "fs" | "ha" | "va" | "wr") {
                return Err(bad("format"));
            }
            let mut probe = CellP::default();
            if !v.is_empty() && !probe.set(prop, v) {
                return err("that value is not allowed for this format");
            }
            let (prop, v) = (prop.to_string(), v.to_string());
            Box::new(move |p| {
                if v.is_empty() {
                    p.unset(&prop);
                } else {
                    p.set(&prop, &v);
                }
            })
        } else if let Some(code) = op.strip_prefix("num:") {
            if !fmt::NUMBER_CODES.contains(&code) {
                return Err(bad("number format"));
            }
            model_affected = true;
            let code = code.to_string();
            Box::new(move |p| {
                p.nf = (!code.is_empty()).then(|| code.clone());
                p.dp = None;
            })
        } else if let Some(n) = op.strip_prefix("dp:") {
            let n: u8 = n.parse().ok().filter(|n| *n <= fmt::DP_MAX).ok_or_else(|| bad("number of decimals"))?;
            model_affected = true;
            Box::new(move |p| match p.nf.as_deref() {
                Some("date" | "time" | "dt" | "dur" | "txt") => {}
                Some(x) if x.starts_with("x:") => {}
                nf => {
                    if nf == Some("int") {
                        p.nf = Some("num".into());
                    }
                    p.dp = Some(n);
                }
            })
        } else if op == "clear" {
            model_affected = true;
            Box::new(|p| *p = CellP::default())
        } else {
            return err("unknown format operation");
        };
        for k in &keys {
            let mut p = self.props_of(tab, k);
            edit(&mut p);
            Self::write_cell(&h, k, &p)?;
        }
        self.finish_edit(fresh, model_affected);
        Ok(())
    }

    /// Borders of a range. Each line between two cells is written on both (the cell's own edge), so a cell
    /// keeps its borders when its neighbours move, and the line shows whichever side is read.
    fn set_borders(&mut self, tab: &str, r0: usize, c0: usize, r1: usize, c1: usize, spec: &str) -> Result<()> {
        let mut it = spec.splitn(3, ':');
        let place = it.next().unwrap_or("");
        let style = match (place, it.next(), it.next()) {
            ("clear", _, _) => None,
            (_, Some(st), Some(c)) => Some(fmt::border(&format!("{st}:{c}")).ok_or_else(|| Error("that border style or colour is not allowed".into()))?),
            _ => return err("unknown format operation"),
        };
        let ix = self.tab_ix(tab)?;
        let (nr, nc) = {
            let t = &self.lay().tabs[ix];
            (t.rows.len(), t.cols.len())
        };
        if nr == 0 || nc == 0 {
            return Ok(());
        }
        let (r1, c1) = (r1.min(nr - 1), c1.min(nc - 1));
        if r0 > r1 || c0 > c1 {
            return Ok(());
        }
        // horizontal lines at boundaries b (between rows b-1 and b) and vertical ones, as ranges of boundaries
        let (h_b, v_b): (Vec<usize>, Vec<usize>) = match place {
            "all" | "clear" => ((r0..=r1 + 1).collect(), (c0..=c1 + 1).collect()),
            "inner" => ((r0 + 1..=r1).collect(), (c0 + 1..=c1).collect()),
            "horizontal" => ((r0 + 1..=r1).collect(), vec![]),
            "vertical" => (vec![], (c0 + 1..=c1).collect()),
            "outer" => (vec![r0, r1 + 1], vec![c0, c1 + 1]),
            "top" => (vec![r0], vec![]),
            "bottom" => (vec![r1 + 1], vec![]),
            "left" => (vec![], vec![c0]),
            "right" => (vec![], vec![c1 + 1]),
            _ => return err("unknown format operation"),
        };
        if (h_b.len() + 1) * (c1 - c0 + 1) + (v_b.len() + 1) * (r1 - r0 + 1) > MAX_FORMAT_CELLS {
            return err("that selection is too large to format at once (300,000 cells)");
        }
        let h = tab_handles(&self.doc, tab)?;
        let t = &self.layout.as_ref().unwrap().1.tabs[ix];
        let put = |r: usize, c: usize, prop: &str, v: &Option<String>| -> Result<()> {
            let k = format!("{}.{}.{prop}", t.rows[r], t.cols[c]);
            match v {
                Some(v) => {
                    if vstr(h.fp.get(&k)).as_deref() != Some(v.as_str()) {
                        h.fp.insert(&k, v.as_str())?;
                    }
                }
                None => {
                    if h.fp.get(&k).is_some() {
                        h.fp.delete(&k)?;
                    }
                }
            }
            Ok(())
        };
        for &b in &h_b {
            for c in c0..=c1 {
                if b >= 1 && b - 1 < nr {
                    put(b - 1, c, "bb", &style)?;
                }
                if b < nr {
                    put(b, c, "bt", &style)?;
                }
            }
        }
        for &b in &v_b {
            for r in r0..=r1 {
                if b >= 1 && b - 1 < nc {
                    put(r, b - 1, "br", &style)?;
                }
                if b < nc {
                    put(r, b, "bl", &style)?;
                }
            }
        }
        Ok(())
    }

    /// The formats of a range as JSON, for the paint format brush: `{"rows":n,"cols":n,"cells":[[{prop:value}]]}`.
    pub fn copy_format(&mut self, tab: &str, r0: usize, c0: usize, r1: usize, c1: usize) -> Result<String> {
        self.ensure_fmt(tab)?;
        let ix = self.tab_ix(tab)?;
        let t = &self.layout.as_ref().unwrap().1.tabs[ix];
        if t.rows.is_empty() || t.cols.is_empty() {
            return Ok(serde_json::json!({ "rows": 0, "cols": 0, "cells": [] }).to_string());
        }
        let (r1, c1) = (r1.min(t.rows.len() - 1).min(r0 + 999), c1.min(t.cols.len() - 1).min(c0 + 99));
        let mut cells = Vec::new();
        for r in r0..=r1 {
            let mut line = Vec::new();
            for c in c0..=c1 {
                let p = self.props_of(tab, &format!("{}.{}", t.rows[r], t.cols[c]));
                line.push(serde_json::Map::from_iter(p.pairs().into_iter().map(|(k, v)| (k.to_string(), serde_json::Value::String(v)))));
            }
            cells.push(line);
        }
        Ok(serde_json::json!({ "rows": r1 + 1 - r0, "cols": c1 + 1 - c0, "cells": cells }).to_string())
    }

    /// Paints formats from `copy_format` onto a range, repeating them to fill it (a single cell gets the whole block).
    pub fn paste_format(&mut self, tab: &str, r0: usize, c0: usize, r1: usize, c1: usize, json: &str) -> Result<()> {
        let v: serde_json::Value = serde_json::from_str(json).map_err(|_| Error("nothing to paint".into()))?;
        let src: Vec<Vec<CellP>> = v["cells"]
            .as_array()
            .ok_or_else(|| Error("nothing to paint".into()))?
            .iter()
            .take(1000)
            .map(|row| {
                row.as_array().map(|r| r.iter().take(100).map(|o| {
                    let mut p = CellP::default();
                    if let Some(m) = o.as_object() {
                        for (k, x) in m {
                            if let Some(x) = x.as_str() {
                                p.set(k, x);
                            }
                        }
                    }
                    p
                }).collect()).unwrap_or_default()
            })
            .collect();
        let (sr, sc) = (src.len(), src.iter().map(|r| r.len()).min().unwrap_or(0));
        if sr == 0 || sc == 0 {
            return err("nothing to paint");
        }
        let (r1, c1) = if r0 == r1 && c0 == c1 { (r0 + sr - 1, c0 + sc - 1) } else { (r1, c1) };
        let fresh = self.model_is_fresh();
        let ix = self.tab_ix(tab)?;
        let (nr, nc) = {
            let t = &self.lay().tabs[ix];
            (t.rows.len(), t.cols.len())
        };
        if nr == 0 || nc == 0 {
            return Ok(());
        }
        let (r1, c1) = (r1.min(nr - 1), c1.min(nc - 1));
        if r0 > r1 || c0 > c1 {
            return Ok(());
        }
        let (h, keys) = self.fkeys(tab, r0, c0, r1, c1, false)?;
        let width = c1 - c0 + 1;
        for (n, k) in keys.iter().enumerate() {
            let (dr, dc) = (n / width, n % width);
            Self::write_cell(&h, k, &src[dr % sr][dc % sc])?;
        }
        self.finish_edit(fresh, true);
        Ok(())
    }

    /// Merges cells: `mode` is `all` (one area), `h` (each row of the range), `v` (each column) or `unmerge`.
    /// Only the top left value of a merged area is kept. Areas are stored by the ids of their corner rows and
    /// columns, so they follow inserted and deleted lines.
    pub fn merge(&mut self, tab: &str, r0: usize, c0: usize, r1: usize, c1: usize, mode: &str) -> Result<()> {
        let fresh = self.model_is_fresh();
        self.ensure_fmt(tab)?;
        let ix = self.tab_ix(tab)?;
        let h = tab_handles(&self.doc, tab)?;
        let t = self.layout.as_ref().unwrap().1.tabs[ix].clone();
        if t.rows.is_empty() || t.cols.is_empty() {
            return Ok(());
        }
        let (r1, c1) = (r1.min(t.rows.len() - 1), c1.min(t.cols.len() - 1));
        if r0 > r1 || c0 > c1 {
            return Ok(());
        }
        if mode != "unmerge" && (r1 - r0 + 1) * (c1 - c0 + 1) > MAX_FORMAT_CELLS {
            return err("that selection is too large to merge at once (300,000 cells)");
        }
        let areas: Vec<Merge> = match mode {
            "all" => vec![Merge { r0, c0, r1, c1 }],
            "h" => (r0..=r1).map(|r| Merge { r0: r, c0, r1: r, c1 }).collect(),
            "v" => (c0..=c1).map(|c| Merge { r0, c0: c, r1, c1: c }).collect(),
            "unmerge" => vec![],
            _ => return err("unknown merge mode"),
        };
        let areas: Vec<Merge> = areas.into_iter().filter(|m| (m.r0, m.c0) != (m.r1, m.c1)).collect();
        let hits = |m: &Merge, a: &Merge| m.r0 <= a.r1 && a.r0 <= m.r1 && m.c0 <= a.c1 && a.c0 <= m.c1;
        let whole = Merge { r0, c0, r1, c1 };
        let current = resolve_merges(&self.fmts[tab].1, &t);
        let ids_of: HashSet<&String> = current.iter().filter(|(_, m)| if mode == "unmerge" { hits(m, &whole) } else { areas.iter().any(|a| hits(m, a)) }).map(|(i, _)| i).collect();
        // unresolvable or hidden-by-overlap entries of the same area are dropped too, so an unmerge always sticks
        let mut doomed: Vec<String> = ids_of.into_iter().cloned().collect();
        if mode == "unmerge" {
            for (id, c) in &self.fmts[tab].1.merges {
                if !current.iter().any(|(i, _)| i == id) {
                    let pos = (t.row_ix.get(&c[0]), t.col_ix.get(&c[1]), t.row_ix.get(&c[2]), t.col_ix.get(&c[3]));
                    if let (Some(&a), Some(&b), Some(&x), Some(&y)) = pos {
                        if hits(&Merge { r0: a.min(x), c0: b.min(y), r1: a.max(x), c1: b.max(y) }, &whole) {
                            doomed.push(id.clone());
                        }
                    }
                }
            }
        }
        if current.len() + areas.len() > MAX_MERGES + doomed.len() {
            return err(&format!("a tab can hold at most {MAX_MERGES} merged areas"));
        }
        for id in doomed {
            h.lp.delete(&format!("mg.{id}"))?;
        }
        let mut cleared = false;
        for m in &areas {
            let v = format!("{}.{}.{}.{}", t.rows[m.r0], t.cols[m.c0], t.rows[m.r1], t.cols[m.c1]);
            h.lp.insert(&format!("mg.{}", new_id()), v.as_str())?;
            for r in m.r0..=m.r1 {
                for c in m.c0..=m.c1 {
                    if (r, c) != (m.r0, m.c0) {
                        let k = format!("{}.{}", t.rows[r], t.cols[c]);
                        if h.cells.get(&k).is_some() {
                            h.cells.delete(&k)?;
                            cleared = true;
                        }
                    }
                }
            }
        }
        self.finish_edit(fresh, cleared);
        Ok(())
    }

    /// Hides or shows `n` rows or columns from `at`. A tab keeps at least one visible row and column.
    pub fn set_hidden(&mut self, tab: &str, axis: Axis, at: usize, n: usize, hidden: bool) -> Result<()> {
        let fresh = self.model_is_fresh();
        self.ensure_fmt(tab)?;
        let ix = self.tab_ix(tab)?;
        let h = tab_handles(&self.doc, tab)?;
        let t = &self.layout.as_ref().unwrap().1.tabs[ix];
        let (order, set, prefix) = if axis == Axis::Row { (&t.rows, &self.fmts[tab].1.hide_r, "hr") } else { (&t.cols, &self.fmts[tab].1.hide_c, "hc") };
        let end = (at + n).min(order.len());
        if at >= end {
            return Ok(());
        }
        let mut now: HashSet<&String> = order.iter().filter(|id| set.contains(*id)).collect();
        for id in &order[at..end] {
            if hidden {
                now.insert(id);
            } else {
                now.remove(id);
            }
        }
        if now.len() >= order.len() {
            return err("a tab keeps at least one visible row and one visible column");
        }
        for id in &order[at..end] {
            let k = format!("{prefix}.{id}");
            if hidden {
                if !set.contains(id) {
                    h.lp.insert(&k, true)?;
                }
            } else if h.lp.get(&k).is_some() {
                h.lp.delete(&k)?;
            }
        }
        self.finish_edit(fresh, false);
        Ok(())
    }

    /// A row's height in pixels; zero or less goes back to the standard height.
    pub fn set_row_height(&mut self, tab: &str, row: usize, height: f64) -> Result<()> {
        let fresh = self.model_is_fresh();
        let ix = self.tab_ix(tab)?;
        let id = self.lay().tabs[ix].rows.get(row).cloned().ok_or_else(|| Error("no such row".into()))?;
        let h = tab_handles(&self.doc, tab)?;
        let k = format!("rh.{id}");
        if height > 0.0 && height.is_finite() {
            h.lp.insert(&k, height.clamp(MIN_ROW_H, MAX_ROW_H))?;
        } else if h.lp.get(&k).is_some() {
            h.lp.delete(&k)?;
        }
        self.finish_edit(fresh, false);
        Ok(())
    }

    /// Frozen rows and columns of a tab (counts from the top and the left).
    pub fn set_freeze(&mut self, tab: &str, rows: usize, cols: usize) -> Result<()> {
        let fresh = self.model_is_fresh();
        let ix = self.tab_ix(tab)?;
        let (nr, nc) = {
            let t = &self.lay().tabs[ix];
            (t.rows.len(), t.cols.len())
        };
        let h = tab_handles(&self.doc, tab)?;
        h.lp.insert("fr", rows.min(nr.saturating_sub(1)).min(MAX_FREEZE_ROWS) as i64)?;
        h.lp.insert("fc", cols.min(nc.saturating_sub(1)).min(MAX_FREEZE_COLS) as i64)?;
        self.finish_edit(fresh, false);
        Ok(())
    }

    pub fn set_gridlines(&mut self, tab: &str, show: bool) -> Result<()> {
        let fresh = self.model_is_fresh();
        self.tab_ix(tab)?;
        tab_handles(&self.doc, tab)?.lp.insert("gl", show)?;
        self.finish_edit(fresh, false);
        Ok(())
    }

    pub fn insert_lines(&mut self, tab: &str, axis: Axis, at: usize, n: usize) -> Result<()> {
        let ix = self.tab_ix(tab)?;
        let h = tab_handles(&self.doc, tab)?;
        let (list, len, max) = {
            let t = &self.lay().tabs[ix];
            if axis == Axis::Row { (h.rows, t.rows.len(), MAX_ROWS) } else { (h.cols, t.cols.len(), MAX_COLS) }
        };
        if n == 0 || len + n > max {
            return err("cannot insert that many");
        }
        let at = at.min(len);
        for _ in 0..n {
            // positions in the raw list may include duplicates dropped from the view; the view order is
            // what matters, so map the view position to the raw position of the same id.
            list.insert(raw_pos(&list, &self.lay().tabs[ix], axis, at), new_id())?;
        }
        self.doc.commit();
        Ok(())
    }

    pub fn delete_lines(&mut self, tab: &str, axis: Axis, at: usize, n: usize) -> Result<()> {
        let ix = self.tab_ix(tab)?;
        let lay = self.lay().clone();
        let t = &lay.tabs[ix];
        let (order, index) = if axis == Axis::Row { (&t.rows, &t.row_ix) } else { (&t.cols, &t.col_ix) };
        if n == 0 || at + n > order.len() {
            return err("nothing to delete there");
        }
        if n >= order.len() {
            return err("a tab keeps at least one row and one column");
        }
        // Formulas in every tab: ranges that end on a deleted line shrink.
        for other in &lay.tabs {
            let Ok(h) = tab_handles(&self.doc, &other.id) else { continue };
            let mut edits = Vec::new();
            h.cells.for_each(|k, v| {
                if let ValueOrContainer::Value(LoroValue::String(s)) = v {
                    if s.starts_with('=') && s.contains(OPEN) {
                        let new = shrink_ranges(&s, &other.id, &t.id, axis, order, index, at, at + n);
                        if new != s.to_string() {
                            edits.push((k.to_string(), new));
                        }
                    }
                }
            });
            for (k, v) in edits {
                h.cells.insert(&k, v.as_str())?;
            }
        }
        // Merged areas: an end inside the deleted block moves to the nearest surviving line; an area with nothing
        // left (or only one cell) goes.
        {
            let h = tab_handles(&self.doc, tab)?;
            let f = read_fmt(&h);
            let (a, b) = (at, at + n);
            let (ia, ib, oa, ob) = if axis == Axis::Row { (0, 2, 1, 3) } else { (1, 3, 0, 2) };
            let other = if axis == Axis::Row { &t.col_ix } else { &t.row_ix };
            for (id, c) in &f.merges {
                let (Some(&p0), Some(&p1), Some(&q0), Some(&q1)) = (index.get(&c[ia]), index.get(&c[ib]), other.get(&c[oa]), other.get(&c[ob])) else { continue };
                let key = format!("mg.{id}");
                match surviving_ends(order, (p0, &c[ia]), (p1, &c[ib]), a, b) {
                    None => {}
                    Some(Some(((pl, il), (ph, ih)))) if !(pl == ph && q0 == q1) => {
                        let (o0, o1) = (&c[oa], &c[ob]);
                        let v = if axis == Axis::Row { format!("{il}.{o0}.{ih}.{o1}") } else { format!("{o0}.{il}.{o1}.{ih}") };
                        h.lp.insert(&key, v.as_str())?;
                    }
                    _ => h.lp.delete(&key)?,
                }
            }
            // conditional formatting ranges shrink the same way
            for (id, rule) in &f.cf {
                let Some(c) = cond::corners(&rule.rg) else { continue };
                let (Some(&p0), Some(&p1)) = (index.get(&c[ia]), index.get(&c[ib])) else { continue };
                let key = format!("cf.{id}");
                match surviving_ends(order, (p0, &c[ia]), (p1, &c[ib]), a, b) {
                    None => {}
                    Some(Some(((_, il), (_, ih)))) => {
                        let (o0, o1) = (&c[oa], &c[ob]);
                        let rg = if axis == Axis::Row { format!("{il}.{o0}.{ih}.{o1}") } else { format!("{o0}.{il}.{o1}.{ih}") };
                        h.lp.insert(&key, (cond::Rule { rg, ..rule.clone() }).to_json().as_str())?;
                    }
                    Some(None) => h.lp.delete(&key)?,
                }
            }
        }
        self.gen += 1;
        let h = tab_handles(&self.doc, tab)?;
        let list = if axis == Axis::Row { h.rows } else { h.cols };
        let start = raw_pos(&list, t, axis, at);
        let end = raw_pos(&list, t, axis, at + n - 1) + 1;
        list.delete(start, end - start)?;
        self.doc.commit();
        Ok(())
    }

    /// Fills `r0..=r1 x c0..=c1` from its first row (down) or first column (right), shifting references.
    pub fn fill(&mut self, tab: &str, r0: usize, c0: usize, r1: usize, c1: usize, down: bool) -> Result<()> {
        let mut data = Vec::new();
        for r in r0..=r1 {
            let mut line = Vec::new();
            for c in c0..=c1 {
                let (sr, sc) = if down { (r0, c) } else { (r, c0) };
                let src = self.input(tab, sr, sc)?;
                line.push(shift_formula(&src, (r - sr) as i64, (c - sc) as i64));
            }
            data.push(line);
        }
        self.set_cells(tab, r0, c0, &data)
    }

    /// Imports CSV text into a new tab named `name`. Returns the tab id.
    pub fn import_csv(&mut self, name: &str, text: &str) -> Result<String> {
        let data = csv::parse(text, ',');
        let width = data.iter().map(|r| r.len()).max().unwrap_or(0);
        let tab = self.add_tab(name)?;
        if data.is_empty() || width == 0 {
            return Ok(tab);
        }
        self.set_cells(&tab, 0, 0, &data)?;
        Ok(tab)
    }

    // ---- xlsx hooks (see crates/wasm) ----
    pub fn model_for_export(&mut self) -> Result<&Model<'static>> {
        self.ensure_model()?;
        Ok(&self.calc.as_ref().unwrap().1)
    }

    /// Cell positions to dump all inputs of a tab as `(row, col, A1 input)` for tests and export.
    pub fn dump(&mut self, tab: &str) -> Result<Vec<(usize, usize, String)>> {
        let (nr, nc) = self.used(tab)?;
        let mut v = Vec::new();
        for r in 0..nr {
            for c in 0..nc {
                let s = self.input(tab, r, c)?;
                if !s.is_empty() {
                    v.push((r, c, s));
                }
            }
        }
        Ok(v)
    }

    /// Every displayed value of a tab (for convergence tests).
    pub fn values(&mut self, tab: &str) -> Result<Vec<Vec<String>>> {
        let (nr, nc) = self.used(tab)?;
        let view = self.view(tab, 0, nr, 0, nc)?;
        Ok(view.into_iter().map(|r| r.into_iter().map(|c| c.d).collect()).collect())
    }
}

/// Limits for an imported xlsx (a zip): declared uncompressed bytes in total, and parts.
#[cfg(feature = "xlsx")]
pub const XLSX_MAX_BYTES: u64 = 100_000_000;
#[cfg(feature = "xlsx")]
pub const XLSX_MAX_ENTRIES: usize = 500;

/// IronCalc's styles reader indexes the first `<fonts>`, `<fills>`, `<borders>`, `<cellStyleXfs>`, `<cellXfs>` and
/// `<cellStyles>` of `xl/styles.xml` without checking that they exist (and panics, which ends the page). Refuses a file
/// whose styles part lacks one of them. Only direct children of the root count, comments and CDATA are skipped.
#[cfg(feature = "xlsx")]
fn check_styles_present(bytes: &[u8]) -> Result<()> {
    use std::io::Read;
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|_| Error("this is not a valid xlsx (zip) file".into()))?;
    let Ok(f) = z.by_name("xl/styles.xml") else { return err("this xlsx has no styles part (xl/styles.xml)") };
    let mut text = Vec::new();
    f.take(XLSX_MAX_BYTES).read_to_end(&mut text).map_err(|_| Error("this xlsx styles part is damaged".into()))?;
    let missing = styles_missing(&String::from_utf8_lossy(&text));
    if let Some(name) = missing {
        return err(&format!("this xlsx cannot be read: its styles part has no <{name}> section"));
    }
    Ok(())
}

#[cfg(feature = "xlsx")]
fn styles_missing(xml: &str) -> Option<&'static str> {
    const NEEDED: [&str; 6] = ["fonts", "fills", "borders", "cellStyleXfs", "cellXfs", "cellStyles"];
    let b = xml.as_bytes();
    let (mut i, mut depth) = (0, 0usize);
    let mut found = [false; 6];
    while i < b.len() {
        if b[i] != b'<' {
            i += 1;
            continue;
        }
        let rest = &xml[i..];
        let skip = |end: &str| rest.find(end).map_or(b.len() - i, |p| p + end.len());
        if rest.starts_with("<!--") {
            i += skip("-->");
        } else if rest.starts_with("<![CDATA[") {
            i += skip("]]>");
        } else if rest.starts_with("<?") || rest.starts_with("<!") {
            i += skip(">");
        } else {
            // a tag: find its closing '>' outside quotes
            let (mut j, mut q) = (i + 1, 0u8);
            while j < b.len() && (q != 0 || b[j] != b'>') {
                if q != 0 && b[j] == q {
                    q = 0;
                } else if q == 0 && (b[j] == b'"' || b[j] == b'\'') {
                    q = b[j];
                }
                j += 1;
            }
            let tag = &xml[i + 1..j.min(b.len())];
            if let Some(_) = tag.strip_prefix('/') {
                depth = depth.saturating_sub(1);
            } else {
                let name = tag.split(|c: char| c.is_whitespace() || c == '/').next().unwrap_or("");
                let local = name.rsplit(':').next().unwrap_or("");
                if depth == 1 {
                    if let Some(k) = NEEDED.iter().position(|n| *n == local) {
                        found[k] = true;
                    }
                }
                if !tag.ends_with('/') {
                    depth += 1;
                }
            }
            i = j + 1;
        }
    }
    NEEDED.iter().zip(found).find(|(_, f)| !f).map(|(n, _)| *n)
}

/// Reads the zip directory with the same `zip` crate (and the same bytes) that the import uses, and
/// refuses a file that declares too many parts or too many bytes. The zip reader never yields more
/// than an entry's declared size, so the declared total is a hard bound for what the import inflates.
#[cfg(feature = "xlsx")]
pub fn check_xlsx_zip(bytes: &[u8]) -> Result<()> {
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|_| Error("this is not a valid xlsx (zip) file".into()))?;
    if z.len() > XLSX_MAX_ENTRIES {
        return err(&format!("this xlsx has {} parts (the limit is {XLSX_MAX_ENTRIES})", z.len()));
    }
    let mut total: u64 = 0;
    for i in 0..z.len() {
        let f = z.by_index_raw(i).map_err(|_| Error("this xlsx directory is damaged".into()))?;
        total = total.saturating_add(f.size());
        if total > XLSX_MAX_BYTES {
            return err(&format!("this xlsx would expand to more than {} MB", XLSX_MAX_BYTES / 1_000_000));
        }
    }
    Ok(())
}

#[cfg(feature = "xlsx")]
impl SheetDoc {
    /// The whole spreadsheet as an .xlsx file: values, formulas, formats, borders, merged cells, sizes, hidden lines and frozen panes.
    pub fn export_xlsx(&mut self) -> Result<Vec<u8>> {
        self.ensure_layout();
        self.warnings.clear();
        let (model, dropped) = build_model(&self.doc, &self.layout.as_ref().unwrap().1, true, true, !self.rules_off)?;
        if dropped > 0 {
            self.warnings.push(format!("{dropped} cells with more than {MAX_EXPORT_STYLES} different formats lost their formatting in the file"));
        }
        let out = ironcalc::export::save_xlsx_to_writer(&model, std::io::Cursor::new(Vec::new())).map_err(|e| Error(format!("xlsx: {e}")))?;
        Ok(out.into_inner())
    }

    /// Imports every sheet of an .xlsx file as a new tab, with its formats, borders, merged cells, column widths,
    /// row heights, hidden lines, frozen panes and gridlines. Returns the new tab ids.
    pub fn import_xlsx(&mut self, bytes: &[u8], base_name: &str) -> Result<Vec<String>> {
        self.warnings.clear();
        check_xlsx_zip(bytes)?;
        check_styles_present(bytes)?;
        let wb = ironcalc::import::load_from_xlsx_bytes(bytes, base_name, "en", "UTC").map_err(|e| Error(format!("xlsx: {e}")))?;
        let model = Model::from_workbook(wb, "en").map_err(Error)?;
        let props = model.get_worksheets_properties();
        let mut grids: Vec<Vec<Vec<String>>> = vec![Vec::new(); props.len()];
        let mut styled: Vec<Vec<(usize, usize, CellP)>> = vec![Vec::new(); props.len()];
        // the file's default style: what a cell nobody ever touched has
        let base = model.get_style_for_cell(0, 1_000_000, 16_000).map_err(Error)?;
        let theme = model.workbook.theme.clone();
        for c in model.get_all_cells() {
            let (si, r, col) = (c.index as usize, c.row, c.column);
            let inside = r >= 1 && col >= 1 && r as usize <= MAX_ROWS && col as usize <= MAX_COLS;
            // (a blank cell is no content, wherever it is; only a value or formula out of bounds refuses the file)
            let text = match model.get_cell_formula(c.index, r, col).map_err(Error)? {
                Some(f) => Some(f),
                None => match model.get_cell_value_by_index(c.index, r, col).map_err(Error)? {
                    CellValue::None => None,
                    CellValue::String(s) => Some(s),
                    CellValue::Number(n) => Some(format!("{n}")),
                    CellValue::Boolean(b) => Some((if b { "TRUE" } else { "FALSE" }).into()),
                },
            };
            if !inside {
                if text.is_none() {
                    continue;
                }
                return err("that spreadsheet is larger than 100,000 rows or 702 columns");
            }
            let (r, col) = ((r - 1) as usize, (col - 1) as usize);
            if let Ok(st) = model.get_style_for_cell(c.index, r as i32 + 1, col as i32 + 1) {
                let p = fmt::from_style(&st, &base, &theme);
                if !p.is_empty() {
                    styled[si].push((r, col, p));
                }
            }
            let Some(text) = text else { continue };
            let g = &mut grids[si];
            if g.len() <= r {
                g.resize(r + 1, Vec::new());
            }
            if g[r].len() <= col {
                g[r].resize(col + 1, String::new());
            }
            g[r][col] = text;
        }
        let mut ids = Vec::new();
        for p in &props {
            ids.push(self.add_tab(&p.name)?);
        }
        for (si, (id, g)) in ids.iter().zip(&grids).enumerate() {
            if !g.is_empty() {
                self.set_cells(id, 0, 0, g)?;
            }
            self.import_layout(id, &model.workbook.worksheets[si], &styled[si])?;
        }
        Ok(ids)
    }

    /// The formats and layout of one imported sheet. Repeated `<col>`, `<row>` and merge entries are folded first (the
    /// last one of an index wins), so each index is one write however many entries the file has.
    fn import_layout(&mut self, tab: &str, ws: &ironcalc_base::types::Worksheet, styled: &[(usize, usize, CellP)]) -> Result<()> {
        // merges: distinct, in the sheet's limits, no larger than one command could make, at most MAX_MERGES
        let mut merges: Vec<(usize, usize, usize, usize)> = Vec::new();
        let mut seen = HashSet::new();
        let (mut too_many, mut too_big) = (0usize, 0usize);
        for m in &ws.merged_cells {
            let (r0, c0, r1, c1) = (m.row as i64 - 1, m.column as i64 - 1, m.last_row() as i64 - 1, m.last_column() as i64 - 1);
            if r0 < 0 || c0 < 0 || r1 < r0 || c1 < c0 || r1 >= MAX_ROWS as i64 || c1 >= MAX_COLS as i64 {
                continue;
            }
            let k = (r0 as usize, c0 as usize, r1 as usize, c1 as usize);
            if (k.2 - k.0 + 1) * (k.3 - k.1 + 1) > MAX_FORMAT_CELLS {
                too_big += 1;
            } else if merges.len() >= MAX_MERGES {
                too_many += 1;
            } else if seen.insert(k) {
                merges.push(k);
            }
        }
        if too_many > 0 {
            self.warnings.push(format!("{too_many} merged areas beyond the first {MAX_MERGES} of a sheet were left out"));
        }
        if too_big > 0 {
            self.warnings.push(format!("{too_big} merged areas larger than {MAX_FORMAT_CELLS} cells were left out"));
        }
        let (mut nr, mut nc) = (0, 0);
        for (r, c, _) in styled {
            (nr, nc) = (nr.max(r + 1), nc.max(c + 1));
        }
        for m in &merges {
            (nr, nc) = (nr.max(m.2 + 1), nc.max(m.3 + 1));
        }
        if nr > 0 {
            self.grow(tab, nr.min(MAX_ROWS), nc.min(MAX_COLS))?;
        }
        self.ensure_layout();
        let ix = self.tab_ix(tab)?;
        let t = self.layout.as_ref().unwrap().1.tabs[ix].clone();
        let h = tab_handles(&self.doc, tab)?;
        for (r, c, p) in styled {
            if let (Some(r), Some(c)) = (t.rows.get(*r), t.cols.get(*c)) {
                Self::write_cell(&h, &format!("{r}.{c}"), p)?;
            }
        }
        // columns: (hidden, width), one slot per column
        let mut cols: Vec<Option<(bool, Option<f64>)>> = vec![None; t.cols.len()];
        for col in &ws.cols {
            let spec = (col.hidden, (col.custom_width && col.width.is_finite()).then_some(col.width));
            for c in col.min.max(1)..=col.max.min(t.cols.len() as i32) {
                cols[c as usize - 1] = Some(spec);
            }
        }
        for (id, spec) in t.cols.iter().zip(&cols) {
            let Some((hidden, width)) = spec else { continue };
            if *hidden {
                h.lp.insert(&format!("hc.{id}"), true)?;
            }
            if let Some(w) = width {
                h.colw.insert(id, (w * ironcalc_base::COLUMN_WIDTH_FACTOR).clamp(24.0, 800.0))?;
            }
        }
        let mut rows: std::collections::BTreeMap<usize, (bool, Option<f64>)> = std::collections::BTreeMap::new();
        for row in &ws.rows {
            let Some(r) = usize::try_from(row.r - 1).ok().filter(|r| *r < t.rows.len()) else { continue };
            rows.insert(r, (row.hidden, (row.custom_height && row.height.is_finite()).then_some(row.height)));
        }
        for (r, spec) in rows {
            let id = &t.rows[r];
            if spec.0 {
                h.lp.insert(&format!("hr.{id}"), true)?;
            }
            if let Some(height) = spec.1 {
                h.lp.insert(&format!("rh.{id}"), (height * ironcalc_base::ROW_HEIGHT_FACTOR).clamp(MIN_ROW_H, MAX_ROW_H))?;
            }
        }
        for (r0, c0, r1, c1) in merges {
            if let (Some(a), Some(b), Some(x), Some(y)) = (t.rows.get(r0), t.cols.get(c0), t.rows.get(r1), t.cols.get(c1)) {
                h.lp.insert(&format!("mg.{}", new_id()), format!("{a}.{b}.{x}.{y}").as_str())?;
            }
        }
        if ws.frozen_rows > 0 {
            h.lp.insert("fr", (ws.frozen_rows as usize).min(t.rows.len().saturating_sub(1)).min(MAX_FREEZE_ROWS) as i64)?;
        }
        if ws.frozen_columns > 0 {
            h.lp.insert("fc", (ws.frozen_columns as usize).min(t.cols.len().saturating_sub(1)).min(MAX_FREEZE_COLS) as i64)?;
        }
        if !ws.show_grid_lines {
            h.lp.insert("gl", false)?;
        }
        self.doc.commit();
        self.gen += 1;
        Ok(())
    }
}

/// Position in the raw list of the id shown at `view_pos` (the raw list may hold repeats after concurrent undo).
fn raw_pos(list: &LoroMovableList, t: &TabLayout, axis: Axis, view_pos: usize) -> usize {
    let order = if axis == Axis::Row { &t.rows } else { &t.cols };
    if list.len() == order.len() {
        return view_pos;
    }
    let Some(id) = order.get(view_pos) else { return list.len() };
    list.to_vec().iter().position(|v| matches!(v, LoroValue::String(s) if s.to_string() == *id)).unwrap_or(list.len())
}

fn display(model: &Model<'static>, si: u32, r: i32, c: i32, code: &str, dp: Option<u8>) -> (String, char) {
    match model.get_cell_value_by_index(si, r, c) {
        Ok(CellValue::None) => (String::new(), ' '),
        Ok(CellValue::Number(n)) => {
            // this app's own formatter for its five basic formats and for a chosen number of decimals; IronCalc's
            // (which the model was given the format for) for dates, durations, accounting and imported codes
            let own = if fmt::native_code(code) || (code.is_empty() && dp.is_some()) { fmt::fmt_number(n, code, dp) } else { None };
            match own {
                Some(s) => (s, 'n'),
                None => (model.get_formatted_cell_value(si, r, c).unwrap_or_default(), 'n'),
            }
        }
        Ok(CellValue::String(s)) => {
            let k = if matches!(model.get_cell_type(si, r, c), Ok(CellType::ErrorValue)) { 'e' } else { 's' };
            (s, k)
        }
        Ok(CellValue::Boolean(b)) => ((if b { "TRUE" } else { "FALSE" }).into(), 'b'),
        Err(_) => (String::new(), ' '),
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
    fn exchange(a: &mut SheetDoc, b: &mut SheetDoc) {
        flush(a, b);
        flush(b, a);
    }
    fn pair() -> (SheetDoc, SheetDoc, String) {
        let mut a = SheetDoc::create("Sheet1").unwrap();
        let mut b = SheetDoc::empty();
        flush(&mut a, &mut b);
        let tab = a.tabs()[0].id.clone();
        (a, b, tab)
    }
    fn val(s: &mut SheetDoc, tab: &str, r: usize, c: usize) -> String {
        s.view(tab, r, r + 1, c, c + 1).unwrap()[0][0].d.clone()
    }
    fn numbers(a: &mut SheetDoc, tab: &str) {
        for r in 0..9 {
            a.set_cell(tab, r, 0, &(r + 1).to_string()).unwrap();
        }
    }

    #[test]
    fn concurrent_cell_edits_merge() {
        let (mut a, mut b, tab) = pair();
        a.set_cell(&tab, 0, 0, "10").unwrap();
        b.set_cell(&tab, 1, 0, "20").unwrap();
        b.set_cell(&tab, 5, 5, "hello").unwrap();
        a.set_cell(&tab, 2, 0, "=A1+A2").unwrap();
        // the same cell edited on both: one winner, the same on both
        a.set_cell(&tab, 9, 9, "from a").unwrap();
        b.set_cell(&tab, 9, 9, "from b").unwrap();
        exchange(&mut a, &mut b);
        assert_eq!(a.dump(&tab).unwrap(), b.dump(&tab).unwrap());
        assert_eq!(val(&mut a, &tab, 2, 0), "30");
        assert_eq!(val(&mut b, &tab, 2, 0), "30");
        assert_eq!(val(&mut b, &tab, 5, 5), "hello");
        assert_eq!(val(&mut a, &tab, 9, 9), val(&mut b, &tab, 9, 9));
    }

    #[test]
    fn insert_on_one_device_formula_on_the_other() {
        for insert_at in [0usize, 4, 9] {
            let (mut a, mut b, tab) = pair();
            numbers(&mut a, &tab);
            exchange(&mut a, &mut b);
            // A inserts a row; B, not knowing, writes a formula over A2:A9.
            a.insert_lines(&tab, Axis::Row, insert_at, 1).unwrap();
            b.set_cell(&tab, 0, 1, "=SUM(A2:A9)").unwrap();
            exchange(&mut a, &mut b);
            assert_eq!(a.dump(&tab).unwrap(), b.dump(&tab).unwrap());
            assert_eq!(a.values(&tab).unwrap(), b.values(&tab).unwrap(), "both devices evaluate identically");
            let fr = if insert_at == 0 { 1 } else { 0 };
            let expect = match insert_at {
                0 => "=SUM(A3:A10)",
                4 => "=SUM(A2:A10)",
                _ => "=SUM(A2:A9)", // inserted below the range's last row: the range is unchanged
            };
            assert_eq!(a.input(&tab, fr, 1).unwrap(), expect, "insert at {insert_at}");
            assert_eq!(val(&mut a, &tab, fr, 1), "44", "2+..+9, insert at {insert_at}");
            assert_eq!(val(&mut b, &tab, fr, 1), "44");
        }
    }

    #[test]
    fn deleting_rows_shrinks_ranges() {
        let (mut a, _b, tab) = pair();
        numbers(&mut a, &tab);
        a.set_cell(&tab, 0, 1, "=SUM(A2:A9)").unwrap();
        a.delete_lines(&tab, Axis::Row, 8, 1).unwrap(); // the last row of the range
        assert_eq!(a.input(&tab, 0, 1).unwrap(), "=SUM(A2:A8)");
        assert_eq!(val(&mut a, &tab, 0, 1), "35");
        a.delete_lines(&tab, Axis::Row, 3, 1).unwrap(); // inside
        assert_eq!(a.input(&tab, 0, 1).unwrap(), "=SUM(A2:A7)");
        a.delete_lines(&tab, Axis::Row, 1, 1).unwrap(); // first row of the range
        assert_eq!(a.input(&tab, 0, 1).unwrap(), "=SUM(A2:A6)");
        a.delete_lines(&tab, Axis::Row, 1, 5).unwrap(); // everything it covered
        assert_eq!(a.input(&tab, 0, 1).unwrap(), "=SUM(#REF!)");
        // undo brings the rows and the formula back
        assert!(a.undo().unwrap());
        assert_eq!(a.input(&tab, 0, 1).unwrap(), "=SUM(A2:A6)");
        assert_eq!(val(&mut a, &tab, 0, 1), "29");
    }

    #[test]
    fn columns_insert_and_delete() {
        let (mut a, _b, tab) = pair();
        a.set_cell(&tab, 0, 0, "5").unwrap();
        a.set_cell(&tab, 0, 2, "=A1*2").unwrap();
        a.insert_lines(&tab, Axis::Col, 0, 2).unwrap();
        assert_eq!(a.input(&tab, 0, 4).unwrap(), "=C1*2");
        assert_eq!(val(&mut a, &tab, 0, 4), "10");
        a.delete_lines(&tab, Axis::Col, 0, 2).unwrap();
        assert_eq!(a.input(&tab, 0, 2).unwrap(), "=A1*2");
        a.delete_lines(&tab, Axis::Col, 0, 1).unwrap();
        assert_eq!(a.input(&tab, 0, 1).unwrap(), "=#REF!*2");
    }

    #[test]
    fn tabs_references_survive_rename_and_delete() {
        let (mut a, mut b, t1) = pair();
        let t2 = a.add_tab("Data").unwrap();
        a.set_cell(&t2, 0, 0, "5").unwrap();
        a.set_cell(&t1, 0, 0, "=Data!A1*2").unwrap();
        a.set_cell(&t1, 1, 0, "=SUM(Data!A1:A3)").unwrap();
        exchange(&mut a, &mut b);
        assert_eq!(val(&mut a, &t1, 0, 0), "10");
        a.rename_tab(&t2, "My Numbers").unwrap();
        assert_eq!(a.input(&t1, 0, 0).unwrap(), "='My Numbers'!A1*2");
        assert_eq!(a.input(&t1, 1, 0).unwrap(), "=SUM('My Numbers'!A1:A3)");
        assert_eq!(val(&mut a, &t1, 0, 0), "10");
        assert!(a.rename_tab(&t1, "my numbers").is_err());
        exchange(&mut a, &mut b);
        assert_eq!(val(&mut b, &t1, 1, 0), "5");
        b.delete_tab(&t2).unwrap();
        assert_eq!(b.input(&t1, 0, 0).unwrap(), "=#REF!*2");
        assert!(b.delete_tab(&t1).is_err(), "the last tab stays");
    }

    #[test]
    fn same_name_tabs_made_concurrently_both_work() {
        let (mut a, mut b, _t) = pair();
        a.add_tab("Budget").unwrap();
        b.add_tab("Budget").unwrap();
        exchange(&mut a, &mut b);
        let names: Vec<String> = a.tabs().into_iter().map(|t| t.name).collect();
        assert_eq!(names, b.tabs().into_iter().map(|t| t.name).collect::<Vec<_>>());
        assert_eq!(names.len(), 3);
        assert_eq!(names.iter().collect::<HashSet<_>>().len(), 3);
        let t = a.tabs()[1].id.clone();
        a.view(&t, 0, 1, 0, 1).unwrap();
    }

    #[test]
    fn undo_redo_and_formats() {
        let (mut a, _b, tab) = pair();
        a.set_cell(&tab, 0, 0, "1234.5").unwrap();
        a.format_range(&tab, 0, 0, 0, 0, "toggle:b").unwrap();
        a.format_range(&tab, 0, 0, 0, 0, "num:cur").unwrap();
        let v = &a.view(&tab, 0, 1, 0, 1).unwrap()[0][0];
        assert_eq!((v.d.as_str(), v.f.as_str(), v.k), ("$1,234.50", "b f:cur", 'n'));
        a.format_range(&tab, 0, 0, 0, 0, "toggle:b").unwrap();
        assert_eq!(a.view(&tab, 0, 1, 0, 1).unwrap()[0][0].f, "f:cur");
        assert!(a.undo().unwrap() && a.undo().unwrap());
        assert_eq!(a.view(&tab, 0, 1, 0, 1).unwrap()[0][0].f, "b");
        assert!(a.undo().unwrap() && a.undo().unwrap());
        assert_eq!(a.input(&tab, 0, 0).unwrap(), "");
        assert!(a.redo().unwrap());
        assert_eq!(a.input(&tab, 0, 0).unwrap(), "1234.5");
        a.insert_lines(&tab, Axis::Row, 0, 3).unwrap();
        assert_eq!(a.input(&tab, 3, 0).unwrap(), "1234.5");
        a.undo().unwrap();
        assert_eq!(a.input(&tab, 0, 0).unwrap(), "1234.5");
        // clearing and the number formats
        a.clear_range(&tab, 0, 0, 5, 5).unwrap();
        assert_eq!(a.input(&tab, 0, 0).unwrap(), "");
        assert_eq!(fmt_number(-1234567.891, "num").unwrap(), "-1,234,567.89");
        assert_eq!(fmt_number(0.125, "pct").unwrap(), "12.50%");
        assert_eq!(fmt_number(-5.0, "cur").unwrap(), "-$5.00");
        assert_eq!(fmt_number(1234.5, "int").unwrap(), "1,235");
        assert_eq!(fmt_number(1234.5, "sci").unwrap(), "1.23E+3");
        assert!(fmt_number(1.0, "").is_none());
    }

    #[test]
    fn formula_text_handling() {
        assert_eq!(shift_formula("=A1+$B$2+Sheet2!C3+B$1", 1, 1), "=B2+$B$2+Sheet2!D4+C$1");
        assert_eq!(shift_formula("=LOG10(A1)&\"A2 B3\"", 2, 0), "=LOG10(A3)&\"A2 B3\"");
        assert_eq!(shift_formula("=A1", -1, 0), "=#REF!");
        assert_eq!(shift_formula("plain A1", 1, 1), "plain A1");
        let (mut a, _b, tab) = pair();
        a.set_cell(&tab, 0, 0, "=LOG10(100)+ATAN2(1,1)*0").unwrap();
        assert_eq!(val(&mut a, &tab, 0, 0), "2");
        a.set_cell(&tab, 1, 0, "=\"A5\"&\"x\"").unwrap();
        assert_eq!(a.input(&tab, 1, 0).unwrap(), "=\"A5\"&\"x\"");
        assert_eq!(val(&mut a, &tab, 1, 0), "A5x");
        // references beyond the current size grow the sheet
        a.set_cell(&tab, 0, 1, "=A1+AB2000").unwrap();
        assert_eq!(a.tab_size(&tab).unwrap().rows, 2000);
        assert_eq!(a.input(&tab, 0, 1).unwrap(), "=A1+AB2000");
        // fill down shifts relative references
        a.set_cell(&tab, 3, 0, "7").unwrap();
        a.set_cell(&tab, 3, 1, "=A4*2").unwrap();
        a.fill(&tab, 3, 1, 5, 1, true).unwrap();
        assert_eq!(a.input(&tab, 5, 1).unwrap(), "=A6*2");
    }

    #[test]
    fn csv_export_neutralizes_formula_text_but_the_clipboard_does_not() {
        let (mut a, _b, tab) = pair();
        a.set_cell(&tab, 0, 0, "@evil").unwrap();
        a.set_cell(&tab, 0, 1, "\tcmd").unwrap();
        a.set_cell(&tab, 0, 2, "=\"=\"&\"x\"").unwrap(); // a formula whose result is "=x"
        a.set_cell(&tab, 1, 0, "-5").unwrap();
        let csv = a.export_csv(&tab).unwrap();
        assert!(csv.starts_with("'@evil,'\tcmd,'=x\n-5,,\n"), "{csv}");
        assert!(a.copy_text(&tab, 0, 0, 0, 0).unwrap().starts_with("@evil"), "clipboard text is untouched");
    }

    #[test]
    fn csv_round_trip_and_big_import() {
        let (mut a, mut b, tab) = pair();
        a.set_cell(&tab, 0, 0, "Name").unwrap();
        a.set_cell(&tab, 0, 1, "Note, with comma").unwrap();
        a.set_cell(&tab, 1, 0, "say \"hi\"").unwrap();
        a.set_cell(&tab, 1, 1, "two\nlines").unwrap();
        a.set_cell(&tab, 2, 0, "3").unwrap();
        a.set_cell(&tab, 2, 1, "=A3*1.5").unwrap();
        let csv = a.export_csv(&tab).unwrap();
        assert!(csv.contains("\"Note, with comma\"") && csv.contains("4.5"), "{csv}");
        let t2 = a.import_csv("Copy", &csv).unwrap();
        assert_eq!(a.values(&tab).unwrap(), a.values(&t2).unwrap());

        // 10,000 rows: imported, sent in several updates, evaluated the same on the other device
        let mut big = String::new();
        for i in 1..=10_000 {
            big.push_str(&format!("{i},item {i},{}\n", i % 7));
        }
        big.push_str("=SUM(A1:A10000),=SUM(C1:C10000)\n");
        let t3 = a.import_csv("Big", &big).unwrap();
        let mut updates = 0;
        while let Some(u) = a.prepare_update().unwrap() {
            b.import(&u).unwrap();
            a.ack();
            updates += 1;
        }
        assert!(updates >= 2, "{updates} updates");
        assert_eq!(a.tab_size(&t3).unwrap().rows, 10_001);
        assert_eq!(val(&mut b, &t3, 10_000, 0), "50005000");
        assert_eq!(a.values(&t3).unwrap(), b.values(&t3).unwrap());
    }

    #[cfg(feature = "xlsx")]
    #[test]
    fn xlsx_round_trip() {
        let (mut a, _b, tab) = pair();
        a.set_cell(&tab, 0, 0, "Item").unwrap();
        a.set_cell(&tab, 1, 0, "3").unwrap();
        a.set_cell(&tab, 1, 1, "=A2*2").unwrap();
        a.set_cell(&tab, 2, 0, "TRUE").unwrap();
        let t2 = a.add_tab("Other").unwrap();
        a.set_cell(&t2, 0, 0, "=Sheet1!B2+1").unwrap();
        let bytes = a.export_xlsx().unwrap();
        assert_eq!(&bytes[..2], b"PK");
        let mut c = SheetDoc::create("First").unwrap();
        let ids = c.import_xlsx(&bytes, "book").unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(c.values(&ids[0]).unwrap(), a.values(&tab).unwrap());
        assert_eq!(c.values(&ids[1]).unwrap(), a.values(&t2).unwrap());
        assert_eq!(c.input(&ids[0], 1, 1).unwrap(), "=A2*2");
        assert_eq!(c.input(&ids[1], 0, 0).unwrap(), "=Sheet1!B2+1");
        assert!(c.import_xlsx(b"not a zip", "x").is_err());
    }

    #[cfg(feature = "xlsx")]
    fn cd_record(declared: u32, name: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&0x02014b50u32.to_le_bytes());
        for x in [20u16, 20, 0, 0, 0, 0x21] { v.extend_from_slice(&x.to_le_bytes()); }
        v.extend_from_slice(&0u32.to_le_bytes()); // crc
        v.extend_from_slice(&4u32.to_le_bytes()); // compressed
        v.extend_from_slice(&declared.to_le_bytes());
        for x in [name.len() as u16, 0, 0, 0, 0] { v.extend_from_slice(&x.to_le_bytes()); }
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes()); // local header offset
        v.extend_from_slice(name);
        v
    }

    /// The reviewer's PoC: a decoy directory at the declared offset (small sizes) and the real one
    /// abutting the end record (declares ~4 GB). A parser that follows the declared offset passes it;
    /// the zip crate prefers the abutting one. The check uses the zip crate, so it must refuse.
    #[cfg(feature = "xlsx")]
    #[test]
    fn xlsx_decoy_directory_is_refused() {
        let name = b"xl/workbook.xml";
        let decoy = cd_record(10, name);
        let real = cd_record(0xF000_0000, name);
        let mut f = vec![0u8; decoy.len()];
        let mut lh = Vec::new();
        lh.extend_from_slice(&0x04034b50u32.to_le_bytes());
        for x in [20u16, 0, 0, 0, 0x21] { lh.extend_from_slice(&x.to_le_bytes()); }
        lh.extend_from_slice(&[0; 4]);
        lh.extend_from_slice(&4u32.to_le_bytes());
        lh.extend_from_slice(&4u32.to_le_bytes());
        lh.extend_from_slice(&(name.len() as u16).to_le_bytes());
        lh.extend_from_slice(&0u16.to_le_bytes());
        lh.extend_from_slice(name);
        lh.extend_from_slice(b"<a/>");
        f.extend_from_slice(&lh);
        let cd_off = f.len() as u32;
        f.extend_from_slice(&decoy);
        f.extend_from_slice(&real);
        f.extend_from_slice(&0x06054b50u32.to_le_bytes());
        f.extend_from_slice(&[0; 4]);
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&(real.len() as u32).to_le_bytes());
        f.extend_from_slice(&cd_off.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        let e = check_xlsx_zip(&f).unwrap_err();
        assert!(e.to_string().contains("more than"), "{e}");
        let mut doc = SheetDoc::create("First").unwrap();
        assert!(doc.import_xlsx(&f, "x").is_err());
    }

    #[cfg(feature = "xlsx")]
    #[test]
    fn xlsx_entry_and_size_limits() {
        use std::io::Write;
        let mk = |n: usize, len: usize| {
            let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            let o = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            for i in 0..n { w.start_file(format!("f{i}.xml"), o).unwrap(); w.write_all(&vec![b'a'; len]).unwrap(); }
            w.finish().unwrap().into_inner()
        };
        assert!(check_xlsx_zip(&mk(3, 1000)).is_ok());
        assert!(check_xlsx_zip(&mk(XLSX_MAX_ENTRIES + 1, 1)).is_err());
        assert!(check_xlsx_zip(&mk(2, 60_000_000)).is_err()); // 120 MB declared, tiny compressed
    }

    /// An entry whose real data is larger than its declared size must not inflate past the declared size.
    #[cfg(feature = "xlsx")]
    #[test]
    fn xlsx_reader_never_inflates_past_declared_size() {
        use std::io::{Read, Write};
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        w.start_file("a.xml", zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated)).unwrap();
        w.write_all(&vec![b'a'; 5_000_000]).unwrap();
        let mut b = w.finish().unwrap().into_inner();
        // lie in both headers: declare 1000 bytes
        for sig in [0x04034b50u32, 0x02014b50] {
            let at = b.windows(4).position(|x| x == sig.to_le_bytes()).unwrap();
            let off = if sig == 0x04034b50 { at + 22 } else { at + 24 };
            b[off..off + 4].copy_from_slice(&1000u32.to_le_bytes());
        }
        check_xlsx_zip(&b).unwrap();
        let mut z = zip::ZipArchive::new(std::io::Cursor::new(&b[..])).unwrap();
        let mut f = z.by_index(0).unwrap();
        let mut out = Vec::new();
        let _ = f.read_to_end(&mut out); // an error (bad crc / size) is fine; more than one byte past declared is not
        assert!(out.len() <= 1001, "inflated {} bytes", out.len());
    }

    // ---------------------------------------------------------------- formats (Evolve Grid, wave A)

    fn cv(s: &mut SheetDoc, tab: &str, r: usize, c: usize) -> CellView {
        s.view(tab, r, r + 1, c, c + 1).unwrap().remove(0).remove(0)
    }
    fn pv(s: &mut SheetDoc, tab: &str, r: usize, c: usize) -> PView {
        cv(s, tab, r, c).p.unwrap_or_default()
    }

    #[test]
    fn concurrent_edits_of_different_formats_of_one_cell_both_survive() {
        let (mut a, mut b, tab) = pair();
        a.set_cell(&tab, 0, 0, "x").unwrap();
        exchange(&mut a, &mut b);
        a.format_range(&tab, 0, 0, 0, 0, "toggle:b").unwrap();
        a.format_range(&tab, 0, 0, 0, 0, "set:bg:#ffcc00").unwrap();
        b.format_range(&tab, 0, 0, 0, 0, "set:fc:#112233").unwrap();
        b.format_range(&tab, 0, 0, 0, 0, "set:ha:c").unwrap();
        b.format_range(&tab, 0, 0, 0, 0, "num:pct").unwrap();
        // the same property of the same cell: one winner, the same on both devices
        a.format_range(&tab, 0, 0, 0, 0, "set:fs:14").unwrap();
        b.format_range(&tab, 0, 0, 0, 0, "set:fs:18").unwrap();
        exchange(&mut a, &mut b);
        for s in [&mut a, &mut b] {
            let v = cv(s, &tab, 0, 0);
            assert!(v.f.contains('b') && v.f.contains("f:pct"), "{}", v.f);
            let p = v.p.unwrap();
            assert_eq!((p.bg.as_deref(), p.fc.as_deref(), p.ha), (Some("#ffcc00"), Some("#112233"), Some('c')));
        }
        assert_eq!(pv(&mut a, &tab, 0, 0).fs, pv(&mut b, &tab, 0, 0).fs);
        // a text edit on one device and a format on the other also both survive
        a.set_cell(&tab, 0, 0, "0.5").unwrap();
        b.format_range(&tab, 0, 0, 0, 0, "toggle:i").unwrap();
        exchange(&mut a, &mut b);
        for s in [&mut a, &mut b] {
            let v = cv(s, &tab, 0, 0);
            assert_eq!((v.d.as_str(), v.f.as_str()), ("50.00%", "b f:pct i"));
        }
    }

    #[test]
    fn sheets_of_the_first_versions_open_unchanged_and_migrate_on_write() {
        let (mut a, _b, tab) = pair();
        a.set_cell(&tab, 0, 0, "1234.5").unwrap();
        // what the first versions wrote: a token string in the tab's own `fmt` map
        let (r, c) = {
            let l = a.lay();
            (l.tabs[0].rows[0].clone(), l.tabs[0].cols[0].clone())
        };
        let h = tab_handles(&a.doc, &tab).unwrap();
        h.fmt.insert(&format!("{r}.{c}"), "b f:cur").unwrap();
        a.doc.commit();
        a.gen += 1;
        let v = cv(&mut a, &tab, 0, 0);
        assert_eq!((v.d.as_str(), v.f.as_str(), v.p.is_none()), ("$1,234.50", "b f:cur", true));
        a.format_range(&tab, 0, 0, 0, 0, "set:bg:#00ff00").unwrap();
        let v = cv(&mut a, &tab, 0, 0);
        assert_eq!((v.d.as_str(), v.f.as_str()), ("$1,234.50", "b f:cur"));
        assert!(h.fmt.get(&format!("{r}.{c}")).is_none(), "the old token string is gone after the cell was written");
        a.format_range(&tab, 0, 0, 0, 0, "toggle:b").unwrap();
        assert_eq!(cv(&mut a, &tab, 0, 0).f, "f:cur");
    }

    #[test]
    fn values_from_other_devices_are_never_trusted() {
        let (mut a, _b, tab) = pair();
        a.set_cell(&tab, 0, 0, "x").unwrap();
        let (r, c) = {
            let l = a.lay();
            (l.tabs[0].rows[0].clone(), l.tabs[0].cols[0].clone())
        };
        let h = tab_handles(&a.doc, &tab).unwrap();
        for (p, v) in [("fc", "red"), ("bg", "url(javascript:1)"), ("fs", "9999"), ("ha", "x"), ("nf", "bogus"), ("bt", "thin:expression(1)"), ("dp", "-1"), ("wr", "z"), ("b", "yes")] {
            h.fp.insert(&format!("{r}.{c}.{p}"), v).unwrap();
        }
        h.fp.insert(&format!("{r}.{c}.u"), "1").unwrap();
        h.lp.insert("fr", -4i64).unwrap();
        h.lp.insert("rh.nonsense", 1e300).unwrap();
        h.lp.insert("mg.evil", "a.b.c").unwrap();
        a.doc.commit();
        a.gen += 1;
        let v = cv(&mut a, &tab, 0, 0);
        assert_eq!((v.f.as_str(), v.d.as_str()), ("", "x"));
        assert_eq!(v.p, Some(PView { u: Some(true), ..PView::default() }), "only the valid property is read");
        let sz = a.tab_size(&tab).unwrap();
        assert_eq!((sz.fr, sz.mg.len(), sz.rh.len()), (0, 0, 0));
        // and the app itself refuses to write them
        assert!(a.format_range(&tab, 0, 0, 0, 0, "set:fc:red").is_err());
        assert!(a.format_range(&tab, 0, 0, 0, 0, "set:bg:#12345").is_err());
        assert!(a.format_range(&tab, 0, 0, 0, 0, "set:fs:5").is_err());
        assert!(a.format_range(&tab, 0, 0, 0, 0, "set:nf:date").is_err());
        assert!(a.format_range(&tab, 0, 0, 0, 0, "bd:all:wavy:#000000").is_err());
        assert!(a.format_range(&tab, 0, 0, 0, 0, "bd:all:thin:blue").is_err());
        assert!(a.format_range(&tab, 0, 0, 0, 0, "num:bogus").is_err());
        assert!(a.format_range(&tab, 0, 0, 0, 0, "dp:11").is_err());
    }

    #[test]
    fn borders_by_placement() {
        let (mut a, mut b, tab) = pair();
        let edges = |s: &mut SheetDoc, r: usize, c: usize| {
            let p = pv(s, &tab, r, c);
            [p.bt.is_some(), p.br.is_some(), p.bb.is_some(), p.bl.is_some()]
        };
        a.format_range(&tab, 1, 1, 3, 3, "bd:outer:medium:#ff0000").unwrap();
        assert_eq!(edges(&mut a, 1, 1), [true, false, false, true]);
        assert_eq!(edges(&mut a, 2, 2), [false; 4], "the inside has no lines");
        assert_eq!(edges(&mut a, 3, 3), [false, true, true, false]);
        // the line is on both sides: the neighbours outside carry it too
        assert_eq!(edges(&mut a, 0, 2), [false, false, true, false]);
        assert_eq!(edges(&mut a, 2, 4), [false, false, false, true]);
        a.format_range(&tab, 1, 1, 3, 3, "bd:inner:dotted:#00ff00").unwrap();
        assert_eq!(edges(&mut a, 2, 2), [true, true, true, true]);
        assert_eq!(pv(&mut a, &tab, 2, 2).bt.as_deref(), Some("dotted:#00ff00"));
        assert_eq!(pv(&mut a, &tab, 1, 1).bt.as_deref(), Some("medium:#ff0000"), "outer lines keep their style");
        a.format_range(&tab, 6, 6, 7, 7, "bd:horizontal:double:#0000ff").unwrap();
        assert_eq!(edges(&mut a, 6, 6), [false, false, true, false]);
        assert_eq!(edges(&mut a, 7, 6), [true, false, false, false]);
        a.format_range(&tab, 6, 6, 7, 7, "bd:vertical:thick:#0000ff").unwrap();
        assert_eq!(edges(&mut a, 6, 6), [false, true, true, false]);
        a.format_range(&tab, 9, 9, 9, 9, "bd:left:thin:#000000").unwrap();
        a.format_range(&tab, 9, 9, 9, 9, "bd:top:dashed:#000000").unwrap();
        a.format_range(&tab, 9, 9, 9, 9, "bd:right:thin:#000000").unwrap();
        a.format_range(&tab, 9, 9, 9, 9, "bd:bottom:thin:#000000").unwrap();
        assert_eq!(edges(&mut a, 9, 9), [true; 4]);
        a.format_range(&tab, 8, 8, 10, 10, "bd:clear").unwrap();
        assert_eq!(edges(&mut a, 9, 9), [false; 4]);
        exchange(&mut a, &mut b);
        assert_eq!(edges(&mut b, 1, 1), [true, true, true, true]);
        // lines follow their cells when rows are inserted above
        a.insert_lines(&tab, Axis::Row, 0, 2).unwrap();
        assert_eq!(edges(&mut a, 3, 1), [true, true, true, true]);
        // undo takes the insert back
        assert!(a.undo().unwrap());
        assert_eq!(edges(&mut a, 1, 1), [true, true, true, true]);
    }

    #[test]
    fn text_and_number_formats() {
        let (mut a, _b, tab) = pair();
        a.set_cell(&tab, 0, 0, "1234.5678").unwrap();
        a.set_cell(&tab, 1, 0, "45000.5").unwrap();
        for (op, want) in [("num:num", "1,234.57"), ("dp:0", "1,235"), ("dp:3", "1,234.568"), ("num:int", "1,235"), ("num:cur", "$1,234.57"), ("num:sci", "1.23E+3"), ("num:", "1234.5678")] {
            a.format_range(&tab, 0, 0, 0, 0, op).unwrap();
            assert_eq!(cv(&mut a, &tab, 0, 0).d, want, "{op}");
        }
        a.format_range(&tab, 0, 0, 0, 0, "dp:2").unwrap();
        assert_eq!(cv(&mut a, &tab, 0, 0).d, "1234.57", "automatic with chosen places");
        a.format_range(&tab, 0, 0, 0, 0, "num:acc").unwrap();
        assert!(cv(&mut a, &tab, 0, 0).d.contains("1,234.57"), "{}", cv(&mut a, &tab, 0, 0).d);
        for (code, want) in [("date", "2023-03-15"), ("time", "12:00:00"), ("dt", "2023-03-15 12:00:00"), ("dur", "1080012:00:00")] {
            a.format_range(&tab, 1, 0, 1, 0, &format!("num:{code}")).unwrap();
            assert_eq!(cv(&mut a, &tab, 1, 0).d, want, "{code}");
        }
        a.format_range(&tab, 1, 0, 1, 0, "num:txt").unwrap();
        assert_eq!(cv(&mut a, &tab, 1, 0).d, "45000.5");
        a.format_range(&tab, 0, 0, 1, 0, "toggle:u").unwrap();
        a.format_range(&tab, 0, 0, 1, 0, "toggle:s").unwrap();
        a.format_range(&tab, 0, 0, 1, 0, "set:va:m").unwrap();
        a.format_range(&tab, 0, 0, 1, 0, "set:wr:w").unwrap();
        let p = pv(&mut a, &tab, 1, 0);
        assert_eq!((p.u, p.x, p.va, p.wr), (Some(true), Some(true), Some('m'), Some('w')));
        a.format_range(&tab, 0, 0, 1, 0, "clear").unwrap();
        assert_eq!((cv(&mut a, &tab, 1, 0).p, cv(&mut a, &tab, 1, 0).f.as_str()), (None, ""));
    }

    #[test]
    fn merged_areas_follow_inserts_and_deletes() {
        let (mut a, mut b, tab) = pair();
        for r in 0..6 {
            for c in 0..4 {
                a.set_cell(&tab, r, c, &format!("{r}{c}")).unwrap();
            }
        }
        a.merge(&tab, 1, 1, 3, 2, "all").unwrap();
        assert_eq!(a.tab_size(&tab).unwrap().mg, vec![[1, 1, 3, 2]]);
        assert_eq!(a.input(&tab, 1, 1).unwrap(), "11", "the top left value stays");
        assert_eq!(a.input(&tab, 2, 2).unwrap(), "", "the other values go");
        exchange(&mut a, &mut b);
        assert_eq!(b.tab_size(&tab).unwrap().mg, vec![[1, 1, 3, 2]]);
        // a row inserted inside grows the area; above or below it, it moves or stays
        a.insert_lines(&tab, Axis::Row, 2, 1).unwrap();
        assert_eq!(a.tab_size(&tab).unwrap().mg, vec![[1, 1, 4, 2]]);
        a.insert_lines(&tab, Axis::Row, 0, 1).unwrap();
        assert_eq!(a.tab_size(&tab).unwrap().mg, vec![[2, 1, 5, 2]]);
        a.insert_lines(&tab, Axis::Col, 0, 1).unwrap();
        assert_eq!(a.tab_size(&tab).unwrap().mg, vec![[2, 2, 5, 3]]);
        // deleting the first row of the area shrinks it to the rows that are left; deleting all of them removes it
        a.delete_lines(&tab, Axis::Row, 2, 1).unwrap();
        assert_eq!(a.tab_size(&tab).unwrap().mg, vec![[2, 2, 4, 3]]);
        a.delete_lines(&tab, Axis::Row, 3, 1).unwrap();
        assert_eq!(a.tab_size(&tab).unwrap().mg, vec![[2, 2, 3, 3]]);
        a.delete_lines(&tab, Axis::Col, 3, 1).unwrap();
        assert_eq!(a.tab_size(&tab).unwrap().mg, vec![[2, 2, 3, 2]], "one column left: the area is two rows high");
        assert!(a.undo().unwrap());
        assert_eq!(a.tab_size(&tab).unwrap().mg, vec![[2, 2, 3, 3]], "undo brings the area back");
        a.delete_lines(&tab, Axis::Row, 2, 2).unwrap();
        assert!(a.tab_size(&tab).unwrap().mg.is_empty(), "every row of the area deleted");
        assert!(a.undo().unwrap());
        // horizontal and vertical merges, unmerge, overlap replaces
        a.merge(&tab, 8, 0, 9, 2, "h").unwrap();
        assert_eq!(a.tab_size(&tab).unwrap().mg.len(), 3);
        a.merge(&tab, 12, 0, 13, 2, "v").unwrap();
        assert_eq!(a.tab_size(&tab).unwrap().mg.len(), 6);
        a.merge(&tab, 8, 1, 10, 1, "all").unwrap();
        let mg = a.tab_size(&tab).unwrap().mg;
        assert!(mg.contains(&[8, 1, 10, 1]) && !mg.contains(&[8, 0, 8, 2]) && mg.contains(&[9, 0, 9, 2]) == false);
        a.merge(&tab, 0, 0, 20, 5, "unmerge").unwrap();
        assert!(a.tab_size(&tab).unwrap().mg.is_empty());
    }

    #[test]
    fn concurrent_merge_and_insert_agree() {
        let (mut a, mut b, tab) = pair();
        a.merge(&tab, 2, 2, 4, 4, "all").unwrap();
        b.insert_lines(&tab, Axis::Row, 3, 2).unwrap();
        b.merge(&tab, 3, 0, 5, 1, "all").unwrap(); // overlaps nothing in A's coordinates before the insert
        exchange(&mut a, &mut b);
        assert_eq!(a.tab_size(&tab).unwrap().mg, b.tab_size(&tab).unwrap().mg);
        assert!(!a.tab_size(&tab).unwrap().mg.is_empty());
        // two overlapping merges made at the same time: the same one wins everywhere
        let (mut c, mut d, tab2) = pair();
        c.merge(&tab2, 0, 0, 2, 2, "all").unwrap();
        d.merge(&tab2, 1, 1, 3, 3, "all").unwrap();
        exchange(&mut c, &mut d);
        let (mc, md) = (c.tab_size(&tab2).unwrap().mg, d.tab_size(&tab2).unwrap().mg);
        assert_eq!(mc, md);
        assert_eq!(mc.len(), 1);
    }

    #[test]
    fn layout_hidden_frozen_heights_and_gridlines_sync() {
        let (mut a, mut b, tab) = pair();
        a.set_hidden(&tab, Axis::Row, 2, 2, true).unwrap();
        a.set_hidden(&tab, Axis::Col, 1, 1, true).unwrap();
        a.set_row_height(&tab, 5, 60.0).unwrap();
        a.set_freeze(&tab, 2, 1).unwrap();
        a.set_gridlines(&tab, false).unwrap();
        a.set_col_width(&tab, 0, 180.0).unwrap();
        exchange(&mut a, &mut b);
        let s = b.tab_size(&tab).unwrap();
        assert_eq!((s.hr, s.hc, s.rh, s.fr, s.fc, s.gl, s.widths[0]), (vec![2, 3], vec![1], vec![(5, 60.0)], 2, 1, false, 180.0));
        // rows inserted above keep the hidden ones hidden (ids, not positions)
        b.insert_lines(&tab, Axis::Row, 0, 3).unwrap();
        assert_eq!(b.tab_size(&tab).unwrap().hr, vec![5, 6]);
        b.set_hidden(&tab, Axis::Row, 5, 2, false).unwrap();
        assert!(b.tab_size(&tab).unwrap().hr.is_empty());
        b.set_row_height(&tab, 8, 0.0).unwrap();
        assert!(b.tab_size(&tab).unwrap().rh.is_empty());
        assert!(a.set_hidden(&tab, Axis::Col, 0, 1000, true).is_err(), "never hide everything");
        a.set_freeze(&tab, 5000, 5000).unwrap();
        assert_eq!((a.tab_size(&tab).unwrap().fr, a.tab_size(&tab).unwrap().fc), (MAX_FREEZE_ROWS, 25));
    }

    #[test]
    fn paint_format_copies_and_tiles() {
        let (mut a, _b, tab) = pair();
        a.format_range(&tab, 0, 0, 0, 0, "toggle:b").unwrap();
        a.format_range(&tab, 0, 0, 0, 0, "set:bg:#abcdef").unwrap();
        a.format_range(&tab, 0, 0, 0, 0, "bd:outer:thin:#000000").unwrap();
        let src = a.copy_format(&tab, 0, 0, 0, 0).unwrap();
        a.paste_format(&tab, 3, 3, 4, 4, &src).unwrap();
        for (r, c) in [(3, 3), (3, 4), (4, 3), (4, 4)] {
            let v = cv(&mut a, &tab, r, c);
            assert_eq!((v.f.as_str(), v.p.unwrap().bg.as_deref()), ("b", Some("#abcdef")), "{r},{c}");
        }
        assert!(cv(&mut a, &tab, 5, 5).p.is_none());
        assert!(a.paste_format(&tab, 0, 0, 0, 0, "{\"cells\": 3}").is_err());
        assert!(a.paste_format(&tab, 0, 0, 0, 0, "not json").is_err());
    }

    #[cfg(feature = "xlsx")]
    #[test]
    fn xlsx_round_trips_every_format() {
        let (mut a, _b, tab) = pair();
        for (r, c, t) in [(0, 0, "Quarterly report"), (1, 0, "Item"), (1, 1, "Qty"), (1, 2, "Price"), (2, 0, "Tea"), (2, 1, "3"), (2, 2, "4.5"), (3, 0, "Some wrapped text that is long"), (4, 0, "0.256"), (5, 0, "45000.5")] {
            a.set_cell(&tab, r, c, t).unwrap();
        }
        a.merge(&tab, 0, 0, 0, 3, "all").unwrap();
        a.format_range(&tab, 0, 0, 0, 0, "toggle:b").unwrap();
        a.format_range(&tab, 0, 0, 0, 0, "set:fs:18").unwrap();
        a.format_range(&tab, 0, 0, 0, 0, "set:bg:#1a5276").unwrap();
        a.format_range(&tab, 0, 0, 0, 0, "set:fc:#ffffff").unwrap();
        a.format_range(&tab, 0, 0, 0, 0, "set:ha:c").unwrap();
        a.format_range(&tab, 1, 0, 1, 2, "toggle:i").unwrap();
        a.format_range(&tab, 1, 0, 1, 2, "toggle:u").unwrap();
        a.format_range(&tab, 1, 0, 1, 2, "toggle:s").unwrap();
        a.format_range(&tab, 1, 0, 2, 2, "bd:all:thin:#333333").unwrap();
        a.format_range(&tab, 1, 0, 2, 2, "bd:outer:thick:#aa0000").unwrap();
        a.format_range(&tab, 3, 0, 3, 0, "set:wr:w").unwrap();
        a.format_range(&tab, 3, 0, 3, 0, "set:va:t").unwrap();
        a.format_range(&tab, 3, 0, 3, 0, "set:ha:r").unwrap();
        a.format_range(&tab, 4, 0, 4, 0, "num:pct").unwrap();
        a.format_range(&tab, 4, 0, 4, 0, "dp:1").unwrap();
        a.format_range(&tab, 5, 0, 5, 0, "num:dt").unwrap();
        a.format_range(&tab, 8, 0, 8, 0, "bd:top:dashed:#00aa00").unwrap();
        a.format_range(&tab, 9, 0, 9, 0, "bd:top:dotted:#0000aa").unwrap();
        a.format_range(&tab, 10, 0, 10, 0, "bd:top:double:#aa00aa").unwrap();
        a.format_range(&tab, 11, 0, 11, 0, "bd:top:medium:#aaaa00").unwrap();
        a.set_col_width(&tab, 0, 220.0).unwrap();
        a.set_row_height(&tab, 3, 70.0).unwrap();
        a.set_hidden(&tab, Axis::Row, 6, 1, true).unwrap();
        a.set_hidden(&tab, Axis::Col, 5, 1, true).unwrap();
        a.set_freeze(&tab, 2, 1).unwrap();
        a.set_gridlines(&tab, false).unwrap();
        let bytes = a.export_xlsx().unwrap();
        let mut c = SheetDoc::create("First").unwrap();
        let ids = c.import_xlsx(&bytes, "book").unwrap();
        let t = &ids[0];
        for (r, col) in [(0, 0), (1, 0), (1, 2), (2, 1), (2, 2), (3, 0), (4, 0), (5, 0), (8, 0), (9, 0), (10, 0), (11, 0), (6, 0), (7, 7)] {
            let (x, y) = (cv(&mut a, &tab, r, col), cv(&mut c, t, r, col));
            assert_eq!((&x.d, &x.f, &x.p), (&y.d, &y.f, &y.p), "cell {r},{col}");
        }
        let (sa, sc) = (a.tab_size(&tab).unwrap(), c.tab_size(t).unwrap());
        assert_eq!((sa.mg.clone(), sa.hr.clone(), sa.hc.clone(), sa.fr, sa.fc, sa.gl), (sc.mg.clone(), sc.hr.clone(), sc.hc.clone(), sc.fr, sc.fc, sc.gl));
        assert_eq!(sa.mg, vec![[0, 0, 0, 3]]);
        assert_eq!((sc.widths[0], sc.rh.clone()), (220.0, vec![(3, 70.0)]));
        assert_eq!(pv(&mut c, t, 0, 0).fs, Some(18));
        assert_eq!(cv(&mut c, t, 4, 0).d, "25.6%");
        assert_eq!(cv(&mut c, t, 5, 0).d, "2023-03-15 12:00:00");
        assert_eq!(pv(&mut c, t, 1, 0).bl.as_deref(), Some("thick:#aa0000"));
        assert_eq!(pv(&mut c, t, 2, 1).bt.as_deref(), Some("thin:#333333"));
        assert_eq!(c.values(t).unwrap(), a.values(&tab).unwrap());
        // exporting the imported sheet again changes nothing
        let again = c.export_xlsx().unwrap();
        let mut d = SheetDoc::create("First").unwrap();
        let ids2 = d.import_xlsx(&again, "book").unwrap();
        // (the second tab of the new document: the first is the empty one it started with)
        assert_eq!(cv(&mut d, &ids2[1], 1, 0).p, cv(&mut a, &tab, 1, 0).p);
        assert_eq!(d.tab_size(&ids2[1]).unwrap().mg, vec![[0, 0, 0, 3]]);
    }

    // ---------------------------------------------------------------- hostile and odd sheets (fix round)

    /// Writes like a peer would: straight into the tab's layout map, then makes the reader look again.
    fn peer_lp(s: &mut SheetDoc, tab: &str, f: impl FnOnce(&TabH, &TabLayout)) {
        s.ensure_layout();
        let ix = s.tab_ix(tab).unwrap();
        let t = s.layout.as_ref().unwrap().1.tabs[ix].clone();
        let h = tab_handles(&s.doc, tab).unwrap();
        f(&h, &t);
        s.doc.commit();
        s.gen += 1;
        s.layout = None;
    }

    #[test]
    fn frozen_panes_are_clamped_on_every_path() {
        let mut a = SheetDoc::create("S").unwrap();
        let tab = a.tabs()[0].id.clone();
        a.ensure_size(&tab, 1000, 100).unwrap();
        a.set_freeze(&tab, 900, 90).unwrap();
        let z = a.tab_size(&tab).unwrap();
        assert_eq!((z.fr, z.fc), (MAX_FREEZE_ROWS, MAX_FREEZE_COLS), "local set");
        // a peer writes huge counts
        peer_lp(&mut a, &tab, |h, _| {
            h.lp.insert("fr", 99_990i64).unwrap();
            h.lp.insert("fc", 700i64).unwrap();
        });
        let z = a.tab_size(&tab).unwrap();
        assert_eq!((z.fr, z.fc), (MAX_FREEZE_ROWS, MAX_FREEZE_COLS), "from a peer");
        // a small tab keeps the old rule (one row stays unfrozen)
        let mut b = SheetDoc::create("S").unwrap();
        let t2 = b.tabs()[0].id.clone();
        b.set_freeze(&t2, 5000, 5000).unwrap();
        assert!(b.tab_size(&t2).unwrap().fr <= MAX_FREEZE_ROWS);
    }

    #[cfg(feature = "xlsx")]
    mod xl {
        use super::*;
        use std::io::Write;

        pub const STYLES: &str = r#"<?xml version="1.0" encoding="UTF-8"?><styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts><fills count="3"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill><fill><patternFill patternType="solid"><fgColor rgb="FFFF0000"/></patternFill></fill></fills><borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders><cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs><cellXfs count="2"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/><xf numFmtId="0" fontId="0" fillId="2" borderId="0" xfId="0" applyFill="1"/></cellXfs><cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles></styleSheet>"#;

        /// A one-sheet xlsx made by hand: `sheet` is the whole worksheet XML.
        pub fn mini(sheet: &str, styles: &str) -> Vec<u8> {
            let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            let o = zip::write::SimpleFileOptions::default();
            let parts = [
                ("[Content_Types].xml", r#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/></Types>"#),
                ("_rels/.rels", r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#),
                ("xl/workbook.xml", r#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="S" sheetId="1" r:id="rId1"/></sheets></workbook>"#),
                ("xl/_rels/workbook.xml.rels", r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/></Relationships>"#),
                ("xl/styles.xml", styles),
            ];
            for (n, c) in parts {
                z.start_file(n, o).unwrap();
                z.write_all(c.as_bytes()).unwrap();
            }
            z.start_file("xl/worksheets/sheet1.xml", o).unwrap();
            z.write_all(format!(r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">{sheet}</worksheet>"#).as_bytes()).unwrap();
            z.finish().unwrap().into_inner()
        }
        pub fn import(sheet: &str) -> (SheetDoc, String) {
            let mut s = SheetDoc::create("First").unwrap();
            let ids = s.import_xlsx(&mini(sheet, STYLES), "x").unwrap();
            (s, ids[0].clone())
        }
    }

    #[cfg(feature = "xlsx")]
    #[test]
    fn xlsx_frozen_pane_and_giant_merge_are_clamped() {
        // 2 KB file: ySplit 99,990 and a merge over A1:ZZ100000
        let (mut s, t) = xl::import(r#"<sheetViews><sheetView workbookViewId="0"><pane xSplit="600" ySplit="99990" topLeftCell="B99991" activePane="bottomRight" state="frozen"/></sheetView></sheetViews><sheetData><row r="1"><c r="A1"><v>1</v></c></row><row r="2"><c r="A2"><v>2</v></c></row></sheetData><mergeCells count="1"><mergeCell ref="A1:ZZ100000"/></mergeCells>"#);
        let z = s.tab_size(&t).unwrap();
        assert!(z.fr <= MAX_FREEZE_ROWS && z.fc <= MAX_FREEZE_COLS, "fr {} fc {}", z.fr, z.fc);
        assert!(z.rows < 5000, "a giant merge must not grow the tab ({} rows)", z.rows);
        assert!(z.mg.is_empty());
        assert!(s.take_warnings().iter().any(|w| w.contains("larger than")));
    }

    #[test]
    fn many_merges_are_capped_and_resolved_fast() {
        let mut a = SheetDoc::create("S").unwrap();
        let tab = a.tabs()[0].id.clone();
        a.ensure_size(&tab, 12_500, 4).unwrap();
        peer_lp(&mut a, &tab, |h, t| {
            for i in 0..12_500usize {
                h.lp.insert(&format!("mg.m{i:06}"), format!("{}.{}.{}.{}", t.rows[i], t.cols[0], t.rows[i], t.cols[1]).as_str()).unwrap();
            }
        });
        let t0 = std::time::Instant::now();
        let z = a.tab_size(&tab).unwrap();
        let first = t0.elapsed();
        assert_eq!(z.mg.len(), MAX_MERGES);
        // every call after the first reads from the cached formats and must stay fast with the cap reached
        let t1 = std::time::Instant::now();
        for _ in 0..3 {
            a.gen += 1;
            a.tab_size(&tab).unwrap();
        }
        assert!(t1.elapsed().as_millis() < 1500, "tab_size x3 took {:?} (first {:?})", t1.elapsed(), first);
        // the smaller id wins when two overlap, however many there are
        let mut b = SheetDoc::create("S").unwrap();
        let t2 = b.tabs()[0].id.clone();
        peer_lp(&mut b, &t2, |h, t| {
            for (id, (r0, c0, r1, c1)) in [("m1", (0, 0, 3, 3)), ("m2", (2, 2, 5, 5)), ("m3", (10, 0, 70, 0)), ("m4", (65, 0, 66, 1))] {
                h.lp.insert(&format!("mg.{id}"), format!("{}.{}.{}.{}", t.rows[r0], t.cols[c0], t.rows[r1], t.cols[c1]).as_str()).unwrap();
            }
        });
        assert_eq!(b.tab_size(&t2).unwrap().mg, vec![[0, 0, 3, 3], [10, 0, 70, 0]]);
    }

    #[cfg(feature = "xlsx")]
    #[test]
    fn xlsx_duplicate_cols_rows_and_merges_are_one_write_each() {
        let mut sheet = String::from("<cols>");
        for i in 0..3000 {
            sheet += &format!(r#"<col min="1" max="702" width="{}" customWidth="1"/>"#, 10 + i % 50);
        }
        sheet += r#"</cols><sheetData>"#;
        for _ in 0..500 {
            sheet += r#"<row r="1" ht="30" customHeight="1"><c r="A1"><v>1</v></c></row>"#;
        }
        sheet += r#"</sheetData><mergeCells>"#;
        for _ in 0..500 {
            sheet += r#"<mergeCell ref="A1:B1"/>"#;
        }
        sheet += "</mergeCells>";
        let before = {
            let s = SheetDoc::create("First").unwrap();
            s.doc.len_ops()
        };
        let t0 = std::time::Instant::now();
        let (mut s, t) = xl::import(&sheet);
        let ops = s.doc.len_ops() - before;
        assert!(ops < 5_000, "{ops} operations for a file with 702 columns, 1 row and 1 merge");
        assert!(t0.elapsed().as_secs() < 20);
        let z = s.tab_size(&t).unwrap();
        // the last entry of an index wins
        assert_eq!(z.widths[0], ((10 + 2999 % 50) as f64 * ironcalc_base::COLUMN_WIDTH_FACTOR).clamp(24.0, 800.0));
        assert_eq!(z.mg, vec![[0, 0, 0, 1]]);
        assert_eq!(z.rh.len(), 1);
    }

    #[cfg(feature = "xlsx")]
    #[test]
    fn xlsx_merges_beyond_the_cap_are_dropped_with_a_warning() {
        let mut sheet = String::from("<sheetData><row r=\"1\"><c r=\"A1\"><v>1</v></c></row></sheetData><mergeCells>");
        for i in 0..(MAX_MERGES + 40) {
            let (r, c) = (i / 300 + 1, (i % 300) * 2);
            sheet += &format!(r#"<mergeCell ref="{}{r}:{}{r}"/>"#, col_name(c), col_name(c + 1));
        }
        sheet += "</mergeCells>";
        let (mut s, t) = xl::import(&sheet);
        assert_eq!(s.tab_size(&t).unwrap().mg.len(), MAX_MERGES);
        assert!(s.take_warnings().iter().any(|w| w.contains("40 merged areas")));
    }

    #[test]
    fn display_model_styles_are_by_number_format_and_export_dedupes_and_caps() {
        let mut a = SheetDoc::create("S").unwrap();
        let tab = a.tabs()[0].id.clone();
        let n = MAX_EXPORT_STYLES + 100;
        a.ensure_size(&tab, n + 1, 3).unwrap();
        for r in 0..n {
            a.set_cell(&tab, r, 0, "45000").unwrap();
        }
        a.format_range(&tab, 0, 0, n - 1, 0, "num:date").unwrap();
        peer_lp(&mut a, &tab, |h, t| {
            for r in 0..n {
                h.fp.insert(&format!("{}.{}.bg", t.rows[r], t.cols[0]), format!("#{:06x}", r * 7 + 1).as_str()).unwrap();
            }
        });
        a.ensure_layout();
        let lay = a.layout.as_ref().unwrap().1.clone();
        let t0 = std::time::Instant::now();
        let (m, _) = build_model(&a.doc, &lay, false, true, true).unwrap();
        let display = t0.elapsed();
        assert!(m.workbook.styles.cell_xfs.len() <= 3, "display model holds {} styles", m.workbook.styles.cell_xfs.len());
        let t1 = std::time::Instant::now();
        let (m, dropped) = build_model(&a.doc, &lay, true, true, true).unwrap();
        assert_eq!(dropped, 100);
        assert!(m.workbook.styles.cell_xfs.len() <= MAX_EXPORT_STYLES + 2);
        eprintln!("display model {display:?}, export model {:?} for {n} distinct styles", t1.elapsed());
        // one style on many cells is one style in the file
        let mut b = SheetDoc::create("S").unwrap();
        let t2 = b.tabs()[0].id.clone();
        b.ensure_size(&t2, 5000, 2).unwrap();
        b.format_range(&t2, 0, 0, 4999, 0, "set:bg:#ffcc00").unwrap();
        b.ensure_layout();
        let lay = b.layout.as_ref().unwrap().1.clone();
        let (m, dropped) = build_model(&b.doc, &lay, true, true, true).unwrap();
        assert_eq!((dropped, m.workbook.styles.cell_xfs.len()), (0, 2));
    }

    #[test]
    fn a_tab_with_no_rows_or_columns_survives_every_command() {
        let (mut a, mut b, tab) = pair();
        a.delete_lines(&tab, Axis::Row, 0, 500).unwrap();
        b.delete_lines(&tab, Axis::Row, 500, 500).unwrap();
        exchange(&mut a, &mut b);
        assert_eq!(a.tab_size(&tab).unwrap().rows, 0);
        a.delete_lines(&tab, Axis::Col, 0, 13).unwrap();
        b.delete_lines(&tab, Axis::Col, 13, 13).unwrap();
        exchange(&mut a, &mut b);
        assert_eq!(a.tab_size(&tab).unwrap().cols, 0);
        for s in [&mut a, &mut b] {
            s.format_range(&tab, 0, 0, 0, 0, "bd:all:thin:#000000").unwrap();
            s.format_range(&tab, 0, 0, 3, 3, "toggle:b").unwrap();
            s.format_range(&tab, 0, 0, 3, 3, "set:bg:#ffcc00").unwrap();
            s.format_range(&tab, 0, 0, 3, 3, "clear").unwrap();
            s.merge(&tab, 0, 0, 1, 1, "all").unwrap();
            s.merge(&tab, 0, 0, 1, 1, "unmerge").unwrap();
            let j = s.copy_format(&tab, 0, 0, 0, 0).unwrap();
            let _ = s.paste_format(&tab, 0, 0, 0, 0, &j);
            let _ = s.paste_format(&tab, 0, 0, 0, 0, "{\"cells\":[[{\"b\":\"1\"}]]}");
            s.set_freeze(&tab, 1, 1).unwrap();
            s.set_hidden(&tab, Axis::Row, 0, 1, true).unwrap();
            s.clear_range(&tab, 0, 0, 5, 5).unwrap();
            let _ = s.view(&tab, 0, 5, 0, 5).unwrap();
            let _ = s.copy_text(&tab, 0, 0, 2, 2).unwrap();
            let z = s.tab_size(&tab).unwrap();
            assert_eq!((z.rows, z.cols, z.fr, z.fc), (0, 0, 0, 0));
        }
        // typing grows the tab again
        a.set_cell(&tab, 0, 0, "back").unwrap();
        assert_eq!(val(&mut a, &tab, 0, 0), "back");
    }

    #[cfg(feature = "xlsx")]
    #[test]
    fn xlsx_blank_formatted_cells_out_of_bounds_do_not_abort_the_import() {
        // a fill on a blank cell far down and far right (a whole formatted row or column in Excel)
        let (mut s, t) = xl::import(r#"<sheetData><row r="1"><c r="A1"><v>7</v></c><c r="XFD1" s="1"/></row><row r="1048576"><c r="A1048576" s="1"/></row></sheetData>"#);
        assert_eq!(val(&mut s, &t, 0, 0), "7");
        // a value there is still refused
        let mut s = SheetDoc::create("First").unwrap();
        let bad = xl::mini(r#"<sheetData><row r="200000"><c r="A200000"><v>1</v></c></row></sheetData>"#, xl::STYLES);
        assert!(s.import_xlsx(&bad, "x").is_err());
    }

    #[test]
    fn huge_merge_and_copy_ranges_are_refused_quickly() {
        let mut s = SheetDoc::create("S").unwrap();
        let tab = s.tabs()[0].id.clone();
        s.ensure_size(&tab, 100_000, 702).unwrap();
        let t0 = std::time::Instant::now();
        let e = s.merge(&tab, 0, 0, 99_999, 701, "all").unwrap_err();
        assert!(e.0.contains("too large"), "{}", e.0);
        assert!(s.merge(&tab, 0, 0, 99_999, 701, "h").is_err());
        assert!(s.copy_text(&tab, 0, 0, 99_999, 701).unwrap_err().0.contains("too large"));
        assert!(s.format_range(&tab, 0, 0, 99_999, 701, "toggle:b").is_err());
        assert!(t0.elapsed().as_secs() < 5, "took {:?}", t0.elapsed());
        // a normal range still works
        s.merge(&tab, 0, 0, 9, 3, "all").unwrap();
        assert_eq!(s.copy_text(&tab, 0, 0, 1, 1).unwrap().lines().count(), 2);
    }

    #[cfg(feature = "xlsx")]
    #[test]
    fn xlsx_without_the_style_sections_is_refused_not_a_panic() {
        let sheet = r#"<sheetData><row r="1"><c r="A1"><v>1</v></c></row></sheetData>"#;
        for gone in ["cellStyles", "cellXfs", "fonts"] {
            let styles = xl::STYLES.replace(&format!("<{gone}"), &format!("<x{gone}")).replace(&format!("</{gone}>"), &format!("</x{gone}>"));
            let mut s = SheetDoc::create("First").unwrap();
            let e = s.import_xlsx(&xl::mini(sheet, &styles), "x").unwrap_err();
            assert!(e.0.contains(gone), "{}", e.0);
        }
        // the section hidden inside a comment or a CDATA is not a section; a prefixed one is
        assert_eq!(styles_missing(&xl::STYLES.replace("<cellStyles", "<!--<cellStyles").replace("</cellStyles>", "</cellStyles>-->")), Some("cellStyles"));
        assert_eq!(styles_missing(xl::STYLES), None);
        assert_eq!(styles_missing(&xl::STYLES.replace("<cellStyles", "<x:cellStyles").replace("</cellStyles>", "</x:cellStyles>")), None);
        // and an ordinary file is unaffected
        let mut s = SheetDoc::create("First").unwrap();
        assert!(s.import_xlsx(&xl::mini(sheet, xl::STYLES), "x").is_ok());
    }

    #[test]
    fn a_sheet_hidden_everywhere_still_shows_and_unhide_all_works() {
        let mut a = SheetDoc::create("S").unwrap();
        let tab = a.tabs()[0].id.clone();
        peer_lp(&mut a, &tab, |h, t| {
            for id in t.rows.iter().chain(t.cols.iter()) {
                h.lp.insert(&format!("hr.{id}"), true).unwrap();
                h.lp.insert(&format!("hc.{id}"), true).unwrap();
            }
        });
        let z = a.tab_size(&tab).unwrap();
        assert!(z.hr.is_empty() && z.hc.is_empty(), "a tab with every line hidden shows all of them");
        // two devices hid different halves; one hides one more row: still at least one row stays visible
        a.set_hidden(&tab, Axis::Row, 0, 1000, false).unwrap();
        a.set_hidden(&tab, Axis::Col, 0, 26, false).unwrap();
        a.set_hidden(&tab, Axis::Row, 2, 3, true).unwrap();
        assert_eq!(a.tab_size(&tab).unwrap().hr, vec![2, 3, 4]);
        a.set_hidden(&tab, Axis::Row, 0, 1000, false).unwrap();
        assert!(a.tab_size(&tab).unwrap().hr.is_empty());
    }

    #[test]
    fn csv_export_gives_raw_values_without_number_formats() {
        let mut a = SheetDoc::create("S").unwrap();
        let tab = a.tabs()[0].id.clone();
        for (r, nf) in ["num:date", "num:cur", "num:pct", "num:time"].iter().enumerate() {
            a.set_cell(&tab, r, 0, "45000.5").unwrap();
            a.format_range(&tab, r, 0, r, 0, nf).unwrap();
        }
        assert_eq!(a.export_csv(&tab).unwrap().lines().collect::<Vec<_>>(), vec!["45000.5"; 4]);
    }
}
