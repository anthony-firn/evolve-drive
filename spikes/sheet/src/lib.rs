//! Spike: a sheet is a Loro map `cell key -> user input`; IronCalc evaluates a model rebuilt from it.
//! Keys are "<row>,<col>" (1-based). Concurrent edits to different cells merge; the same cell is
//! last-writer-wins. Formulas travel as text, so evaluation is a pure function of the CRDT state.

use ironcalc_base::Model;
use loro::{LoroDoc, ValueOrContainer, LoroValue};
use wasm_bindgen::prelude::*;

pub fn set_cell(doc: &LoroDoc, row: i32, col: i32, input: &str) {
    doc.get_map("cells").insert(&format!("{row},{col}"), input).unwrap();
    doc.commit();
}

/// Evaluates every cell of the Loro doc with IronCalc and returns "row,col=value" lines.
pub fn evaluate(doc: &LoroDoc) -> Result<Vec<String>, String> {
    let mut model = Model::new_empty("sheet", "en", "UTC", "en").map_err(|e| e.to_string())?;
    let cells = doc.get_map("cells");
    let mut keys = vec![];
    cells.for_each(|k, v| {
        if let ValueOrContainer::Value(LoroValue::String(s)) = v {
            keys.push((k.to_string(), s.to_string()));
        }
    });
    for (k, input) in &keys {
        let (r, c) = k.split_once(',').ok_or("bad key")?;
        model.set_user_input(0, r.parse().map_err(|_| "row")?, c.parse().map_err(|_| "col")?, input.clone()).map_err(|e| e.to_string())?;
    }
    model.evaluate();
    let mut out: Vec<String> = keys
        .iter()
        .map(|(k, _)| {
            let (r, c) = k.split_once(',').unwrap();
            let v = model.get_formatted_cell_value(0, r.parse().unwrap(), c.parse().unwrap()).unwrap_or_default();
            format!("{k}={v}")
        })
        .collect();
    out.sort();
    Ok(out)
}

#[wasm_bindgen]
pub fn demo() -> String {
    let doc = LoroDoc::new();
    set_cell(&doc, 1, 1, "2");
    set_cell(&doc, 2, 1, "3");
    set_cell(&doc, 3, 1, "=SUM(A1:A2)*2");
    evaluate(&doc).unwrap().join(";")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formulas_evaluate_and_cells_merge() {
        let (a, b) = (LoroDoc::new(), LoroDoc::new());
        set_cell(&a, 1, 1, "2");
        set_cell(&a, 2, 1, "3");
        b.import(&a.export(loro::ExportMode::all_updates()).unwrap()).unwrap();
        set_cell(&a, 3, 1, "=SUM(A1:A2)*2"); // A edits C... a formula cell
        set_cell(&b, 1, 1, "10"); // B edits an input concurrently
        a.import(&b.export(loro::ExportMode::all_updates()).unwrap()).unwrap();
        b.import(&a.export(loro::ExportMode::all_updates()).unwrap()).unwrap();
        let (ea, eb) = (evaluate(&a).unwrap(), evaluate(&b).unwrap());
        assert_eq!(ea, eb);
        assert!(ea.contains(&"3,1=26".to_string()), "{ea:?}");
    }
}
