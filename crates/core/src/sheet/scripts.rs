//! Scripts bound to a spreadsheet (like container-bound Google Apps Script projects).
//!
//! - Storage: the root map `scripts` of the sheet's own Loro document, file name -> source text. It syncs encrypted
//!   with the sheet. Everything read from it is validated (a hostile device can write anything there). Script edits
//!   are made with the origin `script:` so the sheet's undo stack ignores them (Ctrl+Z never touches script text).
//! - Snapshot: what a script may read, as JSON: the used cells of every tab (values and formulas), capped.
//! - Operations: what a script's run wrote, as JSON, applied all together as ONE undo step after the run succeeded.
//!   The engine that runs the script (crates/script) never sees keys or the document: it gets the snapshot and the text,
//!   and hands back this list, which is validated here again.

use super::*;
use serde::Deserialize;

pub const MAX_SCRIPT_BYTES: usize = 256 * 1024;
pub const MAX_SCRIPT_FILES: usize = 20;
pub const MAX_SCRIPT_NAME_CHARS: usize = 64;
/// Most cells a script may read (the snapshot) or write (one run); the same cap as a format command.
pub const MAX_SCRIPT_CELLS: usize = MAX_FORMAT_CELLS;
/// Most operations (blocks of cells) and new tabs one run may make.
pub const MAX_SCRIPT_OPS: usize = 50_000;
pub const MAX_SCRIPT_NEW_TABS: usize = 20;
/// Longest text of one cell a script may write (the size limit of other spreadsheets).
pub const MAX_SCRIPT_CELL_CHARS: usize = 50_000;
/// Longest operations text accepted.
pub const MAX_SCRIPT_OPS_JSON: usize = 64 * 1024 * 1024;
/// Largest snapshot handed to a script; the same as `MAX_SNAPSHOT_BYTES` of crates/script, which refuses anything larger.
pub const MAX_SCRIPT_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;
/// Most entries of the `scripts` map looked at (the app writes at most `MAX_SCRIPT_FILES`; more is another device's doing).
pub const MAX_SCRIPT_MAP_ENTRIES: usize = 1_000;
const ORIGIN: &str = "script:edit";

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct ScriptFile {
    pub name: String,
    pub source: String,
}

