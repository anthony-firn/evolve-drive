//! Google Apps Script compatible scripting for Evolve Grid.
//!
//! The Boa JavaScript engine runs a script against a bounded snapshot of the spreadsheet and returns the log and the
//! list of writes the script made (see `evolve_drive_core::sheet::scripts` for how they are validated and applied).
//! There are no native functions here: the script sees only the ECMAScript built-ins and the Google Apps Script style
//! API written in `prelude.js`. No network, no clock of its own (the host passes the time), no storage, no keys.
//!
//! Built as its own wasm (loaded only when Scripts is used) and run inside a Web Worker.

use boa_engine::{
    ast::{declaration::Binding, expression::Identifier, scope::Scope, Declaration, Expression, Statement, StatementListItem},
    context::time::FixedClock,
    interner::{Interner, ToInternedString},
    js_string,
    object::builtins::JsFunction,
    parser::Parser,
    property::Attribute,
    Context, JsError, JsValue, Source,
};
use serde_json::{json, Value};
use std::rc::Rc;

const PRELUDE: &str = include_str!("prelude.js");

/// Most iterations of any one loop, and deepest call stack, before the run stops with an error.
pub const LOOP_LIMIT: u64 = 20_000_000;
pub const RECURSION_LIMIT: usize = 400;
pub const STACK_LIMIT: usize = 10 * 1024;
/// Largest snapshot and source accepted.
pub const MAX_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_SOURCE_BYTES: usize = 256 * 1024;
/// Most log lines and bytes a run hands back, and the longest error text. The prelude keeps the same log limits, but
/// it runs inside the script's own realm, where the script can replace what the prelude uses (`JSON.stringify`, array
/// methods): so the limits are enforced again here, on the trusted side.
pub const MAX_LOG_LINES: usize = 2_000;
pub const MAX_LOG_BYTES: usize = 256 * 1024;
pub const MAX_ERROR_CHARS: usize = 2_000;
const LOG_CUT: &str = "[log truncated]";
/// Most writes a run may hand back, as JSON text: the most the sheet accepts (`MAX_SCRIPT_OPS_JSON` in the core crate).
pub const MAX_OPS_JSON: usize = 64 * 1024 * 1024;
/// Longest text accepted from the prelude's `finish`: the writes, the longest log escaped as JSON (at most 6 bytes a
/// character) and room for the error text. A longer one is refused before it is read.
const MAX_RESULT_JSON: usize = MAX_OPS_JSON + 6 * MAX_LOG_BYTES + 64 * 1024;
const UNCOLLECTED: &str = "the script's changes could not be collected";

fn fail(msg: impl Into<String>) -> String {
    json!({ "ok": false, "error": msg.into(), "line": null, "logs": [], "ops": [] }).to_string()
}

/// Where in the user's source an error happened: the first `<anonymous>:LINE` style position in a stack text.
fn line_of(stack: &str) -> Option<u64> {
    for l in stack.lines() {
        if l.contains("__prelude__") {
            continue;
        }
        // frames look like "at name (file:line:col)" or "at file:line:col"
        let tail = l.trim_end_matches(')');
        let mut it = tail.rsplitn(3, ':');
        let (_col, line) = (it.next()?, it.next()?);
        if let Ok(n) = line.trim().parse::<u64>() {
            return Some(n);
        }
    }
    None
}

