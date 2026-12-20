//! Conditional formatting. A tab's rules live in its layout map, `cf.<id>`, as JSON (see `Rule`). A rule's range is
//! stored by the ids of its corner row and column, so it follows inserted, moved and deleted lines like a merged area,
//! and a custom formula is stored in id form like a cell's formula (its references are relative to the range's top
//! left cell, as in other spreadsheets).
//!
//! The rules are handed to IronCalc when the model is built, and IronCalc evaluates them together with the values
//! (ironcalc_base `evaluate_conditional_formatting`), so they follow every recalculation. `view` only reads the result
//! of the cells it returns. A cell's own formats are never changed: copy, paste and export of formats see the cell's
//! own. The first rule in the panel's order that matches a cell decides its format; a colour scale sets only the fill.
//!
//! Rules come from other devices too, so each is parsed and checked like every other value: at most `MAX_RULE_BYTES`
//! of JSON, a kind from `KINDS`, colours exactly `#rrggbb`, at most `MAX_RULES` per tab, and at most
//! `MAX_RULE_CELLS` cells evaluated per tab (rules past that are left out and marked `off`). Older documents have no
//! `cf.` keys and open unchanged; older versions of the app ignore them.

use super::clip::iso_days;
use super::*;
use ironcalc_base::cf_types::{CfRuleInput, ColorScaleThreshold, Cfvo, TextOperator, ValueOperator};
use ironcalc_base::types::{Color, Dxf, DxfFont, Fill};
use serde::Deserialize;

pub const MAX_RULES: usize = 100;
/// Most cells of a tab that rules are evaluated on (the sum of their ranges).
pub const MAX_RULE_CELLS: usize = 200_000;
pub const MAX_RULE_BYTES: usize = 4096;
const MAX_ARG_CHARS: usize = 1000;

/// One stored rule. `o` orders the rules (smallest first), `rg` is `<row id>.<col id>.<row id>.<col id>`, `k` the kind:
/// `em` is empty, `ne` is not empty, text `tc` contains, `tb` starts with, `te` ends with, `tq` is exactly, number
/// `gt` greater than, `lt` less than, `bt` between, `eq` equal to, date `db` before, `da` after (ISO dates), `fx`
/// custom formula, `cs` colour scale. `a` and `b` are the condition's values (a custom formula in id form), then the
/// format: text colour, fill, bold, italic, strikethrough, or the 2 or 3 colours of a colour scale (lowest, [middle,]
/// highest).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Rule {
    pub o: f64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub rg: String,
    pub k: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub a: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub b: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub fb: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub fi: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub st: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cs: Vec<String>,
}

fn id_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}
fn exact_color(c: &str) -> bool {
    fmt::color(c).as_deref() == Some(c)
}
fn number(s: &str) -> Option<f64> {
    s.trim().parse::<f64>().ok().filter(|n| n.is_finite())
}

/// The corner ids of a stored range.
pub(super) fn corners(rg: &str) -> Option<[String; 4]> {
    let p: Vec<&str> = rg.split('.').collect();
    (p.len() == 4 && p.iter().all(|x| id_ok(x))).then(|| [p[0].into(), p[1].into(), p[2].into(), p[3].into()])
}

impl Rule {
    /// A rule read from the document (`None` if it is not exactly what this app writes).
    pub(super) fn parse(id: &str, json: &str) -> Option<Rule> {
        if !id_ok(id) || json.len() > MAX_RULE_BYTES {
            return None;
        }
        let r: Rule = serde_json::from_str(json).ok()?;
        r.ok().then_some(r)
    }
    pub(super) fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
    fn ok(&self) -> bool {
        let args = match self.k.as_str() {
            "em" | "ne" => true,
            "tc" | "tb" | "te" | "tq" => !self.a.is_empty(),
            "gt" | "lt" | "eq" => number(&self.a).is_some(),
            "bt" => number(&self.a).is_some() && number(&self.b).is_some(),
            "db" | "da" => iso_days(&self.a).is_some(),
            "fx" => self.a.starts_with('=') && self.a.len() > 1,
            "cs" => (2..=3).contains(&self.cs.len()) && self.cs.iter().all(|c| exact_color(c)),
            _ => false,
        };
        args && self.o.is_finite()
            && self.a.chars().count() <= MAX_ARG_CHARS
            && self.b.chars().count() <= MAX_ARG_CHARS
            && self.fc.as_deref().is_none_or(exact_color)
            && self.bg.as_deref().is_none_or(exact_color)
            && corners(&self.rg).is_some()
    }
}