pub fn valid_script_name(n: &str) -> Result<()> {
    if n.trim().is_empty() || n != n.trim() || n.chars().count() > MAX_SCRIPT_NAME_CHARS || n.chars().any(|c| c.is_control() || "/\\".contains(c)) {
        return err("script names have 1 to 64 characters, no slashes, and no space at either end");
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum Op {
    /// A new tab with this name.
    Tab { name: String },
    /// Inputs (text as typed; `=` starts a formula; empty clears) with the top left corner at `r`, `c` (zero based).
    Set { tab: String, r: usize, c: usize, data: Vec<Vec<String>> },
}

impl SheetDoc {
    // ---- storage ----

    /// The valid script files, by name. At most `MAX_SCRIPT_FILES`; anything else in the map is ignored.
    /// Only the first `MAX_SCRIPT_MAP_ENTRIES` entries (in key order, the same on every device) are looked at, and only
    /// the files returned are copied, so a map flooded by another device costs little.
    pub fn scripts(&mut self) -> Vec<ScriptFile> {
        let m = self.doc.get_map("scripts");
        let (mut seen, mut found) = (0usize, Vec::new());
        m.for_each(|k, v| {
            seen += 1;
            if seen > MAX_SCRIPT_MAP_ENTRIES {
                return;
            }
            if let ValueOrContainer::Value(LoroValue::String(s)) = v {
                if s.len() <= MAX_SCRIPT_BYTES && valid_script_name(k).is_ok() {
                    found.push((k.to_string(), s));
                }
            }
        });
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found.truncate(MAX_SCRIPT_FILES);
        found.into_iter().map(|(name, s)| ScriptFile { name, source: s.to_string() }).collect()
    }

    fn scripts_commit(&mut self) {
        self.doc.set_next_commit_origin(ORIGIN);
        self.commit_same_layout();
    }

    /// Creates or replaces a script file. Names are case sensitive.
    pub fn script_set(&mut self, name: &str, source: &str) -> Result<()> {
        valid_script_name(name)?;
        if source.len() > MAX_SCRIPT_BYTES {
            return err("that script is larger than 256 KB");
        }
        let existing = self.scripts();
        if !existing.iter().any(|f| f.name == name) && existing.len() >= MAX_SCRIPT_FILES {
            return err("a spreadsheet holds at most 20 script files");
        }
        let m = self.doc.get_map("scripts");
        if !matches!(m.get(name), Some(ValueOrContainer::Value(LoroValue::String(s))) if s.as_str() == source) {
            m.insert(name, source)?;
            self.scripts_commit();
        }
        Ok(())
    }

    pub fn script_delete(&mut self, name: &str) -> Result<()> {
        let m = self.doc.get_map("scripts");
        if m.get(name).is_some() {
            m.delete(name)?;
            self.scripts_commit();
        }
        Ok(())
    }

    pub fn script_rename(&mut self, old: &str, new: &str) -> Result<()> {
        valid_script_name(new)?;
        if old == new {
            return Ok(());
        }
        let files = self.scripts();
        let Some(f) = files.iter().find(|f| f.name == old) else { return err("no such script") };
        if files.iter().any(|f| f.name == new) {
            return err("a script with that name already exists");
        }
        let m = self.doc.get_map("scripts");
        m.insert(new, f.source.as_str())?;
        m.delete(old)?;
        self.scripts_commit();
        Ok(())
    }

    // ---- what a script reads ----

    /// The used cells of every tab as JSON: `{active, tabs: [{name, rows, cols, cells: [[r, c, value, formula, kind?]]}]}`
    /// (zero based; `value` is a number, text, boolean or null; `kind` 1 marks a number shown as a date).
    /// Fails if the spreadsheet holds more than `MAX_SCRIPT_CELLS` cells or its JSON would pass
    /// `MAX_SCRIPT_SNAPSHOT_BYTES` (counted while it is built, so a sheet of huge cells stops early).
    pub fn script_snapshot(&mut self, active_tab: &str) -> Result<String> {
        self.snapshot_capped(active_tab, MAX_SCRIPT_SNAPSHOT_BYTES)
    }

    fn snapshot_capped(&mut self, active_tab: &str, max_bytes: usize) -> Result<String> {
        self.ensure_model()?;
        let ids: Vec<String> = self.lay().tabs.iter().map(|t| t.id.clone()).collect();
        for id in &ids {
            self.ensure_fmt(id)?;
        }
        let lay = &self.layout.as_ref().unwrap().1;
        let model = &self.calc.as_ref().unwrap().1;
        let (mut total, mut bytes) = (0usize, 256usize); // 256: the outer object and the active tab's name
        let mut tabs = Vec::new();
        let mut active = lay.tabs.first().map(|t| t.name.clone()).unwrap_or_default();
        for (ix, t) in lay.tabs.iter().enumerate() {
            if t.id == active_tab {
                active = t.name.clone();
            }
            let h = tab_handles(&self.doc, &t.id)?;
            let fm = &self.fmts[&t.id].1;
            let (mut mr, mut mc) = (0usize, 0usize);
            let mut cells: Vec<(usize, usize, String)> = Vec::new();
            bytes = bytes.saturating_add(t.name.len() * 6 + 64);
            h.cells.for_each(|k, v| {
                let ValueOrContainer::Value(LoroValue::String(raw)) = v else { return };
                if raw.is_empty() || total > MAX_SCRIPT_CELLS || bytes > max_bytes {
                    return;
                }
                let Some((r, c)) = k.split_once('.') else { return };
                let (Some(&r), Some(&c)) = (t.row_ix.get(r), t.col_ix.get(c)) else { return };
                total += 1;
                mr = mr.max(r + 1);
                mc = mc.max(c + 1);
                let nf = fm.cells.get(k).and_then(|p| p.nf.as_deref()).unwrap_or("");
                let formula = if raw.starts_with('=') { id_to_a1(raw.as_str(), &t.id, lay) } else { String::new() };
                let value = match model.get_cell_value_by_index(ix as u32, r as i32 + 1, c as i32 + 1) {
                    Ok(CellValue::Number(n)) if n.is_finite() => serde_json::json!(n),
                    Ok(CellValue::String(s)) => serde_json::json!(s),
                    Ok(CellValue::Boolean(b)) => serde_json::json!(b),
                    _ => serde_json::Value::Null,
                };
                let date = matches!(nf, "date" | "dt") && value.is_number();
                let mut cell = serde_json::json!([r, c, value, formula]);
                if date {
                    cell.as_array_mut().unwrap().push(serde_json::json!(1));
                }
                let text = cell.to_string();
                bytes = bytes.saturating_add(text.len() + 1);
                cells.push((r, c, text));
            });
            if total > MAX_SCRIPT_CELLS {
                return err("this spreadsheet has more than 300,000 filled cells: too large for scripts");
            }
            if bytes > max_bytes {
                return err(&format!("this spreadsheet holds more than {} MB of cell text: too large for scripts", max_bytes >> 20));
            }
            cells.sort_by_key(|(r, c, _)| (*r, *c));
            let cells: Vec<String> = cells.into_iter().map(|x| x.2).collect();
            tabs.push(format!(r#"{{"name":{},"rows":{mr},"cols":{mc},"cells":[{}]}}"#, serde_json::Value::from(t.name.as_str()), cells.join(",")));
        }
        Ok(format!(r#"{{"active":{},"tabs":[{}]}}"#, serde_json::Value::from(active), tabs.join(",")))
    }

    // ---- what a script writes ----

    /// Applies a finished run's operations, all or nothing, as ONE undo step. Returns `{"cells": n, "tabs": m}`.
    /// Everything is checked before the first change; a failure while applying is rolled back.
    pub fn apply_script_ops(&mut self, ops_json: &str) -> Result<String> {
        if ops_json.len() > MAX_SCRIPT_OPS_JSON {
            return err("the script wrote too much");
        }
        let ops: Vec<Op> = serde_json::from_str(ops_json)?;
        if ops.len() > MAX_SCRIPT_OPS {
            return err("the script made too many changes");
        }
        // check: names known, bounds, totals
        let mut known: HashMap<String, ()> = self.lay().tabs.iter().map(|t| (t.name.to_lowercase(), ())).collect();
        let (mut cells, mut added) = (0usize, 0usize);
        for op in &ops {
            match op {
                Op::Tab { name } => {
                    valid_tab_name(name)?;
                    added += 1;
                    if added > MAX_SCRIPT_NEW_TABS || known.insert(name.trim().to_lowercase(), ()).is_some() {
                        return err(if added > MAX_SCRIPT_NEW_TABS { "a script may add at most 20 sheets per run" } else { "a sheet with that name already exists" });
                    }
                }
                Op::Set { tab, r, c, data } => {
                    if !known.contains_key(&tab.trim().to_lowercase()) {
                        return err("the script wrote to a sheet that does not exist");
                    }
                    let width = data.iter().map(|x| x.len()).max().unwrap_or(0);
                    if r.saturating_add(data.len()) > MAX_ROWS || c.saturating_add(width) > MAX_COLS {
                        return err("the script wrote outside the sheet limits (100,000 rows, 702 columns)");
                    }
                    cells = cells.saturating_add(data.iter().map(|x| x.len()).sum::<usize>());
                    if cells > MAX_SCRIPT_CELLS {
                        return err("the script wrote more than 300,000 cells");
                    }
                    if data.iter().flatten().any(|t| t.chars().count() > MAX_SCRIPT_CELL_CHARS) {
                        return err("the script wrote a cell longer than 50,000 characters");
                    }
                }
            }
        }
        if ops.is_empty() {
            return Ok(serde_json::json!({ "cells": 0, "tabs": 0 }).to_string());
        }
        // Every existing tab the run writes to, or that its formulas name, must open now. A damaged tab found after the
        // first write would be rolled back with an undo, and that undo would leave the partial run on the redo stack.
        let ids: HashSet<String> = {
            let lay = self.lay();
            let mut ids = HashSet::new();
            for op in &ops {
                if let Op::Set { tab, data, .. } = op {
                    // a tab this run adds is made whole, but its formulas may still name an existing tab: with no
                    // current tab, only references that name their tab are resolved
                    let t = lay.by_name(tab.trim());
                    if let Some(t) = t {
                        ids.insert(t.id.clone());
                    }
                    let cur = t.map_or("", |t| t.id.as_str());
                    for text in data.iter().flatten().filter(|x| x.starts_with('=')) {
                        ids.extend(needed_sizes(text, cur, lay).into_keys());
                    }
                }
            }
            ids
        };
        for id in &ids {
            tab_handles(&self.doc, id)?;
        }
        self.doc.commit();
        let before = self.vv();
        self.undo.group_start()?;
        let done = self.run_ops(&ops);
        self.doc.commit();
        self.undo.group_end();
        if let Err(e) = done {
            // Roll back only what this run wrote: if it failed before its first change the group is empty, and an
            // undo would take back the user's own previous edit instead.
            if self.vv() != before {
                let _ = self.undo.undo();
            }
            self.gen += 1;
            return Err(e);
        }
        Ok(serde_json::json!({ "cells": cells, "tabs": added }).to_string())
    }

    fn run_ops(&mut self, ops: &[Op]) -> Result<()> {
        for op in ops {
            match op {
                Op::Tab { name } => {
                    self.add_tab(name.trim())?;
                }
                Op::Set { tab, r, c, data } => {
                    let wanted = tab.trim().to_lowercase();
                    let id = self.lay().tabs.iter().find(|t| t.name.to_lowercase() == wanted).map(|t| t.id.clone());
                    let Some(id) = id else { return err("the script wrote to a sheet that does not exist") };
                    self.set_cells(&id, *r, *c, data)?;
                }
            }
        }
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
    fn two() -> (SheetDoc, SheetDoc, String) {
        let mut a = SheetDoc::create("Data").unwrap();
        let mut b = SheetDoc::empty();
        flush(&mut a, &mut b);
        let tab = a.tabs()[0].id.clone();
        (a, b, tab)
    }
    fn text(d: &mut SheetDoc, tab: &str, r: usize, c: usize) -> String {
        d.view(tab, r, r + 1, c, c + 1).unwrap()[0][0].d.clone()
    }

    #[test]
    fn scripts_are_stored_validated_and_sync() {
        let (mut a, mut b, _) = two();
        a.script_set("Code.gs", "function f(){}").unwrap();
        a.script_set("Other.gs", "x").unwrap();
        a.script_rename("Other.gs", "Misc.gs").unwrap();
        flush(&mut a, &mut b);
        let names: Vec<_> = b.scripts().into_iter().map(|f| f.name).collect();
        assert_eq!(names, ["Code.gs", "Misc.gs"]);
        b.script_delete("Misc.gs").unwrap();
        flush(&mut b, &mut a);
        assert_eq!(a.scripts().len(), 1);
        assert_eq!(a.scripts()[0].source, "function f(){}");
        // limits
        assert!(a.script_set("", "x").is_err());
        assert!(a.script_set(" pad", "x").is_err());
        assert!(a.script_set("a/b", "x").is_err());
        assert!(a.script_set("tab\t", "x").is_err());
        assert!(a.script_set(&"n".repeat(65), "x").is_err());
        assert!(a.script_set("big", &"x".repeat(MAX_SCRIPT_BYTES + 1)).is_err());
        assert!(a.script_set("big", &"x".repeat(MAX_SCRIPT_BYTES)).is_ok());
        for i in 0..MAX_SCRIPT_FILES {
            let _ = a.script_set(&format!("f{i}"), "x");
        }
        assert_eq!(a.scripts().len(), MAX_SCRIPT_FILES);
        assert!(a.script_set("one too many", "x").is_err());
        assert!(a.script_set("f1", "replaced").is_ok(), "an existing file can still be saved when full");
        assert!(a.script_rename("f1", "f2").is_err());
        assert!(a.script_rename("nope", "z").is_err());
    }

    #[test]
    fn hostile_script_data_in_the_document_is_ignored() {
        let (mut a, _, _) = two();
        let m = a.doc.get_map("scripts");
        m.insert("ok.gs", "fine").unwrap();
        m.insert("bad/name", "x").unwrap();
        m.insert("", "x").unwrap();
        m.insert("ctl\u{7}", "x").unwrap();
        m.insert("number", 5i64).unwrap();
        m.insert("huge.gs", "x".repeat(MAX_SCRIPT_BYTES + 1).as_str()).unwrap();
        for i in 0..100 {
            m.insert(&format!("many{i:03}"), "x").unwrap();
        }
        a.doc.commit();
        let files = a.scripts();
        assert_eq!(files.len(), MAX_SCRIPT_FILES);
        assert!(files.iter().all(|f| valid_script_name(&f.name).is_ok() && f.source.len() <= MAX_SCRIPT_BYTES));
        assert!(!files.iter().any(|f| f.name == "huge.gs" || f.name == "number"));
    }

    #[test]
    fn script_edits_are_not_sheet_undo_steps() {
        let (mut a, _, tab) = two();
        a.set_cell(&tab, 0, 0, "1").unwrap();
        a.script_set("Code.gs", "x").unwrap();
        a.script_set("Code.gs", "y").unwrap();
        assert!(a.undo().unwrap());
        assert_eq!(text(&mut a, &tab, 0, 0), "", "the first undo takes back the cell, not the script");
        assert_eq!(a.scripts()[0].source, "y");
        assert!(!a.can_undo());
    }

    #[test]
    fn snapshot_has_values_formulas_and_dates() {
        let (mut a, _, tab) = two();
        a.set_cells(&tab, 0, 0, &[vec!["1".into(), "2".into(), "=A1+B1".into(), "text".into(), "TRUE".into()]]).unwrap();
        a.set_cell(&tab, 5, 5, "45000").unwrap();
        a.format_range(&tab, 5, 5, 5, 5, "num:date").unwrap();
        let t2 = a.add_tab("Second").unwrap();
        a.set_cell(&t2, 1, 1, "=Data!A1*10").unwrap();
        let v: serde_json::Value = serde_json::from_str(&a.script_snapshot(&t2).unwrap()).unwrap();
        assert_eq!(v["active"], "Second");
        let d = &v["tabs"][0];
        assert_eq!((d["name"].as_str(), d["rows"].as_u64(), d["cols"].as_u64()), (Some("Data"), Some(6), Some(6)));
        assert_eq!(d["cells"][0], serde_json::json!([0, 0, 1.0, ""]));
        assert_eq!(d["cells"][2], serde_json::json!([0, 2, 3.0, "=A1+B1"]));
        assert_eq!(d["cells"][3], serde_json::json!([0, 3, "text", ""]));
        assert_eq!(d["cells"][4], serde_json::json!([0, 4, true, ""]));
        assert_eq!(d["cells"][5], serde_json::json!([5, 5, 45000.0, "", 1]));
        assert_eq!(v["tabs"][1]["cells"][0], serde_json::json!([1, 1, 10.0, "=Data!A1*10"]));
    }

    #[test]
    fn snapshot_is_capped() {
        let (mut a, _, tab) = two();
        let row = vec!["1".to_string(); 300];
        let block: Vec<Vec<String>> = (0..1000).map(|_| row.clone()).collect();
        a.set_cells(&tab, 0, 0, &block).unwrap();
        assert!(a.script_snapshot(&tab).is_ok(), "exactly 300,000 cells is allowed");
        a.set_cell(&tab, 1000, 0, "1").unwrap();
        let e = a.script_snapshot(&tab).unwrap_err();
        assert!(e.0.contains("300,000"), "{e}");
    }

    #[test]
    fn snapshot_stops_at_its_byte_cap() {
        let (mut a, _, tab) = two();
        let block: Vec<Vec<String>> = (0..10).map(|_| vec!["x".repeat(1000)]).collect();
        a.set_cells(&tab, 0, 0, &block).unwrap();
        assert!(a.snapshot_capped(&tab, 20_000).is_ok());
        let e = a.snapshot_capped(&tab, 5_000).unwrap_err();
        assert!(e.0.contains("too large for scripts"), "{e}");
        // the real cap is the script engine's own limit
        assert_eq!(MAX_SCRIPT_SNAPSHOT_BYTES, 64 * 1024 * 1024);
    }

    #[test]
    fn a_flooded_scripts_map_is_read_only_up_to_its_file_and_entry_caps() {
        let (mut a, _, _) = two();
        let m = a.doc.get_map("scripts");
        for i in 0..5_000 {
            m.insert(&format!("{i:05}.gs"), "x").unwrap();
        }
        a.doc.commit();
        let names: Vec<_> = a.scripts().into_iter().map(|f| f.name).collect();
        assert_eq!(names.len(), MAX_SCRIPT_FILES);
        assert_eq!(names[0], "00000.gs", "the first entries in key order, the same on every device");
        // entries past the first 1,000 are not looked at
        let (mut a, _, _) = two();
        let m = a.doc.get_map("scripts");
        for i in 0..MAX_SCRIPT_MAP_ENTRIES {
            m.insert(&format!("a{i:05}"), 5i64).unwrap();
        }
        m.insert("z.gs", "late").unwrap();
        a.doc.commit();
        assert!(a.scripts().is_empty());
    }

    /// A tab another device damaged, named "Bad": rows and columns but no cells map, so writing to it fails.
    fn damaged_tab(a: &mut SheetDoc) {
        let bad = new_id();
        let m = a.doc.get_map("t").insert_container(&bad, LoroMap::new()).unwrap();
        m.insert("name", "Bad").unwrap();
        m.insert_container("rows", LoroMovableList::new()).unwrap().push(new_id()).unwrap();
        m.insert_container("cols", LoroMovableList::new()).unwrap().push(new_id()).unwrap();
        a.doc.get_movable_list("tabs").push(bad).unwrap();
        a.doc.set_next_commit_origin("script:test");
        a.doc.commit();
    }

    #[test]
    fn a_run_that_fails_leaves_the_users_last_edit_alone() {
        let (mut a, _, tab) = two();
        damaged_tab(&mut a);
        a.set_cell(&tab, 0, 0, "mine").unwrap();
        let fail_first = ops(serde_json::json!([{ "op": "set", "tab": "Bad", "r": 0, "c": 0, "data": [["x"]] }]));
        assert!(a.apply_script_ops(&fail_first).unwrap_err().0.contains("damaged"));
        assert_eq!(a.input(&tab, 0, 0).unwrap(), "mine", "a run that failed before its first write takes nothing back");
        // a run whose later write meets the damaged tab changes nothing either (it is refused before its first write)
        let fail_later = ops(serde_json::json!([
            { "op": "set", "tab": "Data", "r": 1, "c": 0, "data": [["partial"]] },
            { "op": "set", "tab": "Bad", "r": 0, "c": 0, "data": [["x"]] }]));
        assert!(a.apply_script_ops(&fail_later).is_err());
        assert_eq!(a.input(&tab, 1, 0).unwrap(), "");
        assert_eq!(a.input(&tab, 0, 0).unwrap(), "mine");
        // the user's edit is still the step Ctrl+Z takes back
        assert!(a.undo().unwrap());
        assert_eq!(a.input(&tab, 0, 0).unwrap(), "");
    }

    #[test]
    fn a_run_that_meets_a_damaged_tab_writes_nothing_so_redo_brings_nothing_back() {
        let (mut a, _, tab) = two();
        damaged_tab(&mut a);
        a.set_cell(&tab, 0, 0, "mine").unwrap();
        let tabs = a.tabs().len();
        // the damaged tab is the second place written to, or only named in a formula written to a good tab, or to a
        // tab the same run adds
        for later in [
            serde_json::json!([{ "op": "set", "tab": "Bad", "r": 0, "c": 0, "data": [["x"]] }]),
            serde_json::json!([{ "op": "set", "tab": "Data", "r": 2, "c": 0, "data": [["=Bad!A5"]] }]),
            serde_json::json!([{ "op": "tab", "name": "New" }, { "op": "set", "tab": "New", "r": 0, "c": 0, "data": [["=Bad!A5"]] }]),
        ] {
            let mut run = vec![serde_json::json!({ "op": "set", "tab": "Data", "r": 1, "c": 0, "data": [["partial"]] })];
            run.extend(later.as_array().unwrap().iter().cloned());
            let e = a.apply_script_ops(&ops(serde_json::Value::Array(run))).unwrap_err();
            assert!(e.0.contains("damaged"), "{e}");
            assert_eq!(a.input(&tab, 1, 0).unwrap(), "");
            assert_eq!(a.tabs().len(), tabs, "no tab added");
            assert!(!a.can_redo(), "nothing for Ctrl+Y to bring back");
            assert!(!a.redo().unwrap());
            assert_eq!(a.input(&tab, 1, 0).unwrap(), "", "Ctrl+Y does not re-apply part of the failed run");
        }
        assert!(a.undo().unwrap(), "the user's edit is still the step Ctrl+Z takes back");
        assert_eq!(a.input(&tab, 0, 0).unwrap(), "");
    }

    fn ops(v: serde_json::Value) -> String {
        v.to_string()
    }

    #[test]
    fn a_runs_writes_are_one_undo_step_and_sync() {
        let (mut a, mut b, tab) = two();
        a.set_cells(&tab, 0, 0, &[vec!["1".into(), "2".into()], vec!["3".into(), "4".into()]]).unwrap();
        flush(&mut a, &mut b);
        let r = a
            .apply_script_ops(&ops(serde_json::json!([
                { "op": "tab", "name": "Report" },
                { "op": "set", "tab": "Data", "r": 0, "c": 2, "data": [["=A1+B1"], ["=A2+B2"]] },
                { "op": "set", "tab": "report", "r": 0, "c": 0, "data": [["total", ""], ["x", "y"]] },
                { "op": "set", "tab": "Data", "r": 0, "c": 0, "data": [[""]] }]))).unwrap();
        assert_eq!(r, r#"{"cells":7,"tabs":1}"#);
        assert_eq!(text(&mut a, &tab, 0, 2), "2", "A1 was cleared by the last operation");
        assert_eq!(text(&mut a, &tab, 1, 2), "7");
        assert_eq!(text(&mut a, &tab, 0, 0), "", "an empty text clears the cell");
        assert_eq!(a.tabs().len(), 2);
        flush(&mut a, &mut b);
        assert_eq!(text(&mut b, &tab, 1, 2), "7");
        assert_eq!(b.tabs().len(), 2);
        // ONE undo takes everything back, on this device and then everywhere
        assert!(a.undo().unwrap());
        assert_eq!(text(&mut a, &tab, 0, 2), "");
        assert_eq!(text(&mut a, &tab, 0, 0), "1");
        assert_eq!(a.tabs().len(), 1, "the new tab goes too");
        flush(&mut a, &mut b);
        assert_eq!(text(&mut b, &tab, 1, 2), "");
        assert_eq!(b.tabs().len(), 1);
        // the sheet's earlier edit is a separate step
        assert!(a.can_undo());
        assert!(a.redo().unwrap());
        assert_eq!(text(&mut a, &tab, 1, 2), "7");
    }

    #[test]
    fn bad_operations_change_nothing() {
        let (mut a, _, tab) = two();
        a.set_cell(&tab, 0, 0, "keep").unwrap();
        let before = a.dump(&tab).unwrap();
        let tabs_before = a.tabs().len();
        let bad = [
            serde_json::json!([{ "op": "set", "tab": "Data", "r": 0, "c": 1, "data": [["x"]] }, { "op": "set", "tab": "Nope", "r": 0, "c": 0, "data": [["x"]] }]),
            serde_json::json!([{ "op": "tab", "name": "data" }]),
            serde_json::json!([{ "op": "tab", "name": "a/b" }]),
            serde_json::json!([{ "op": "tab", "name": "N" }, { "op": "tab", "name": "n" }]),
            serde_json::json!([{ "op": "set", "tab": "Data", "r": MAX_ROWS, "c": 0, "data": [["x"]] }]),
            serde_json::json!([{ "op": "set", "tab": "Data", "r": 0, "c": MAX_COLS, "data": [["x"]] }]),
            serde_json::json!([{ "op": "set", "tab": "Data", "r": usize::MAX, "c": usize::MAX, "data": [["x"]] }]),
            serde_json::json!([{ "op": "set", "tab": "Data", "r": 0, "c": 0, "data": [["x".repeat(MAX_SCRIPT_CELL_CHARS + 1)]] }]),
            serde_json::json!([{ "op": "set", "tab": "Data", "r": 0, "c": 0, "data": [["x"]], "extra": 1 }]),
            serde_json::json!([{ "op": "delete", "tab": "Data" }]),
            serde_json::json!([{ "op": "set", "tab": "Data", "r": -1, "c": 0, "data": [["x"]] }]),
            serde_json::json!([{ "op": "set", "tab": "Data", "r": 0, "c": 0, "data": "x" }]),
            serde_json::json!({ "op": "tab" }),
        ];
        for b in bad {
            assert!(a.apply_script_ops(&b.to_string()).is_err(), "{b}");
        }
        assert!(a.apply_script_ops("not json").is_err());
        assert!(a.apply_script_ops("").is_err());
        let many: Vec<_> = (0..MAX_SCRIPT_NEW_TABS + 1).map(|i| serde_json::json!({ "op": "tab", "name": format!("T{i}") })).collect();
        assert!(a.apply_script_ops(&serde_json::Value::Array(many).to_string()).is_err());
        let wide: Vec<_> = (0..MAX_SCRIPT_OPS + 1).map(|_| serde_json::json!({ "op": "set", "tab": "Data", "r": 0, "c": 0, "data": [["x"]] })).collect();
        assert!(a.apply_script_ops(&serde_json::Value::Array(wide).to_string()).is_err());
        let block: Vec<Vec<&str>> = (0..1000).map(|_| vec!["1"; 301]).collect();
        let e = a.apply_script_ops(&serde_json::json!([{ "op": "set", "tab": "Data", "r": 0, "c": 0, "data": block }]).to_string()).unwrap_err();
        assert!(e.0.contains("300,000"), "{e}");
        assert_eq!(a.dump(&tab).unwrap(), before);
        assert_eq!(a.tabs().len(), tabs_before);
        assert!(a.apply_script_ops("[]").is_ok());
        // only the sheet's own earlier edit is on the undo stack
        assert!(a.undo().unwrap());
        assert!(!a.can_undo());
    }
}