fn syntax_line(text: &str) -> Option<u64> {
    let i = text.find("at line ")? + 8;
    text[i..].split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

fn describe(e: JsError, ctx: &mut Context) -> (String, Option<u64>) {
    let text = e.to_string();
    if text.contains("maximum number of iteration loops") {
        return (format!("Script stopped: a loop ran more than {LOOP_LIMIT} times (an endless loop?)"), line_of(&text));
    }
    if text.contains("maximum number of recursive calls") || text.contains("stack size") {
        return ("Script stopped: functions called each other too deeply (endless recursion?)".to_string(), line_of(&text));
    }
    if let Ok(v) = e.into_opaque(ctx) {
        if let Some(o) = v.as_object() {
            let get = |ctx: &mut Context, k: &str| o.get(boa_engine::JsString::from(k), ctx).ok().filter(|v| !v.is_undefined());
            let name = get(ctx, "name").and_then(|v| v.as_string().map(|s| s.to_std_string_escaped())).unwrap_or_default();
            let msg = get(ctx, "message").and_then(|v| v.as_string().map(|s| s.to_std_string_escaped())).unwrap_or_default();
            let stack = get(ctx, "stack").and_then(|v| v.as_string().map(|s| s.to_std_string_escaped())).unwrap_or_default();
            let line = line_of(&stack).or_else(|| line_of(&msg)).or_else(|| syntax_line(&msg));
            let msg = msg.lines().next().unwrap_or_default().to_string();
            let head = if name.is_empty() || name == "Exception" || msg.starts_with(&format!("{name}:")) { msg } else { format!("{name}: {msg}") };
            if !head.is_empty() {
                return (head, line);
            }
        }
    }
    (text.lines().next().unwrap_or_default().to_string(), line_of(&text).or_else(|| syntax_line(&text)))
}

/// A context with the limits set, the prelude evaluated and the snapshot loaded. Returns it with the prelude's `finish`.
fn start(snapshot_json: &str, opts: &Value) -> Result<(Context, JsFunction), String> {
    if snapshot_json.len() > MAX_SNAPSHOT_BYTES {
        return Err("the spreadsheet is too large to give to a script".into());
    }
    let now = opts.get("now").and_then(Value::as_i64).unwrap_or(0);
    let mut ctx = Context::builder().clock(Rc::new(FixedClock::from_millis(now.max(0) as u64))).build().expect("context");
    {
        let l = ctx.runtime_limits_mut();
        l.set_loop_iteration_limit(LOOP_LIMIT);
        l.set_recursion_limit(RECURSION_LIMIT);
        l.set_stack_size_limit(STACK_LIMIT);
        l.set_backtrace_limit(20);
    }
    let input = json!({ "snapshot": snapshot_json, "options": opts }).to_string();
    let _ = ctx.register_global_property(js_string!("__input"), boa_engine::JsString::from(input.as_str()), Attribute::CONFIGURABLE);
    let api = match ctx.eval(Source::from_bytes(PRELUDE).with_path(std::path::Path::new("__prelude__"))) {
        Ok(v) => v,
        Err(e) => return Err(format!("script engine: {}", describe(e, &mut ctx).0)),
    };
    let finish = api.as_object().and_then(|o| o.get(js_string!("finish"), &mut ctx).ok());
    match finish.as_ref().and_then(|f| f.as_object()).and_then(JsFunction::from_object) {
        Some(f) => Ok((ctx, f)),
        None => Err("script engine failed to start".into()),
    }
}

/// The log as the page gets it: text lines only, at most `MAX_LOG_LINES` lines and `MAX_LOG_BYTES` bytes, then one
/// "[log truncated]" line. Anything that is not a list gives an empty log.
fn bounded_logs(v: &Value) -> Value {
    let (mut out, mut bytes) = (Vec::new(), 0);
    for t in v.as_array().into_iter().flatten().filter_map(Value::as_str) {
        if out.len() >= MAX_LOG_LINES || bytes + t.len() > MAX_LOG_BYTES {
            out.push(LOG_CUT);
            break;
        }
        bytes += t.len();
        out.push(t);
    }
    json!(out)
}

/// An error text chosen by the script (what it throws) cut to `MAX_ERROR_CHARS` characters.
fn bounded_error(msg: String) -> String {
    if msg.chars().count() <= MAX_ERROR_CHARS {
        return msg;
    }
    msg.chars().take(MAX_ERROR_CHARS).chain("...".chars()).collect()
}

fn options(options_json: &str) -> Value {
    serde_json::from_str(options_json).ok().filter(Value::is_object).unwrap_or_else(|| json!({}))
}

fn valid_ident(n: &str) -> bool {
    !n.is_empty() && n.len() <= 100 && !n.starts_with(|c: char| c.is_ascii_digit()) && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// Runs `function` of `source` against `snapshot_json`.
///
/// `options_json`: `{"now": ms since epoch, "seed": number, "name": spreadsheet name}` (all optional).
/// Returns JSON `{ok, error, line, logs: [text], ops: [...]}`. On an error `ops` is empty and nothing may be applied.
pub fn run(snapshot_json: &str, source: &str, function: &str, options_json: &str) -> String {
    if source.len() > MAX_SOURCE_BYTES {
        return fail("the script is larger than 256 KB");
    }
    if !valid_ident(function) {
        return fail("that is not a function name");
    }
    let (mut ctx, finish) = match start(snapshot_json, &options(options_json)) {
        Ok(x) => x,
        Err(e) => return fail(e),
    };
    let mut error: Option<(String, Option<u64>)> = None;
    match ctx.eval(Source::from_bytes(source)) {
        Err(e) => error = Some(describe(e, &mut ctx)),
        Ok(_) => {
            // `function`, `let` and `const` declarations are all found by name here (a validated identifier)
            let lookup = format!("typeof {function} === 'function' ? {function} : null");
            match ctx.eval(Source::from_bytes(lookup.as_str())) {
                Ok(f) => match f.as_object().and_then(JsFunction::from_object) {
                    Some(f) => {
                        if let Err(e) = f.call(&JsValue::undefined(), &[], &mut ctx) {
                            error = Some(describe(e, &mut ctx));
                        }
                    }
                    None => error = Some((format!("There is no function named {function} in this script."), None)),
                },
                Err(_) => error = Some((format!("There is no function named {function} in this script."), None)),
            }
        }
    }
    // the run's own end: the prelude checks its limits and returns the log and the writes (as JSON text). It runs in
    // the script's realm, so what comes back is checked here: text only (anything else would run the script's own
    // toString), and no longer than the most a run may hand back, before it is read.
    let too_large = || format!("the script's changes are larger than {} MB, the most a run may hand back", MAX_OPS_JSON >> 20);
    let collected = match finish.call(&JsValue::undefined(), &[], &mut ctx) {
        Ok(v) => match v.as_string() {
            Some(t) if t.len() > MAX_RESULT_JSON => Err(too_large()), // UTF-16 units: never more than its UTF-8 bytes
            Some(t) => {
                let t = t.to_std_string_escaped();
                if t.len() > MAX_RESULT_JSON {
                    Err(too_large())
                } else {
                    serde_json::from_str::<Value>(&t).map_err(|_| UNCOLLECTED.to_string())
                }
            }
            None => Err(UNCOLLECTED.to_string()),
        },
        Err(_) => Err(UNCOLLECTED.to_string()),
    };
    let (logs, ops, finish_error) = match collected {
        Ok(mut o) => {
            let ops = o.get_mut("ops").map(Value::take).unwrap_or(Value::Null); // taken, not copied
            (bounded_logs(&o["logs"]), ops, o["error"].as_str().map(str::to_string))
        }
        Err(e) => (json!([]), json!([]), Some(e)),
    };
    if error.is_none() {
        if let Some(e) = finish_error {
            error = Some((e, None));
        }
    }
    match error {
        Some((msg, line)) => json!({ "ok": false, "error": bounded_error(msg), "line": line, "logs": logs, "ops": [] }).to_string(),
        None => json!({ "ok": true, "error": null, "line": null, "logs": logs, "ops": ops }).to_string(),
    }
}

/// The names of the functions the script declares at its top level (those ending in `_` are private, as in Apps Script):
/// `function name() {}` and `var name = function () {}` or `var name = () => {}`.
/// Found by parsing only: nothing of the script runs (a script runs only on an explicit Run).
/// Returns `{ok: true, functions: [...]}` or `{ok: false, error, line}` for a syntax error.
pub fn functions(source: &str) -> String {
    if source.len() > MAX_SOURCE_BYTES {
        return fail("the script is larger than 256 KB");
    }
    let mut interner = Interner::default();
    let script = match Parser::new(Source::from_bytes(source)).parse_script(&Scope::new_global(), &mut interner) {
        Ok(s) => s,
        Err(e) => {
            let text = e.to_string();
            let msg = text.lines().next().unwrap_or_default();
            return json!({ "ok": false, "error": format!("SyntaxError: {msg}"), "line": syntax_line(&text), "functions": [] }).to_string();
        }
    };
    let name = |id: Identifier| id.to_interned_string(&interner);
    let mut out: Vec<String> = Vec::new();
    for item in script.statements().statements() {
        match item {
            StatementListItem::Declaration(d) => {
                if let Declaration::FunctionDeclaration(f) = d.as_ref() {
                    out.push(name(f.name()));
                }
            }
            StatementListItem::Statement(st) => {
                if let Statement::Var(v) = st.as_ref() {
                    for var in v.0.as_ref() {
                        if let (Binding::Identifier(id), Some(Expression::FunctionExpression(_) | Expression::ArrowFunction(_))) = (var.binding(), var.init()) {
                            out.push(name(*id));
                        }
                    }
                }
            }
        }
    }
    out.retain(|n| !n.ends_with('_') && valid_ident(n));
    out.sort();
    out.dedup();
    json!({ "ok": true, "error": null, "line": null, "functions": out }).to_string()
}

/// The browser side: `web/script-worker.js` calls these through wasm-bindgen.
mod bindings {
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen(js_name = runScript)]
    pub fn run_script(snapshot_json: &str, source: &str, function: &str, options_json: &str) -> String {
        super::run(snapshot_json, source, function, options_json)
    }
    #[wasm_bindgen(js_name = listFunctions)]
    pub fn list_functions(source: &str) -> String {
        super::functions(source)
    }
}

#[cfg(test)]
mod tests;