/// Sorts rules into their order (ties by id, the same on every device) and keeps the first `MAX_RULES`.
pub(super) fn order(rules: &mut Vec<(String, Rule)>) {
    rules.sort_by(|a, b| a.1.o.total_cmp(&b.1.o).then_with(|| a.0.cmp(&b.0)));
    rules.truncate(MAX_RULES);
}

/// The range of a rule as positions `(r0, c0, r1, c1)`, if its corners still exist.
fn area(r: &Rule, t: &TabLayout) -> Option<(usize, usize, usize, usize)> {
    let c = corners(&r.rg)?;
    let (a, b) = (*t.row_ix.get(&c[0])?, *t.row_ix.get(&c[2])?);
    let (x, y) = (*t.col_ix.get(&c[1])?, *t.col_ix.get(&c[3])?);
    Some((a.min(b), x.min(y), a.max(b), x.max(y)))
}

/// The rules that are evaluated, in order: those whose range exists, while the cells they cover stay within
/// `MAX_RULE_CELLS`.
pub(super) fn active<'a>(f: &'a TabFmt, t: &TabLayout) -> Vec<(&'a String, &'a Rule, (usize, usize, usize, usize))> {
    let mut used = 0usize;
    let mut out = Vec::new();
    for (id, r) in &f.cf {
        let Some(a) = area(r, t) else { continue };
        let n = (a.2 - a.0 + 1).saturating_mul(a.3 - a.1 + 1);
        if used.saturating_add(n) > MAX_RULE_CELLS {
            continue;
        }
        used += n;
        out.push((id, r, a));
    }
    out
}

/// The rules whose range is all inside `from` (r0, c0, r1, c1), moved so that block's top left is `to`: (layout key,
/// the rule with its new range) for `move_block`.
pub(super) fn moved(f: &TabFmt, t: &TabLayout, from: (usize, usize, usize, usize), to: (usize, usize)) -> Vec<(String, Rule)> {
    let (r0, c0, r1, c1) = from;
    f.cf.iter()
        .filter_map(|(id, r)| {
            let a = area(r, t)?;
            if a.0 < r0 || a.2 > r1 || a.1 < c0 || a.3 > c1 {
                return None;
            }
            let row = |x: usize| t.rows.get(x - r0 + to.0);
            let col = |x: usize| t.cols.get(x - c0 + to.1);
            let rg = format!("{}.{}.{}.{}", row(a.0)?, col(a.1)?, row(a.2)?, col(a.3)?);
            Some((format!("cf.{id}"), Rule { rg, ..r.clone() }))
        })
        .collect()
}

fn a1_range(a: (usize, usize, usize, usize)) -> String {
    let one = |r: usize, c: usize| format!("{}{}", col_name(c), r + 1);
    if (a.0, a.1) == (a.2, a.3) {
        one(a.0, a.1)
    } else {
        format!("{}:{}", one(a.0, a.1), one(a.2, a.3))
    }
}

/// "B2" or "B2:D9" (`$` allowed) as positions.
fn parse_a1_range(s: &str) -> Option<(usize, usize, usize, usize)> {
    let s = s.trim().to_ascii_uppercase();
    let (x, y) = s.split_once(':').unwrap_or((&s, &s));
    let (r0, c0, ..) = parse_ref(x.trim())?;
    let (r1, c1, ..) = parse_ref(y.trim())?;
    (r0.max(r1) < MAX_ROWS && c0.max(c1) < MAX_COLS).then(|| (r0.min(r1), c0.min(c1), r0.max(r1), c0.max(c1)))
}

/// The Excel serial number of an ISO date (days since 1899-12-30).
fn serial(iso: &str) -> Option<f64> {
    Some((iso_days(iso)? - super::clip::days_from_civil(1899, 12, 30)) as f64)
}

