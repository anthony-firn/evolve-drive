//! Spreadsheet documents. One sheet is one Loro document; IronCalc evaluates a model built from it.
//!
//! Layout of the document (see docs/DESIGN.md, "Phase 2"):
//! - `tabs`: movable list of tab ids (the order of the tabs);
//! - `t`: map tab id -> map `{name, rows, cols, cells, fmt, colw}` where `rows` and `cols` are movable
//!   lists of stable ids (their order is the order on screen), `cells` maps `"<row id>.<col id>"` to the
//!   user's input text, `fmt` maps the same key to a small format string and `colw` maps a column id to a width.
//!
//! A formula is stored with its references as ids, `⟦row:col⟧` (or `⟦tab!row:col⟧`, flags `:R` and `:C`
//! for `$` rows and columns), and shown and evaluated as A1 text built from the current order.

use crate::csv;
use crate::crypto::random;
use crate::error::{err, Error, Result};
use ironcalc_base::cell::CellValue;
use ironcalc_base::types::CellType;
use ironcalc_base::Model;
use loro::{
    CounterSpan, Container, ExportMode, IdSpan, LoroDoc, LoroMap, LoroMovableList, LoroValue, UndoManager, ValueOrContainer,
    VersionVector,
};
use serde::Serialize;
use std::collections::{HashMap, HashSet};

pub const DEFAULT_ROWS: usize = 1000;
pub const DEFAULT_COLS: usize = 26;
pub const MAX_ROWS: usize = 100_000;
pub const MAX_COLS: usize = 702;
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

fn group_digits(int: &str) -> String {
    let mut out = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Number formats: `num` (1,234.50), `int` (1,235), `pct` (12.50%), `cur` ($1,234.50), `sci` (1.23E+3).
pub fn fmt_number(n: f64, code: &str) -> Option<String> {
    let (dec, scale) = match code {
        "num" | "cur" => (2, 1.0),
        "int" => (0, 1.0),
        "pct" => (2, 100.0),
        "sci" => {
            return Some(format!("{:.2E}", n).replace("E", "E+").replace("E+-", "E-"));
        }
        _ => return None,
    };
    if !n.is_finite() {
        return None;
    }
    let p = 10f64.powi(dec as i32);
    let s = format!("{:.*}", dec, ((n * scale).abs() * p).round() / p);
    let (int, frac) = s.split_once('.').map(|(a, b)| (a.to_string(), format!(".{b}"))).unwrap_or((s.clone(), String::new()));
    let neg = n * scale < 0.0 && s.chars().any(|c| c.is_ascii_digit() && c != '0');
    let body = format!("{}{}", group_digits(&int), frac);
    Some(match code {
        "cur" => format!("{}${body}", if neg { "-" } else { "" }),
        "pct" => format!("{}{body}%", if neg { "-" } else { "" }),
        _ => format!("{}{body}", if neg { "-" } else { "" }),
    })
}

fn fmt_tokens(f: &str) -> Vec<&str> {
    f.split_whitespace().collect()
}
fn fmt_code(f: &str) -> &str {
    fmt_tokens(f).into_iter().find_map(|t| t.strip_prefix("f:")).unwrap_or("")
}
fn fmt_join(mut t: Vec<String>) -> String {
    t.sort();
    t.dedup();
    t.join(" ")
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
    fmt: LoroMap,
    colw: LoroMap,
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
        name: m,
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

fn build_model(doc: &LoroDoc, lay: &Layouts) -> Result<Model<'static>> {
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
    }
    model.evaluate();
    Ok(model)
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
}

impl SheetDoc {
    fn new_inner(doc: LoroDoc) -> SheetDoc {
        let mut undo = UndoManager::new(&doc);
        undo.set_merge_interval(0);
        undo.set_max_undo_steps(200);
        SheetDoc { doc, undo, acked: 0, inflight: 0, layout: None, calc: None, changed: false }
    }

