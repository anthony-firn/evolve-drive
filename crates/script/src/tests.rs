use super::*;

/// A snapshot of one tab "Data" with A1:B3 filled (numbers, text) and a date in D1.
fn snap() -> String {
    json!({ "active": "Data", "tabs": [
        { "name": "Data", "rows": 3, "cols": 4, "cells": [
            [0, 0, 1.0, ""], [0, 1, 2.0, ""], [1, 0, 3.0, ""], [1, 1, "x", ""], [2, 0, true, ""], [2, 1, 6.0, "=A3+5"], [0, 3, 45000.0, "", 1]] },
        { "name": "Other", "rows": 0, "cols": 0, "cells": [] }] })
    .to_string()
}

fn go(src: &str) -> Value {
    serde_json::from_str(&run(&snap(), src, "main", "{\"seed\": 7, \"name\": \"Book\", \"now\": 1700000000000}")).unwrap()
}
fn ok(src: &str) -> Value {
    let v = go(src);
    assert_eq!(v["ok"], true, "{v}");
    v
}
fn err(src: &str) -> String {
    let v = go(src);
    assert_eq!(v["ok"], false, "expected an error: {v}");
    assert_eq!(v["ops"], json!([]), "nothing may be applied after an error");
    v["error"].as_str().unwrap().to_string()
}
fn logs(v: &Value) -> Vec<String> {
    v["logs"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect()
}

#[test]
fn reads_values_as_a_2d_array() {
    let v = ok("function main(){ const s = SpreadsheetApp.getActiveSpreadsheet().getActiveSheet(); Logger.log(JSON.stringify(s.getRange('A1:B3').getValues())); Logger.log(s.getRange(1,1).getValue()); Logger.log(s.getRange(1, 1, 3, 1).getValues().length); }");
    assert_eq!(logs(&v), ["[[1,2],[3,\"x\"],[true,6]]", "1", "3"]);
}

#[test]
fn empty_cells_are_empty_strings_and_formulas_are_readable() {
    let v = ok("function main(){ const s = SpreadsheetApp.getActiveSheet(); Logger.log(JSON.stringify(s.getRange('A1:C1').getValues())); Logger.log(s.getRange('B3').getFormula()); Logger.log(JSON.stringify(s.getRange('A3:B3').getFormulas())); }");
    assert_eq!(logs(&v), ["[[1,2,\"\"]]", "=A3+5", "[[\"\",\"=A3+5\"]]"]);
}

#[test]
fn date_formatted_cells_read_as_dates() {
    let v = ok("function main(){ const d = SpreadsheetApp.getActiveSheet().getRange('D1').getValue(); Logger.log(d instanceof Date); Logger.log(d.toISOString()); }");
    assert_eq!(logs(&v), ["true", "2023-03-15T00:00:00.000Z"]);
}

#[test]
fn sums_into_a_column_and_compacts_to_one_block() {
    let v = ok("function main(){ const s = SpreadsheetApp.getActiveSheet(); for (let r = 1; r <= 3; r++) { const [a, b] = s.getRange(r, 1, 1, 2).getValues()[0]; s.getRange(r, 3).setValue(Number(a) + (typeof b === 'number' ? b : 0)); } Logger.log('done'); }");
    assert_eq!(v["ops"], json!([{ "op": "set", "tab": "Data", "r": 0, "c": 2, "data": [["3"], ["3"], ["7"]] }]));
    assert_eq!(logs(&v), ["done"]);
}

#[test]
fn reads_after_writes_see_the_new_values() {
    let v = ok("function main(){ const s = SpreadsheetApp.getActiveSheet(); const r = s.getRange('A1:B2'); r.setValues([[10, 'a'], [true, null]]); Logger.log(JSON.stringify(r.getValues())); s.getRange('B1').clear(); Logger.log(JSON.stringify(s.getRange('A1:B1').getValues())); s.getRange('F5').setValue('7'); Logger.log(typeof s.getRange('F5').getValue()); Logger.log(s.getLastRow() + ',' + s.getLastColumn()); s.getRange('F5').setFormula('=A1*2'); Logger.log(s.getRange('F5').getFormula()); }");
    assert_eq!(logs(&v), ["[[10,\"a\"],[true,\"\"]]", "[[10,\"\"]]", "number", "5,6", "=A1*2"]);
    let ops = v["ops"].as_array().unwrap();
    assert!(ops.iter().all(|o| o["tab"] == "Data"));
    // F5 holds the formula, A1:B2 the written block (B1 and B2 empty text)
    assert!(ops.iter().any(|o| o["data"] == json!([["=A1*2"]]) && o["r"] == 4 && o["c"] == 5));
}

#[test]
fn clear_only_touches_filled_cells() {
    let v = ok("function main(){ SpreadsheetApp.getActiveSheet().getRange('A1:J20').clearContent(); }");
    let n: usize = v["ops"].as_array().unwrap().iter().map(|o| o["data"].as_array().unwrap().iter().map(|r| r.as_array().unwrap().len()).sum::<usize>()).sum();
    assert!(n <= 8, "only the 7 filled cells (and their runs) are rewritten, not 200: {n}");
    assert!(v["ops"].to_string().contains("\"\""));
}

#[test]
fn set_values_checks_dimensions_with_the_gas_text() {
    assert_eq!(err("function main(){ SpreadsheetApp.getActiveSheet().getRange('A1:B2').setValues([[1, 2]]); }"),
        "Exception: The number of rows in the data does not match the number of rows in the range. The data has 1 but the range has 2.");
    assert_eq!(err("function main(){ SpreadsheetApp.getActiveSheet().getRange('A1:B2').setValues([[1], [2]]); }"),
        "Exception: The number of columns in the data does not match the number of columns in the range. The data has 1 but the range has 2.");
    assert!(err("function main(){ SpreadsheetApp.getActiveSheet().getRange('A1:B2').setValues([1, 2]); }").contains("don't match the method signature"));
    assert!(err("function main(){ SpreadsheetApp.getActiveSheet().getRange('A1').setValues('x'); }").contains("don't match the method signature"));
    // a bad value in the middle writes nothing at all
    assert!(err("function main(){ const s = SpreadsheetApp.getActiveSheet(); s.getRange('H1').setValue(1); s.getRange('A1:B1').setValues([[1, NaN]]); }").contains("Cannot store NaN"));
}

#[test]
fn range_arguments_are_checked() {
    assert!(err("function main(){ SpreadsheetApp.getActiveSheet().getRange(0, 1); }").contains("outside the dimensions"));
    assert!(err("function main(){ SpreadsheetApp.getActiveSheet().getRange(1, 1, 0, 1); }").contains("rows in the range must be at least 1"));
    assert!(err("function main(){ SpreadsheetApp.getActiveSheet().getRange(1, 1, 1, 0); }").contains("columns in the range must be at least 1"));
    assert!(err("function main(){ SpreadsheetApp.getActiveSheet().getRange(100001, 1); }").contains("outside the dimensions"));
    assert!(err("function main(){ SpreadsheetApp.getActiveSheet().getRange(1, 703); }").contains("outside the dimensions"));
    assert!(err("function main(){ SpreadsheetApp.getActiveSheet().getRange(1.5, 1); }").contains("outside the dimensions"));
    assert!(err("function main(){ SpreadsheetApp.getActiveSheet().getRange(1, 1, 1000, 400); }").contains("larger than 300000"));
}

#[test]
fn a1_notation_accepts_the_valid_and_rejects_hostile_input() {
    let v = ok("function main(){ const s = SpreadsheetApp.getActiveSheet(); for (const a of ['A1', 'a1', '$B$2', 'A1:B2', 'B2:A1', '$A$1:$B$2', 'ZZ1', 'A:B', '2:3', 'Other!A1:A2', \"'Other'!B2\"]) Logger.log(a + ' -> ' + s.getRange(a).getA1Notation()); }");
    assert_eq!(logs(&v), ["A1 -> A1", "a1 -> A1", "$B$2 -> B2", "A1:B2 -> A1:B2", "B2:A1 -> A1:B2", "$A$1:$B$2 -> A1:B2", "ZZ1 -> ZZ1", "A:B -> A1:B3", "2:3 -> A2:D3", "Other!A1:A2 -> A1:A2", "'Other'!B2 -> B2"]);
    for bad in ["''", "'A'", "'A0'", "'AAA1'", "'ZZZ1'", "'A1:B2:C3'", "'A1 '", "'A1\\n'", "'=A1'", "'A1;B2'", "'1'", "'A1:'", "':A1'", "'Nope!A1'", "'A'.repeat(100)", "'1'.repeat(1000)", "'\\u0000'", "'A1\\u202eB2'", "'A\\uFF21 1'", "'x'.repeat(100000)", "'🙂1'", "'A1:B2'+'x'.repeat(100)"] {
        let e = err(&format!("function main(){{ SpreadsheetApp.getActiveSheet().getRange({bad}); }}"));
        assert!(e.starts_with("Exception: "), "{bad}: {e}");
    }
    for bad in ["null", "undefined", "{}", "[]", "true", "NaN", "Symbol('x')", "() => 1", "{toString(){ return 'A1' }}"] {
        let e = err(&format!("function main(){{ SpreadsheetApp.getActiveSheet().getRange({bad}); }}"));
        assert!(e.contains("Exception") || e.contains("TypeError") || e.contains("Symbol"), "{bad}: {e}");
    }
}

#[test]
fn offset_rows_and_columns_are_one_based() {
    let v = ok("function main(){ const s = SpreadsheetApp.getActiveSheet(); const r = s.getRange('B2').offset(1, -1); Logger.log(r.getA1Notation() + ' ' + r.getRow() + ' ' + r.getColumn() + ' ' + s.getRange('A1').offset(0, 1, 2, 2).getA1Notation()); Logger.log(s.getDataRange().getA1Notation() + ' ' + s.getLastRow() + ' ' + s.getLastColumn()); Logger.log(s.getRange(2, 2, 2, 3).getNumRows() + 'x' + s.getRange(2, 2, 2, 3).getNumColumns()); }");
    assert_eq!(logs(&v), ["A3 3 1 B1:C2", "A1:D3 3 4", "2x3"]);
    assert!(err("function main(){ SpreadsheetApp.getActiveSheet().getRange('A1').offset(-1, 0); }").contains("outside the dimensions"));
}

#[test]
fn append_row_goes_after_the_last_row_and_new_sheets_work() {
    let v = ok("function main(){ const ss = SpreadsheetApp.getActive(); const s = ss.getSheetByName('Data'); s.appendRow(['a', 1, true]); s.appendRow([new Date(Date.UTC(1970, 0, 2))]); const n = ss.insertSheet('Summary'); n.getRange('A1').setValue('total'); Logger.log(ss.getSheets().map(x => x.getName()).join(',') + ' ' + ss.getActiveSheet().getName() + ' ' + ss.getName() + ' ' + String(ss.getSheetByName('nope'))); }");
    assert_eq!(logs(&v), ["Data,Other,Summary Summary Book null"]);
    let ops = v["ops"].as_array().unwrap();
    assert_eq!(ops[0], json!({ "op": "tab", "name": "Summary" }));
    assert!(ops.contains(&json!({ "op": "set", "tab": "Data", "r": 3, "c": 0, "data": [["a", "1", "TRUE"], ["25570"]] })) || ops.iter().any(|o| o["r"] == 3), "{ops:?}");
    assert!(ops.iter().any(|o| o["tab"] == "Summary" && o["data"] == json!([["total"]])));
    assert!(err("function main(){ SpreadsheetApp.getActive().insertSheet('Data'); }").contains("already exists"));
    assert!(err("function main(){ SpreadsheetApp.getActive().insertSheet('a/b'); }").contains("not valid"));
    assert!(err("function main(){ for (let i = 0; i < 21; i++) SpreadsheetApp.getActive().insertSheet('N' + i); }").contains("at most 20"));
}

#[test]
fn an_infinite_loop_is_stopped_and_nothing_is_applied() {
    let e = err("function main(){ SpreadsheetApp.getActiveSheet().getRange('A1').setValue(99); while (true) {} }");
    assert!(e.contains("loop ran more than"), "{e}");
    let e = err("function main(){ for (;;) { } }");
    assert!(e.contains("loop"), "{e}");
    let e = err("function main(){ do { } while (1); }");
    assert!(e.contains("loop"), "{e}");
    // the top level of the file is limited too
    let e = err("while (true) {} function main(){}");
    assert!(e.contains("loop"), "{e}");
}

#[test]
fn runaway_recursion_is_bounded() {
    let e = err("function f(n){ return f(n + 1) + 1; } function main(){ f(0); }");
    assert!(e.contains("too deeply"), "{e}");
    let e = err("function main(){ const o = {}; o.a = () => o.a(); o.a(); }");
    assert!(e.contains("too deeply"), "{e}");
    // ordinary deep recursion still works
    let v = ok("function d(n){ return n === 0 ? 0 : 1 + d(n - 1); } function main(){ Logger.log(d(200)); }");
    assert_eq!(logs(&v), ["200"]);
}

#[test]
fn a_loop_in_a_loop_in_the_gas_api_is_still_bounded_by_the_write_cap() {
    let e = err("function main(){ const s = SpreadsheetApp.getActiveSheet(); for (let r = 1; r <= 1000; r++) for (let c = 1; c <= 400; c++) s.getRange(r, c).setValue(1); }");
    assert!(e.contains("more than 300000 cells"), "{e}");
}

#[test]
fn a_huge_snapshot_or_source_is_refused() {
    let big = format!("{{\"active\":\"A\",\"tabs\":[{{\"name\":\"A\",\"rows\":0,\"cols\":0,\"cells\":[],\"pad\":\"{}\"}}]}}", "x".repeat(MAX_SNAPSHOT_BYTES));
    let v: Value = serde_json::from_str(&run(&big, "function main(){}", "main", "{}")).unwrap();
    assert_eq!(v["ok"], false);
    assert!(v["error"].as_str().unwrap().contains("too large"));
    let v: Value = serde_json::from_str(&run(&snap(), &format!("// {}\nfunction main(){{}}", "x".repeat(MAX_SOURCE_BYTES)), "main", "{}")).unwrap();
    assert!(v["error"].as_str().unwrap().contains("256 KB"));
    // a snapshot that is not JSON or not the right shape does not crash the engine
    for junk in ["", "null", "[]", "{\"tabs\": 5}", "{\"tabs\": [null]}", "{\"tabs\": [{\"name\": 1, \"cells\": [[1]]}]}"] {
        let v: Value = serde_json::from_str(&run(junk, "function main(){}", "main", "{}")).unwrap();
        assert!(v.get("ok").is_some(), "{junk}");
    }
}

#[test]
fn unsupported_services_say_so_clearly() {
    for call in ["UrlFetchApp.fetch('https://example.com')", "GmailApp.sendEmail('a@b.c', 's', 'b')", "DriveApp.getFiles()", "PropertiesService.getScriptProperties()", "SpreadsheetApp.openById('x')", "SpreadsheetApp.getUi()", "Utilities.sleep(10)", "Session.getActiveUser()", "CacheService.getScriptCache()", "LockService.getScriptLock()", "SpreadsheetApp.getActiveSheet().getRange('A1').setBackground('red')", "fetch('https://example.com')", "setTimeout(function(){}, 1)", "ScriptApp.newTrigger('x')", "MailApp.sendEmail('x')"] {
        let e = err(&format!("function main(){{ {call}; }}"));
        assert!(e.contains("is not available in Evolve Grid"), "{call}: {e}");
        assert!(e.starts_with("Exception: "), "{call}: {e}");
    }
    // no way to the host
    let v = ok("function main(){ Logger.log([typeof require, typeof process, typeof window, typeof document, typeof XMLHttpRequest === 'function', typeof globalThis.__input, typeof WebAssembly, typeof SharedArrayBuffer].join(' ')); }");
    assert!(logs(&v)[0].starts_with("undefined undefined undefined undefined true undefined"), "{:?}", logs(&v));
}

#[test]
fn errors_carry_line_numbers() {
    let v = go("function main(){\n  var x = 1;\n  null.foo;\n}");
    assert_eq!(v["line"], 3, "{v}");
    let v = go("function main(){\n  var x = 1 +;\n}");
    assert_eq!(v["line"], 2, "{v}");
    assert!(v["error"].as_str().unwrap().contains("SyntaxError"));
    // an error raised inside the Apps Script API points at the script's own line, not at the API
    let v = go("function main(){\n\n  SpreadsheetApp.getActiveSheet().getRange(0, 0);\n}");
    assert_eq!(v["line"], 3, "{v}");
    assert!(v["error"].as_str().unwrap().starts_with("Exception: "));
    let v = go("function main(){\n\n\n  UrlFetchApp.fetch('x');\n}");
    assert_eq!(v["line"], 4, "{v}");
    let v = go("function main(){\n  throw new Error('boom');\n}");
    assert_eq!(v["line"], 2);
    assert!(v["error"].as_str().unwrap().contains("boom"));
    let v = go("function other(){}");
    assert!(v["error"].as_str().unwrap().contains("no function named main"));
}

#[test]
fn logs_from_logger_and_console_keep_order_and_are_capped() {
    let v = ok("function main(){ Logger.log('a'); console.log('b', 2, {c: 1}); console.warn('w'); Logger.log('%s-%s', 'x', 'y'); Logger.log(Logger.getLog().split('\\n').length); }");
    assert_eq!(logs(&v), ["a", "b 2 {\"c\":1}", "warning: w", "x-y", "4"]);
    let v = ok("function main(){ for (let i = 0; i < 5000; i++) Logger.log('line ' + i); }");
    let l = logs(&v);
    assert_eq!(l.len(), 2001);
    assert_eq!(l[2000], "[log truncated]");
}

#[test]
fn the_log_is_capped_outside_the_script_realm_too() {
    // The prelude's limits run inside the script's own realm: a script that replaces JSON.stringify hands back any log it
    // likes. run() bounds it again: text lines only, at most 2,000 lines and 256 KB, then "[log truncated]".
    let swap = |logs: &str| format!("function main(){{ const real = JSON.stringify; JSON.stringify = function (o) {{ o.logs = {logs}; return real(o); }}; }}");
    let v = ok(&swap("Array.from({ length: 50000 }, (_, i) => 'line ' + i).concat([7, null, { a: 1 }])"));
    let l = v["logs"].as_array().unwrap();
    assert_eq!(l.len(), 2001);
    assert!(l.iter().all(Value::is_string), "strings only");
    assert_eq!((l[0].as_str().unwrap(), l[2000].as_str().unwrap()), ("line 0", "[log truncated]"));
    let v = ok(&swap("['x'.repeat(200000), 'y'.repeat(100000), 'z']"));
    assert_eq!(logs(&v).iter().map(String::len).collect::<Vec<_>>(), [200000, "[log truncated]".len()]);
    let v = ok(&swap("[5, 'a', ['b'], 'c']"));
    assert_eq!(logs(&v), ["a", "c"]);
    let v = ok(&swap("'not a list'"));
    assert_eq!(v["logs"], json!([]));
    // what the prelude itself returns is unchanged (see the test above)
    let v = ok("function main(){ for (let i = 0; i < 5000; i++) Logger.log('line ' + i); }");
    assert_eq!(logs(&v).len(), 2001);
    // the error text a script chooses is bounded too
    let e = err("function main(){ throw new Error('e'.repeat(100000)); }");
    assert!(e.chars().count() <= 2003, "{} characters", e.chars().count());
}

#[test]
fn an_oversized_result_is_refused_before_it_is_read() {
    // finish() runs in the script's own realm: a script that replaces JSON.stringify can hand back text of any size.
    // More than the most the sheet accepts (64 MB of writes, plus the longest log) is refused before it is read.
    // 72 MiB of text, joined from pieces (repeat counts towards the loop limit)
    let src = r#"function main(){ const k = 'x'.repeat(9 * 1024 * 1024), big = k + k + k + k + k + k + k + k; JSON.stringify = () => '{"logs":[],"error":null,"ops":["' + big + '"]}'; }"#;
    let out = run(&snap(), src, "main", "{}");
    assert!(out.len() < 10_000, "{} bytes handed back", out.len());
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!((&v["ok"], &v["ops"]), (&json!(false), &json!([])));
    assert!(v["error"].as_str().unwrap().contains("larger than 64 MB"), "{v}");
    // a result that is not text is refused too: turning it into text would run the script's own toString
    let e = err(r#"function main(){ JSON.stringify = () => ({ toString() { return '{"logs":["from toString"],"ops":[],"error":null}'; } }); }"#);
    assert!(e.contains("could not be collected"), "{e}");
}

#[test]
fn logs_survive_an_error() {
    let v = go("function main(){ Logger.log('before'); null.x; }");
    assert_eq!(logs(&v), ["before"]);
}

#[test]
fn the_clock_and_random_come_from_the_host() {
    let v = ok("function main(){ Logger.log(new Date().getTime()); Logger.log(Math.random() === Math.random()); }");
    assert_eq!(logs(&v)[0], "1700000000000");
    assert_eq!(logs(&v)[1], "false");
}

#[test]
fn function_picker_lists_top_level_functions() {
    let v: Value = serde_json::from_str(&functions("function onOpen() {}\nfunction b(){}\nfunction hidden_(){}\nfunction main(){ function inner(){} }\nvar x = 1;\nconst f = () => 1;")).unwrap();
    assert_eq!(v["functions"], json!(["b", "main", "onOpen"]), "{v}");
    let v: Value = serde_json::from_str(&functions("function (")).unwrap();
    assert_eq!(v["ok"], false);
    // top level code that uses the API does not break the listing
    let v: Value = serde_json::from_str(&functions("var s = SpreadsheetApp.getActiveSpreadsheet().getActiveSheet();\nfunction go(){}")).unwrap();
    assert_eq!(v["functions"], json!(["go"]));
    // a function name is a plain identifier
    let v: Value = serde_json::from_str(&run(&snap(), "function main(){}", "main(); evil", "{}")).unwrap();
    assert_eq!(v["ok"], false);
}

#[test]
fn listing_functions_runs_none_of_the_script() {
    // an endless loop at the top level: the list comes back at once (running it would spin 20 million times and fail)
    let t0 = std::time::Instant::now();
    let v: Value = serde_json::from_str(&functions("while (true) {}\nfunction a() {}")).unwrap();
    assert_eq!((&v["ok"], &v["functions"]), (&json!(true), &json!(["a"])), "{v}");
    assert!(t0.elapsed().as_secs() < 2, "listing took {:?}", t0.elapsed());
    // top level code with an effect the listing would see (it throws) does not run
    let v: Value = serde_json::from_str(&functions("throw new Error('top level ran');\nfunction b() {}")).unwrap();
    assert_eq!((&v["ok"], &v["functions"]), (&json!(true), &json!(["b"])), "{v}");
    assert!(!v.to_string().contains("top level ran"));
    // so functions made only by running code are not listed: declarations and `var name = function` are
    let v: Value = serde_json::from_str(&functions(
        "globalThis.made = function () {};\neval('function viaEval() {}');\nfunction c() {}\nvar d = function () {};\nvar e = () => 1, n = 2;\nlet f = function () {};\nif (true) { function g() {} }\nfunction c() {}",
    ))
    .unwrap();
    assert_eq!(v["functions"], json!(["c", "d", "e"]), "{v}");
    // a syntax error still says where
    let v: Value = serde_json::from_str(&functions("function a() {}\nfunction (")).unwrap();
    assert_eq!((&v["ok"], &v["line"]), (&json!(false), &json!(2)), "{v}");
    assert!(v["error"].as_str().unwrap().starts_with("SyntaxError: "), "{v}");
    // a run still runs the top level first, as Apps Script does
    let v = go("Logger.log('top'); function main(){ Logger.log('main'); }");
    assert_eq!(logs(&v), ["top", "main"]);
}

#[test]
fn script_cannot_forge_ops_through_the_api_surface() {
    // writes are only what the API recorded: shadowing the API in the script changes nothing the host trusts
    let v = ok("function main(){ SpreadsheetApp.getActiveSheet().getRange('A1').setValue('real'); SpreadsheetApp = null; }");
    assert_eq!(v["ops"], json!([{ "op": "set", "tab": "Data", "r": 0, "c": 0, "data": [["real"]] }]));
}

#[test]
fn nested_loops_each_get_their_own_budget_so_the_worker_timeout_is_the_backstop() {
    // documented limit: the iteration cap is per loop, so many short inner loops are not stopped by it
    // (the host's 30 second timeout and worker.terminate() are). Here the outer loop is the one that trips.
    let e = err("function main(){ for (;;) { for (let i = 0; i < 10; i++) {} } }");
    assert!(e.contains("loop ran more than"), "{e}");
}