fn dxf(r: &Rule) -> Dxf {
    let rgb = |c: &Option<String>| c.as_ref().map(|c| Color::Rgb(c.clone())).unwrap_or_default();
    Dxf {
        font: Some(DxfFont { color: rgb(&r.fc), b: r.fb.then_some(true), i: r.fi.then_some(true), strike: r.st.then_some(true), ..Default::default() }),
        fill: r.bg.as_ref().map(|c| Fill { color: Color::Rgb(c.clone()) }),
        ..Default::default()
    }
}

/// A rule as IronCalc's input. Every rule stops the ones after it (`stop_if_true`); see `add_to_model` for the order.
fn to_input(r: &Rule, tab: &str, lay: &Layouts) -> Option<CfRuleInput> {
    let (format, stop_if_true) = (dxf(r), true);
    let text = |operator| CfRuleInput::Text { operator, value: r.a.clone(), format: dxf(r), stop_if_true };
    let cell_is = |operator, formula: String, formula2: Option<String>| CfRuleInput::CellIs { operator, formula, formula2, format: dxf(r), stop_if_true };
    let num = |s: &str| number(s).map(|n| format!("{n}"));
    Some(match r.k.as_str() {
        "em" => CfRuleInput::Blanks { format, stop_if_true },
        "ne" => CfRuleInput::NotBlanks { format, stop_if_true },
        "tc" => text(TextOperator::Contains),
        "tb" => text(TextOperator::BeginsWith),
        "te" => text(TextOperator::EndsWith),
        "tq" => text(TextOperator::Equals),
        "gt" => cell_is(ValueOperator::GreaterThan, num(&r.a)?, None),
        "lt" => cell_is(ValueOperator::LessThan, num(&r.a)?, None),
        "eq" => cell_is(ValueOperator::Equal, num(&r.a)?, None),
        "bt" => cell_is(ValueOperator::Between, num(&r.a)?, Some(num(&r.b)?)),
        "db" => cell_is(ValueOperator::LessThan, format!("{}", serial(&r.a)?), None),
        "da" => cell_is(ValueOperator::GreaterThan, format!("{}", serial(&r.a)?), None),
        "fx" => CfRuleInput::Formula { formula: id_to_a1(&r.a, tab, lay), format, stop_if_true },
        "cs" => {
            let stop = |cfvo, c: &String| ColorScaleThreshold { cfvo, color: Color::Rgb(c.clone()) };
            let mut thresholds = vec![stop(Cfvo::Min, &r.cs[0])];
            if r.cs.len() == 3 {
                thresholds.push(stop(Cfvo::Percentile(50.0), &r.cs[1]));
            }
            thresholds.push(stop(Cfvo::Max, r.cs.last()?));
            CfRuleInput::ColorScale { thresholds }
        }
        _ => return None,
    })
}

/// Gives a tab's active rules to the model. IronCalc evaluates rules from the lowest priority number up and a rule
/// with `stop_if_true` replaces what came before, so the last one evaluated wins: the rules are added last first,
/// which gives the first rule the highest number.
pub(super) fn add_to_model(model: &mut Model<'static>, si: u32, f: &TabFmt, t: &TabLayout, lay: &Layouts) {
    for (_, r, a) in active(f, t).into_iter().rev() {
        if let Some(input) = to_input(r, &t.id, lay) {
            let _ = model.add_conditional_formatting(si, &a1_range(a), input);
        }
    }
}

/// Evaluates the rules after the values (nothing to do in a sheet without rules).
pub(super) fn evaluate(model: &mut Model<'static>) {
    if model.workbook.worksheets.iter().any(|w| !w.conditional_formatting.is_empty()) {
        model.evaluate_conditional_formatting();
    }
}

/// What conditional formatting adds to a cell: only what differs from the cell's own look in the model.
#[derive(Serialize, Debug, Clone, PartialEq, Default)]
pub struct CfView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub b: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub i: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<bool>,
}