    /// A document that has not received its contents yet (an update from another device will fill it).
    pub fn empty() -> SheetDoc {
        SheetDoc::new_inner(LoroDoc::new())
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
            let m = build_model(&self.doc, &self.layout.as_ref().unwrap().1)?;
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
    pub fn has_unsent(&self) -> bool {
        let peer = self.doc.peer_id();
        self.doc.oplog_vv().get(&peer).copied().unwrap_or(0) > self.acked
    }
    pub fn import(&mut self, bytes: &[u8]) -> Result<()> {
        let before = self.vv();
        self.doc.import(bytes)?;
        if self.vv() != before {
            self.changed = true;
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
        Ok(self.undo.undo()?)
    }
    pub fn redo(&mut self) -> Result<bool> {
        self.doc.commit();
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
        let h = tab_handles(&self.doc, tab)?;
        let lay = self.lay();
        let t = &lay.tabs[ix];
        let widths = t
            .cols
            .iter()
            .map(|c| match h.colw.get(c) {
                Some(ValueOrContainer::Value(LoroValue::Double(w))) => w,
                _ => 100.0,
            })
            .collect();
        Ok(TabSize { rows: t.rows.len(), cols: t.cols.len(), widths })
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
        let h = tab_handles(&self.doc, tab)?;
        let lay = &self.layout.as_ref().unwrap().1;
        let model = &self.calc.as_ref().unwrap().1;
        let t = &lay.tabs[ix];
        let mut out = Vec::new();
        for r in r0..r1.min(t.rows.len()) {
            let mut line = Vec::new();
            for c in c0..c1.min(t.cols.len()) {
                let key = format!("{}.{}", t.rows[r], t.cols[c]);
                let raw = vstr(h.cells.get(&key)).unwrap_or_default();
                let f = vstr(h.fmt.get(&key)).unwrap_or_default();
                let i = if raw.starts_with('=') { id_to_a1(&raw, tab, lay) } else { raw.clone() };
                let (d, k) = if raw.is_empty() { (String::new(), ' ') } else { display(model, ix as u32, r as i32 + 1, c as i32 + 1, fmt_code(&f)) };
                line.push(CellView { d, i, f, k });
            }
            out.push(line);
        }
        Ok(out)
    }

    /// Used extent (rows, cols) of a tab: one past the last cell with content.
    fn used(&mut self, tab: &str) -> Result<(usize, usize)> {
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
        self.ensure_model()?;
        let ix = self.tab_ix(tab)?;
        let model = &self.calc.as_ref().unwrap().1;
        let mut rows = Vec::with_capacity(nr);
        for r in 0..nr {
            rows.push((0..nc).map(|c| csv::neutralize(&model.get_formatted_cell_value(ix as u32, r as i32 + 1, c as i32 + 1).unwrap_or_default())).collect());
        }
        Ok(csv::write(&rows, ','))
    }

    /// The inputs (A1 form) of a range as TSV, for the clipboard.
    pub fn copy_text(&mut self, tab: &str, r0: usize, c0: usize, r1: usize, c1: usize) -> Result<String> {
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
        let width = data.iter().map(|r| r.len()).max().unwrap_or(0);
        if data.is_empty() || width == 0 {
            return Ok(());
        }
        self.tab_ix(tab)?;
        let fresh = self.model_is_fresh();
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
        self.commit_same_layout();
        if fresh && small {
            let vv = self.vv();
            if let Some((cv, model)) = self.calc.as_mut() {
                for (r, c, input) in model_edits {
                    let _ = model.set_user_input(ix as u32, r as i32 + 1, c as i32 + 1, input);
                }
                model.evaluate();
                *cv = vv;
            }
        }
        Ok(())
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
        if (r1 + 1 - r0) * (c1 + 1 - c0) <= 20_000 {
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

    /// `op`: `toggle:b`, `toggle:i`, `num:<code>` (empty code = general), `clear`.
    pub fn format_range(&mut self, tab: &str, r0: usize, c0: usize, r1: usize, c1: usize, op: &str) -> Result<()> {
        let (h, keys) = self.keys_in(tab, r0, c0, r1, c1, &["cells", "fmt"])?;
        let current = |k: &str| vstr(h.fmt.get(k)).unwrap_or_default();
        let first = current(keys.first().map(|s| s.as_str()).unwrap_or(""));
        for k in &keys {
            let mut tokens: Vec<String> = fmt_tokens(&current(k)).into_iter().map(String::from).collect();
            if let Some(flag) = op.strip_prefix("toggle:") {
                if !matches!(flag, "b" | "i") {
                    return err("unknown format");
                }
                let on = !fmt_tokens(&first).contains(&flag);
                tokens.retain(|t| t != flag);
                if on {
                    tokens.push(flag.to_string());
                }
            } else if let Some(code) = op.strip_prefix("num:") {
                if !matches!(code, "" | "num" | "int" | "pct" | "cur" | "sci") {
                    return err("unknown number format");
                }
                tokens.retain(|t| !t.starts_with("f:"));
                if !code.is_empty() {
                    tokens.push(format!("f:{code}"));
                }
            } else if op == "clear" {
                tokens.clear();
            } else {
                return err("unknown format operation");
            }
            let s = fmt_join(tokens);
            if s.is_empty() {
                if h.fmt.get(k).is_some() {
                    h.fmt.delete(k)?;
                }
            } else if current(k) != s {
                h.fmt.insert(k, s.as_str())?;
            }
        }
        self.commit_same_layout();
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
    /// The whole spreadsheet as an .xlsx file (values and formulas; the formats of this app are not written).
    pub fn export_xlsx(&mut self) -> Result<Vec<u8>> {
        let model = self.model_for_export()?;
        let out = ironcalc::export::save_xlsx_to_writer(model, std::io::Cursor::new(Vec::new())).map_err(|e| Error(format!("xlsx: {e}")))?;
        Ok(out.into_inner())
    }

    /// Imports every sheet of an .xlsx file as a new tab. Returns the new tab ids.
    pub fn import_xlsx(&mut self, bytes: &[u8], base_name: &str) -> Result<Vec<String>> {
        check_xlsx_zip(bytes)?;
        let wb = ironcalc::import::load_from_xlsx_bytes(bytes, base_name, "en", "UTC").map_err(|e| Error(format!("xlsx: {e}")))?;
        let model = Model::from_workbook(wb, "en").map_err(Error)?;
        let props = model.get_worksheets_properties();
        let mut grids: Vec<Vec<Vec<String>>> = vec![Vec::new(); props.len()];
        for c in model.get_all_cells() {
            let (si, r, col) = (c.index as usize, c.row, c.column);
            let text = match model.get_cell_formula(c.index, r, col).map_err(Error)? {
                Some(f) => f,
                None => match model.get_cell_value_by_index(c.index, r, col).map_err(Error)? {
                    CellValue::None => continue,
                    CellValue::String(s) => s,
                    CellValue::Number(n) => format!("{n}"),
                    CellValue::Boolean(b) => (if b { "TRUE" } else { "FALSE" }).into(),
                },
            };
            let (r, col) = ((r - 1) as usize, (col - 1) as usize);
            if r >= MAX_ROWS || col >= MAX_COLS {
                return err("that spreadsheet is larger than 100,000 rows or 702 columns");
            }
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
        for (id, g) in ids.iter().zip(&grids) {
            if !g.is_empty() {
                self.set_cells(id, 0, 0, g)?;
            }
        }
        Ok(ids)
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

fn display(model: &Model<'static>, si: u32, r: i32, c: i32, code: &str) -> (String, char) {
    match model.get_cell_value_by_index(si, r, c) {
        Ok(CellValue::None) => (String::new(), ' '),
        Ok(CellValue::Number(n)) => match fmt_number(n, code) {
            Some(s) => (s, 'n'),
            None => (model.get_formatted_cell_value(si, r, c).unwrap_or_default(), 'n'),
        },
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
}