pub(super) fn overlay(model: &Model<'static>, si: u32, r: i32, c: i32) -> Option<CfView> {
    let ext = model.get_extended_style_for_cell(si, r, c).ok()?;
    let base = model.get_style_for_cell(si, r, c).ok()?;
    let (e, b) = (&ext.style, &base);
    if e == b {
        return None;
    }
    let rgb = |x: &Color, y: &Color| match x {
        Color::Rgb(s) if x != y => fmt::color(s),
        _ => None,
    };
    let v = CfView {
        fc: rgb(&e.font.color, &b.font.color),
        bg: rgb(&e.fill.color, &b.fill.color),
        b: (e.font.b && !b.font.b).then_some(true),
        i: (e.font.i && !b.font.i).then_some(true),
        x: (e.font.strike && !b.font.strike).then_some(true),
    };
    (v != CfView::default()).then_some(v)
}

/// A rule as the page shows it: its range and a custom formula in A1 form; `off` if it is past `MAX_RULE_CELLS`.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct RuleView {
    pub id: String,
    pub range: String,
    #[serde(flatten)]
    pub rule: Rule,
    pub off: bool,
}

/// A rule as the page sends it (`id` empty for a new one).
#[derive(Deserialize, Default)]
#[serde(default)]
struct RuleIn {
    id: String,
    range: String,
    k: String,
    a: String,
    b: String,
    fc: Option<String>,
    bg: Option<String>,
    fb: bool,
    fi: bool,
    st: bool,
    cs: Vec<String>,
}

/// A custom formula IronCalc can read (other tabs need not exist here).
fn check_formula(f: &str) -> Result<()> {
    let mut m = Model::new_empty("check", "en", "UTC", "en").map_err(Error)?;
    m.add_conditional_formatting(0, "A1", CfRuleInput::Formula { formula: f.to_string(), format: Dxf::default(), stop_if_true: true })
        .map(|_| ())
        .map_err(|_| Error("that formula is not valid".into()))
}

impl SheetDoc {
    /// The conditional formatting rules of a tab, in order (rules whose range was deleted are left out).
    pub fn cond_rules(&mut self, tab: &str) -> Result<Vec<RuleView>> {
        let ix = self.tab_ix(tab)?;
        self.ensure_fmt(tab)?;
        let lay = &self.layout.as_ref().unwrap().1;
        let (t, f) = (&lay.tabs[ix], &self.fmts[tab].1);
        let on: HashSet<&String> = active(f, t).into_iter().map(|x| x.0).collect();
        Ok(f.cf
            .iter()
            .filter_map(|(id, r)| {
                let a = area(r, t)?;
                let rule = Rule { a: if r.k == "fx" { id_to_a1(&r.a, tab, lay) } else { r.a.clone() }, rg: String::new(), ..r.clone() };
                Some(RuleView { id: id.clone(), range: a1_range(a), rule, off: !on.contains(id) })
            })
            .collect())
    }

    /// Adds a rule (`id` empty; it goes last) or replaces one. Returns its id. One undo step.
    pub fn cond_set(&mut self, tab: &str, json: &str) -> Result<String> {
        if json.len() > MAX_RULE_BYTES * 2 {
            return err("that rule is too long");
        }
        let x: RuleIn = serde_json::from_str(json).map_err(|_| Error("that rule is not valid".into()))?;
        let (r0, c0, r1, c1) = parse_a1_range(&x.range).ok_or_else(|| Error("enter the range as A1 or A1:B20".into()))?;
        // the range is cut to the sheet as it is (a rule never adds rows or columns)
        let (rows, cols) = {
            let ix = self.tab_ix(tab)?;
            let t = &self.lay().tabs[ix];
            (t.rows.len(), t.cols.len())
        };
        if r0 >= rows || c0 >= cols {
            return err("that range is outside the sheet");
        }
        let (r1, c1) = (r1.min(rows - 1), c1.min(cols - 1));
        if (r1 - r0 + 1).saturating_mul(c1 - c0 + 1) > MAX_RULE_CELLS {
            return err("a rule can cover at most 200,000 cells");
        }
        let formula = if x.k == "fx" {
            let f = x.a.trim();
            let f = if f.starts_with('=') { f.to_string() } else { format!("={f}") };
            check_formula(&f)?;
            Some(f)
        } else {
            None
        };
        let color = |c: Option<String>| -> Result<Option<String>> {
            match c.as_deref().map(str::trim) {
                None | Some("") => Ok(None),
                Some(c) => fmt::color(c).map(Some).ok_or_else(|| Error("colours are written #rrggbb".into())),
            }
        };
        let (fc, bg) = (color(x.fc)?, color(x.bg)?);
        let cs = x.cs.iter().map(|c| fmt::color(c.trim())).collect::<Option<Vec<_>>>().ok_or_else(|| Error("colours are written #rrggbb".into()))?;
        let ix = self.tab_ix(tab)?;
        self.ensure_fmt(tab)?;
        let (id, json) = {
            let lay = &self.layout.as_ref().unwrap().1;
            let (t, f) = (&lay.tabs[ix], &self.fmts[tab].1);
            let o = if x.id.is_empty() {
                if f.cf.len() >= MAX_RULES {
                    return err("a tab can have at most 100 rules");
                }
                f.cf.iter().map(|r| r.1.o).fold(0.0, f64::max) + 1.0
            } else {
                f.cf.iter().find(|r| r.0 == x.id).map(|r| r.1.o).ok_or_else(|| Error("that rule no longer exists".into()))?
            };
            let a = match &formula {
                Some(f) => a1_to_stored(f, tab, lay),
                None => x.a.trim().to_string(),
            };
            let rg = format!("{}.{}.{}.{}", t.rows[r0], t.cols[c0], t.rows[r1], t.cols[c1]);
            let rule = Rule { o, rg, k: x.k, a, b: x.b.trim().to_string(), fc, bg, fb: x.fb, fi: x.fi, st: x.st, cs };
            let json = rule.to_json();
            if !rule.ok() || json.len() > MAX_RULE_BYTES {
                return err("that rule is not complete: check its condition, values and colours");
            }
            (if x.id.is_empty() { new_id() } else { x.id }, json)
        };
        tab_handles(&self.doc, tab)?.lp.insert(&format!("cf.{id}"), json.as_str())?;
        self.commit_same_layout();
        self.gen += 1;
        Ok(id)
    }

    pub fn cond_delete(&mut self, tab: &str, id: &str) -> Result<()> {
        let h = tab_handles(&self.doc, tab)?;
        let key = format!("cf.{id}");
        if h.lp.get(&key).is_some() {
            h.lp.delete(&key)?;
            self.commit_same_layout();
            self.gen += 1;
        }
        Ok(())
    }

    /// Moves a rule one place up (earlier, so it wins over more) or down. One undo step.
    pub fn cond_move(&mut self, tab: &str, id: &str, up: bool) -> Result<()> {
        self.tab_ix(tab)?;
        self.ensure_fmt(tab)?;
        let list = self.fmts[tab].1.cf.clone();
        let Some(i) = list.iter().position(|r| r.0 == id) else { return err("that rule no longer exists") };
        let j = if up { i.checked_sub(1) } else { (i + 1 < list.len()).then_some(i + 1) };
        let Some(j) = j else { return Ok(()) };
        let (mut a, mut b) = (list[i].1.clone(), list[j].1.clone());
        std::mem::swap(&mut a.o, &mut b.o);
        if a.o == b.o {
            a.o += if up { -0.5 } else { 0.5 };
        }
        let h = tab_handles(&self.doc, tab)?;
        h.lp.insert(&format!("cf.{}", list[i].0), a.to_json().as_str())?;
        h.lp.insert(&format!("cf.{}", list[j].0), b.to_json().as_str())?;
        self.commit_same_layout();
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
    fn cf(s: &mut SheetDoc, tab: &str, r: usize, c: usize) -> Option<CfView> {
        s.view(tab, r, r + 1, c, c + 1).unwrap()[0][0].cf.clone()
    }
    fn bg(s: &mut SheetDoc, tab: &str, r: usize, c: usize) -> Option<String> {
        cf(s, tab, r, c).and_then(|v| v.bg)
    }
    fn rule(s: &mut SheetDoc, tab: &str, json: serde_json::Value) -> String {
        s.cond_set(tab, &json.to_string()).unwrap()
    }

    #[test]
    fn a_number_rule_colours_matching_cells_without_touching_their_formats() {
        let (mut s, tab) = sheet();
        for (r, v) in ["3", "7", "10", "x"].iter().enumerate() {
            s.set_cell(&tab, r, 0, v).unwrap();
        }
        s.format_range(&tab, 1, 0, 1, 0, "set:bg:#0000ff").unwrap();
        rule(&mut s, &tab, serde_json::json!({"range": "A1:A4", "k": "gt", "a": "5", "bg": "#FF0000", "fb": true}));
        assert_eq!(bg(&mut s, &tab, 0, 0), None);
        assert_eq!(bg(&mut s, &tab, 1, 0).as_deref(), Some("#ff0000"));
        assert_eq!(cf(&mut s, &tab, 2, 0).unwrap().b, Some(true));
        assert_eq!(bg(&mut s, &tab, 3, 0), None, "text is not a number");
        let own = s.view(&tab, 1, 2, 0, 1).unwrap()[0][0].p.clone().unwrap();
        assert_eq!(own.bg.as_deref(), Some("#0000ff"), "the cell's own fill is unchanged");
        let block: serde_json::Value = serde_json::from_str(&s.copy_block(&tab, 1, 0, 1, 0).unwrap()).unwrap();
        assert_eq!(block["cells"][0][0]["p"]["bg"], "#0000ff", "a copy carries the cell's own format");
        // values change: the result follows (the in-place model update too)
        s.set_cell(&tab, 0, 0, "50").unwrap();
        assert_eq!(bg(&mut s, &tab, 0, 0).as_deref(), Some("#ff0000"));
        s.set_cell(&tab, 1, 0, "1").unwrap();
        assert_eq!(bg(&mut s, &tab, 1, 0), None);
    }

    #[test]
    fn the_first_matching_rule_wins_and_order_can_change() {
        let (mut s, tab) = sheet();
        s.set_cell(&tab, 0, 0, "apple pie").unwrap();
        let a = rule(&mut s, &tab, serde_json::json!({"range": "A1", "k": "tc", "a": "PIE", "bg": "#00ff00"}));
        let b = rule(&mut s, &tab, serde_json::json!({"range": "A1", "k": "tb", "a": "apple", "bg": "#ff0000", "fc": "#ffffff"}));
        assert_eq!(cf(&mut s, &tab, 0, 0), Some(CfView { bg: Some("#00ff00".into()), ..CfView::default() }));
        s.cond_move(&tab, &b, true).unwrap();
        let list = s.cond_rules(&tab).unwrap();
        assert_eq!(list.iter().map(|r| r.id.clone()).collect::<Vec<_>>(), [b.clone(), a.clone()]);
        assert_eq!(cf(&mut s, &tab, 0, 0), Some(CfView { bg: Some("#ff0000".into()), fc: Some("#ffffff".into()), ..CfView::default() }));
        assert!(s.undo().unwrap());
        assert_eq!(bg(&mut s, &tab, 0, 0).as_deref(), Some("#00ff00"));
        s.cond_delete(&tab, &a).unwrap();
        assert_eq!(bg(&mut s, &tab, 0, 0).as_deref(), Some("#ff0000"));
        assert_eq!(s.cond_rules(&tab).unwrap().len(), 1);
    }

    #[test]
    fn conditions_of_every_kind() {
        let (mut s, tab) = sheet();
        for (r, v) in ["", "hello", "2026-01-10", "2026-03-01", "4", "9"].iter().enumerate() {
            s.set_cell(&tab, r, 0, v).unwrap();
        }
        let red = "#ff0000";
        rule(&mut s, &tab, serde_json::json!({"range": "A1:A2", "k": "em", "bg": red}));
        rule(&mut s, &tab, serde_json::json!({"range": "A2", "k": "te", "a": "LO", "fc": red}));
        rule(&mut s, &tab, serde_json::json!({"range": "A3:A4", "k": "db", "a": "2026-02-01", "st": true}));
        rule(&mut s, &tab, serde_json::json!({"range": "A5:A6", "k": "bt", "a": "3", "b": "5", "fi": true}));
        assert_eq!(bg(&mut s, &tab, 0, 0).as_deref(), Some(red));
        assert_eq!(cf(&mut s, &tab, 1, 0).unwrap().fc.as_deref(), Some(red));
        assert_eq!(cf(&mut s, &tab, 2, 0).unwrap().x, Some(true));
        assert_eq!(cf(&mut s, &tab, 3, 0), None);
        assert_eq!(cf(&mut s, &tab, 4, 0).unwrap().i, Some(true));
        assert_eq!(cf(&mut s, &tab, 5, 0), None);
    }

    #[test]
    fn a_custom_formula_is_relative_to_the_top_left_cell_and_follows_inserted_rows() {
        let (mut s, tab) = sheet();
        for (r, v) in ["1", "0", "5"].iter().enumerate() {
            s.set_cell(&tab, r, 1, v).unwrap();
        }
        rule(&mut s, &tab, serde_json::json!({"range": "A1:A3", "k": "fx", "a": "$B1>0", "bg": "#123456"}));
        assert_eq!((0..3).map(|r| bg(&mut s, &tab, r, 0).is_some()).collect::<Vec<_>>(), [true, false, true]);
        s.insert_lines(&tab, Axis::Row, 0, 2).unwrap();
        let list = s.cond_rules(&tab).unwrap();
        assert_eq!((list[0].range.as_str(), list[0].rule.a.as_str()), ("A3:A5", "=$B3>0"));
        assert_eq!((2..5).map(|r| bg(&mut s, &tab, r, 0).is_some()).collect::<Vec<_>>(), [true, false, true]);
        assert!(s.cond_set(&tab, &serde_json::json!({"range": "A1", "k": "fx", "a": "=SUM(("}).to_string()).is_err());
    }

    #[test]
    fn a_colour_scale_sets_the_fill() {
        let (mut s, tab) = sheet();
        for (r, v) in ["0", "50", "100"].iter().enumerate() {
            s.set_cell(&tab, r, 0, v).unwrap();
        }
        rule(&mut s, &tab, serde_json::json!({"range": "A1:A3", "k": "cs", "cs": ["#ffffff", "#ff0000"]}));
        assert_eq!(bg(&mut s, &tab, 0, 0).as_deref(), Some("#ffffff"));
        assert_eq!(bg(&mut s, &tab, 2, 0).as_deref(), Some("#ff0000"));
        let mid = bg(&mut s, &tab, 1, 0).unwrap();
        assert!(mid != "#ffffff" && mid != "#ff0000", "{mid}");
    }

    #[test]
    fn rules_sync_and_bad_ones_from_elsewhere_are_ignored() {
        let (mut a, tab) = sheet();
        a.set_cell(&tab, 0, 0, "1").unwrap();
        rule(&mut a, &tab, serde_json::json!({"range": "A1", "k": "ne", "bg": "#00ff00"}));
        let mut b = SheetDoc::empty();
        while let Some(u) = a.prepare_update().unwrap() {
            b.import(&u).unwrap();
            a.ack();
        }
        assert_eq!(bg(&mut b, &tab, 0, 0).as_deref(), Some("#00ff00"));
        // what another device could write: a bad colour, an unknown kind, too long, not JSON
        let rg = a.cond_rules(&tab).map(|_| ()).ok();
        assert!(rg.is_some());
        let h = tab_handles(&b.doc, &tab).unwrap();
        let ids = {
            let t = &b.lay().tabs[0];
            format!("{}.{}.{}.{}", t.rows[0], t.cols[0], t.rows[0], t.cols[0])
        };
        for (k, v) in [
            ("cf.bad1", serde_json::json!({"o": 0, "rg": ids, "k": "ne", "bg": "red"}).to_string()),
            ("cf.bad2", serde_json::json!({"o": 0, "rg": ids, "k": "script", "bg": "#000000"}).to_string()),
            ("cf.bad3", serde_json::json!({"o": 0, "rg": ids, "k": "tc", "a": "x".repeat(5000), "bg": "#000000"}).to_string()),
            ("cf.bad4", "{".to_string()),
            ("cf.bad-5", serde_json::json!({"o": 0, "rg": ids, "k": "ne", "bg": "#000000"}).to_string()),
        ] {
            h.lp.insert(k, v.as_str()).unwrap();
        }
        b.doc.commit();
        b.gen += 1;
        assert_eq!(b.cond_rules(&tab).unwrap().len(), 1);
        assert_eq!(bg(&mut b, &tab, 0, 0).as_deref(), Some("#00ff00"));
    }

    #[cfg(feature = "xlsx")]
    #[test]
    fn rules_go_into_an_xlsx_export() {
        let (mut s, tab) = sheet();
        s.set_cell(&tab, 0, 0, "9").unwrap();
        rule(&mut s, &tab, serde_json::json!({"range": "A1:A5", "k": "gt", "a": "5", "bg": "#ff0000"}));
        rule(&mut s, &tab, serde_json::json!({"range": "B1:B5", "k": "fx", "a": "=A1>1", "fc": "#00ff00"}));
        let bytes = s.export_xlsx().unwrap();
        let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let mut xml = String::new();
        std::io::Read::read_to_string(&mut z.by_name("xl/worksheets/sheet1.xml").unwrap(), &mut xml).unwrap();
        assert!(xml.contains(r#"<conditionalFormatting sqref="A1:A5">"#) && xml.contains(r#"operator="greaterThan""#), "{xml}");
        assert!(xml.contains("<formula>A1&gt;1</formula>") || xml.contains("<formula>A1>1</formula>"), "{xml}");
    }

    #[test]
    fn a_rule_never_grows_the_sheet() {
        let (mut s, tab) = sheet();
        rule(&mut s, &tab, serde_json::json!({"range": "A990:A99999", "k": "em", "bg": "#000000"}));
        assert_eq!(s.cond_rules(&tab).unwrap()[0].range, "A990:A1000", "cut to the sheet");
        assert!(s.cond_set(&tab, &serde_json::json!({"range": "A5000:B6000", "k": "em", "bg": "#000000"}).to_string()).is_err());
        assert_eq!(s.lay().tabs[0].rows.len(), 1000);
    }

    #[test]
    fn deleting_rows_shrinks_a_rule_and_limits_hold() {
        let (mut s, tab) = sheet();
        rule(&mut s, &tab, serde_json::json!({"range": "B2:B6", "k": "em", "bg": "#000000"}));
        s.delete_lines(&tab, Axis::Row, 0, 2).unwrap();
        assert_eq!(s.cond_rules(&tab).unwrap()[0].range, "B1:B4");
        s.delete_lines(&tab, Axis::Row, 0, 4).unwrap();
        assert!(s.cond_rules(&tab).unwrap().is_empty());
        for bad in [
            serde_json::json!({"range": "A1:A300000", "k": "em", "bg": "#000000"}),
            serde_json::json!({"range": "nowhere", "k": "em", "bg": "#000000"}),
            serde_json::json!({"range": "A1", "k": "gt", "a": "many", "bg": "#000000"}),
            serde_json::json!({"range": "A1", "k": "em", "bg": "blue"}),
            serde_json::json!({"range": "A1", "k": "cs", "cs": ["#000000"]}),
            serde_json::json!({"range": "A1", "k": "em", "id": "nosuchrule"}),
        ] {
            assert!(s.cond_set(&tab, &bad.to_string()).is_err(), "{bad}");
        }
        // over the evaluated-cell limit: stored, but left out and marked
        s.ensure_size(&tab, 100_000, 26).unwrap();
        rule(&mut s, &tab, serde_json::json!({"range": "A1:A100000", "k": "em", "bg": "#000000"}));
        rule(&mut s, &tab, serde_json::json!({"range": "B1:B100000", "k": "em", "bg": "#000000"}));
        rule(&mut s, &tab, serde_json::json!({"range": "C1:C2", "k": "em", "bg": "#000000"}));
        let list = s.cond_rules(&tab).unwrap();
        assert_eq!(list.iter().map(|r| r.off).collect::<Vec<_>>(), [false, false, true]);
    }
}
