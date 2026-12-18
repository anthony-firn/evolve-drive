//! What the formula bar needs from the formula engine: a tokenizer for syntax highlighting and the list
//! of supported functions for completion. Both come from IronCalc itself (its lexer and its function table),
//! so the editor and the engine never disagree about what a formula contains.
//!
//! Hostile input: formulas can come from other devices or imported files. Input over [`MAX_BYTES`] is not
//! tokenized at all, the number of tokens is capped, and nothing here indexes without a bound check.
//! Offsets in the output are UTF-16 code units, which is what JavaScript string indexes use.

use std::collections::HashSet;

use ironcalc_base::expressions::lexer::{Lexer, LexerMode};
use ironcalc_base::expressions::token::TokenType as T;
use ironcalc_base::language::{get_language, Language};
use ironcalc_base::locale::get_locale;
use serde::Serialize;

/// Formulas longer than this (in bytes) are shown as plain text.
pub const MAX_BYTES: usize = 64 * 1024;
const MAX_TOKENS: usize = 20_000;

/// What a piece of a formula is. The JSON name is the lowercase spelling.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A supported function name, as in `SUM(`.
    Fn,
    /// A function name the engine does not have (a spelling mistake, or a function not yet supported).
    Unknown,
    /// A cell or range reference on the same sheet: `A1`, `$B$2`, `C:C`, `3:5`, `A1:B9`.
    Ref,
    /// A reference with a sheet in front: `Sheet2!A1`, `'My sheet'!A1:B2`.
    Sheetref,
    /// A defined name, a table reference or a LET variable.
    Name,
    Num,
    Str,
    Bool,
    /// An error value such as `#REF!`, or text the lexer rejects (an unclosed quote, a stray character).
    Error,
    Op,
    /// `(`, `)`, `{` or `}`; carries a nesting depth.
    Paren,
    /// `,` or `;` between arguments or array items.
    Sep,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct Token {
    pub k: Kind,
    /// Start and end (exclusive), in UTF-16 units.
    pub s: u32,
    pub e: u32,
    /// Nesting depth of a bracket, counted from 0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d: Option<u32>,
    /// A bracket with no partner.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub u: bool,
    /// For references: first row, first column, last row, last column, zero based and ordered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r: Option<[u32; 4]>,
    /// For sheet-qualified references: the sheet name, unquoted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sh: Option<String>,
}

#[derive(Serialize, Debug)]
pub struct Tokens {
    /// True when the input was too long to tokenize; `t` is then empty.
    pub cap: bool,
    pub t: Vec<Token>,
}

fn env() -> Option<(&'static ironcalc_base::locale::Locale, &'static Language)> {
    Some((get_locale("en").ok()?, get_language("en").ok()?))
}

fn zero(v: i32) -> u32 {
    (v.max(1) - 1) as u32
}

/// Splits a formula (with or without the leading `=`) into tokens. Never panics; whitespace is not a token.
pub fn tokenize(text: &str) -> Tokens {
    if text.len() > MAX_BYTES {
        return Tokens { cap: true, t: Vec::new() };
    }
    let Some((locale, language)) = env() else { return Tokens { cap: false, t: Vec::new() } };
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    // char index -> UTF-16 offset
    let mut u16at = Vec::with_capacity(n + 1);
    let mut acc = 0u32;
    for c in &chars {
        u16at.push(acc);
        acc += c.len_utf16() as u32;
    }
    u16at.push(acc);

    let mut lx = Lexer::new(text, LexerMode::A1, locale, language);
    let mut out: Vec<Token> = Vec::new();
    let mut open: Vec<(usize, char)> = Vec::new(); // index into out, the opening char
    let mut bare: HashSet<String> = HashSet::new(); // names used as values (LET variables, LAMBDA parameters)
    let mut prev = 0usize;
    let tok = |k: Kind, s: usize, e: usize| Token { k, s: u16at[s], e: u16at[e], d: None, u: false, r: None, sh: None };
    loop {
        let tk = lx.next_token();
        if matches!(tk, T::EOF) {
            break;
        }
        let end = (lx.get_position().max(0) as usize).min(n);
        if end <= prev {
            // the lexer did not move: the rest is not something we can read
            let mut s = prev;
            while s < n && chars[s].is_whitespace() { s += 1; }
            if s < n { out.push(tok(Kind::Error, s, n)); }
            break;
        }
        let mut start = prev;
        while start < end && chars[start].is_whitespace() { start += 1; }
        if start >= end { prev = end; continue; }
        if out.len() >= MAX_TOKENS {
            out.push(tok(Kind::Error, start, n));
            break;
        }
        let mut t = tok(Kind::Op, start, end);
        let range = |sheet: &Option<String>, l: &ironcalc_base::expressions::types::ParsedReference, r: &ironcalc_base::expressions::types::ParsedReference| {
            let (r0, r1) = (zero(l.row).min(zero(r.row)), zero(l.row).max(zero(r.row)));
            let (c0, c1) = (zero(l.column).min(zero(r.column)), zero(l.column).max(zero(r.column)));
            (if sheet.is_some() { Kind::Sheetref } else { Kind::Ref }, [r0, c0, r1, c1])
        };
        match &tk {
            T::Ident(name) => {
                if chars.get(end) == Some(&'(') {
                    if language.functions.lookup(name).is_some() {
                        t.k = Kind::Fn;
                    } else if bare.contains(&name.to_uppercase()) {
                        t.k = Kind::Name; // a LAMBDA or LET name being called
                    } else {
                        t.k = Kind::Unknown;
                    }
                } else {
                    bare.insert(name.to_uppercase());
                    t.k = Kind::Name;
                }
            }
            T::Reference { sheet, row, column, .. } => {
                let p = ironcalc_base::expressions::types::ParsedReference { column: *column, row: *row, absolute_column: false, absolute_row: false };
                let (k, r) = range(sheet, &p, &p);
                t.k = k; t.r = Some(r); t.sh = sheet.clone();
            }
            T::Range { sheet, left, right } => {
                let (k, r) = range(sheet, left, right);
                t.k = k; t.r = Some(r); t.sh = sheet.clone();
            }
            T::StructuredReference { .. } => t.k = Kind::Name,
            T::Number(_) => t.k = Kind::Num,
            T::String(_) => t.k = Kind::Str,
            T::Boolean(_) => t.k = Kind::Bool,
            T::Error(_) => t.k = Kind::Error,
            T::Illegal(_) => t.k = Kind::Error,
            T::Comma | T::Semicolon => t.k = Kind::Sep,
            T::LeftParenthesis | T::LeftBrace => {
                t.k = Kind::Paren;
                t.d = Some(open.len() as u32);
                open.push((out.len(), if matches!(tk, T::LeftParenthesis) { '(' } else { '{' }));
            }
            T::RightParenthesis | T::RightBrace => {
                t.k = Kind::Paren;
                let want = if matches!(tk, T::RightParenthesis) { '(' } else { '{' };
                if open.last().map(|o| o.1) == Some(want) {
                    open.pop();
                    t.d = Some(open.len() as u32);
                } else {
                    t.u = true;
                    t.d = Some(open.len() as u32);
                }
            }
            _ => t.k = Kind::Op,
        }
        out.push(t);
        prev = end;
    }
    for (i, _) in open {
        if let Some(t) = out.get_mut(i) { t.u = true; }
    }
    Tokens { cap: false, t: out }
}

pub fn tokens_json(text: &str) -> String {
    serde_json::to_string(&tokenize(text)).unwrap_or_else(|_| "{\"cap\":false,\"t\":[]}".into())
}

/// The names of every function the engine can calculate, upper case and sorted.
pub fn function_names() -> Vec<String> {
    let Some((_, language)) = env() else { return Vec::new() };
    let mut v: Vec<String> = crate::formula_names::all(&language.functions)
        .into_iter()
        .filter(|n| !n.is_empty() && language.functions.lookup(n).is_some())
        .map(|n| n.to_uppercase())
        .collect();
    v.sort();
    v.dedup();
    v
}

pub fn function_names_json() -> String {
    serde_json::to_string(&function_names()).unwrap_or_else(|_| "[]".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(f: &str) -> Vec<(Kind, String)> {
        let u: Vec<u16> = f.encode_utf16().collect();
        tokenize(f).t.iter().map(|t| (t.k, String::from_utf16_lossy(&u[t.s as usize..t.e as usize]))).collect()
    }
    fn only(f: &str) -> Token {
        let mut t = tokenize(f).t;
        assert_eq!(t.len(), 1, "{f}: {t:?}");
        t.remove(0)
    }

    #[test]
    fn every_token_kind() {
        let k = kinds("=IF(A1>=10, \"big\", TRUE)+SUM({1,2;3,4})*NOPE(1)%&#REF!^Sheet2!B2+total");
        let has = |kind: Kind, text: &str| assert!(k.contains(&(kind, text.to_string())), "{kind:?} {text} in {k:?}");
        has(Kind::Fn, "IF");
        has(Kind::Fn, "SUM");
        has(Kind::Ref, "A1");
        has(Kind::Op, ">=");
        has(Kind::Num, "10");
        has(Kind::Str, "\"big\"");
        has(Kind::Bool, "TRUE");
        has(Kind::Sep, ",");
        has(Kind::Sep, ";");
        has(Kind::Paren, "(");
        has(Kind::Paren, "{");
        has(Kind::Unknown, "NOPE");
        has(Kind::Error, "#REF!");
        has(Kind::Sheetref, "Sheet2!B2");
        has(Kind::Name, "total");
        has(Kind::Op, "&");
        has(Kind::Op, "%");
        has(Kind::Op, "^");
        has(Kind::Op, "=");
    }

    #[test]
    fn references_a1_absolute_and_whole_lines() {
        assert_eq!(only("B3").r, Some([2, 1, 2, 1]));
        assert_eq!(only("$B$3").r, Some([2, 1, 2, 1]));
        assert_eq!(only("A1:C4").r, Some([0, 0, 3, 2]));
        assert_eq!(only("C4:A1").r, Some([0, 0, 3, 2]), "corners are ordered");
        let col = only("B:D");
        assert_eq!((col.k, col.r.map(|r| (r[1], r[3]))), (Kind::Ref, Some((1, 3))));
        assert_eq!(col.r.map(|r| r[0]), Some(0));
        assert!(col.r.map(|r| r[2]).unwrap() > 1_000_000);
        let row = only("3:5");
        assert_eq!((row.k, row.r.map(|r| (r[0], r[2]))), (Kind::Ref, Some((2, 4))));
        assert_eq!(row.r.map(|r| r[1]), Some(0));
        // R1C1 spellings are not A1 references
        assert_ne!(kinds("R1C1")[0].0, Kind::Ref);
    }

    #[test]
    fn sheet_qualified_references_with_quotes() {
        let t = only("'My sheet'!A1:B2");
        assert_eq!((t.k, t.sh.as_deref(), t.r), (Kind::Sheetref, Some("My sheet"), Some([0, 0, 1, 1])));
        assert_eq!((t.s, t.e), (0, 16));
        let t = only("'It''s'!$C$5");
        assert_eq!((t.k, t.sh.as_deref(), t.r), (Kind::Sheetref, Some("It's"), Some([4, 2, 4, 2])));
        let t = only("Data!C:C");
        assert_eq!((t.k, t.sh.as_deref()), (Kind::Sheetref, Some("Data")));
    }

    #[test]
    fn strings_with_doubled_quotes() {
        let k = kinds("=\"say \"\"hi\"\"\"&A1");
        assert_eq!(k[1], (Kind::Str, "\"say \"\"hi\"\"\"".to_string()));
        assert_eq!(k[2].0, Kind::Op);
        assert_eq!(k[3].0, Kind::Ref);
        // a newline inside a string stays in the string
        assert_eq!(kinds("=\"a\nb\"")[1].0, Kind::Str);
    }

    #[test]
    fn brackets_have_depth_and_unmatched_ones_are_flagged() {
        let t = tokenize("=((1))+)").t;
        let p: Vec<_> = t.iter().filter(|t| t.k == Kind::Paren).map(|t| (t.d, t.u)).collect();
        assert_eq!(p, vec![(Some(0), false), (Some(1), false), (Some(1), false), (Some(0), false), (Some(0), true)]);
        let t = tokenize("=SUM(1,(2").t;
        let un: Vec<u32> = t.iter().filter(|t| t.u).map(|t| t.s).collect();
        assert_eq!(un, vec![4, 7]);
        // a brace does not close a parenthesis
        assert!(tokenize("=(1}").t.iter().filter(|t| t.k == Kind::Paren).all(|t| t.u));
    }

    #[test]
    fn newlines_and_indentation_are_whitespace() {
        let k = kinds("=IF(\n  A1>1,\n\t\"x\",\n  2\n)");
        assert_eq!(k.iter().map(|k| k.0).collect::<Vec<_>>(), vec![Kind::Op, Kind::Fn, Kind::Paren, Kind::Ref, Kind::Op, Kind::Num, Kind::Sep, Kind::Str, Kind::Sep, Kind::Num, Kind::Paren]);
    }

    #[test]
    fn offsets_are_utf16_units() {
        // the emoji takes two UTF-16 units and one char
        let t = tokenize("=\"😀\"&A1").t;
        assert_eq!((t[1].s, t[1].e), (1, 5));
        assert_eq!((t[3].s, t[3].e), (6, 8));
    }

    #[test]
    fn let_variables_called_like_functions_are_not_unknown() {
        let k = kinds("=LET(f,1,f(2))");
        assert_eq!(k.iter().filter(|k| k.0 == Kind::Unknown).count(), 0, "{k:?}");
    }

    #[test]
    fn hostile_input_never_panics_and_stays_in_bounds() {
        let nasty = [
            "", "=", "\"", "=\"abc", "=SUM(", "=)))", "=((((((", "='", "='unclosed!A1", "=#", "=#####", "=#REF", "=1.2.3", "=1e", "=1e+",
            "=A1:", "=:A1", "=!", "=$", "=$$$A$", "=A$", "=1:", "=3:A2", "='S'!3:", "={", "={1,", "=[", "=]", "=Table1[", "=Table1[[#This Row],[x]]",
            "=\u{0}", "=\u{feff}A1", "=\u{202e}A1", "=😀😀", "=é+ñ", "=\\", "=@A1", "=A1#", "=SUM(A1:A", "=1/0", "=-", "=%", "=\r\n\r\n",
            "=\"a\" \"b\"", "=_xlfn.CONCAT(A1)", "=LAMBDA(x,x)(1)", "=A1:OFFSET(A1,1,1)", "='", "=''''", "=A1A1", "=XFD1048577", "=ZZZZ1",
        ];
        for s in nasty {
            check(s);
        }
        let mut seed = 0x9E3779B97F4A7C15u64;
        let alphabet: Vec<char> = "=()\"' ,;:!$#%&^+-*/<>{}[]\\@.0123456789eEAZaz_\n\t😀é".chars().collect();
        for _ in 0..3000 {
            let len = {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (seed >> 33) as usize % 60
            };
            let s: String = (0..len)
                .map(|_| {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    alphabet[(seed >> 33) as usize % alphabet.len()]
                })
                .collect();
            check(&s);
        }
    }

    fn check(s: &str) {
        let u = s.encode_utf16().count() as u32;
        let t = tokenize(s);
        let mut at = 0;
        for k in &t.t {
            assert!(k.s >= at && k.s < k.e && k.e <= u, "bad span {k:?} in {s:?}");
            at = k.e;
        }
        let _ = tokens_json(s);
    }

    #[test]
    fn very_long_input() {
        // at the limit: tokenized, and fast
        let long = format!("={}", "1+".repeat(MAX_BYTES / 2 - 4));
        assert!(long.len() <= MAX_BYTES);
        let t = tokenize(&long);
        assert!(!t.cap);
        assert!(t.t.len() <= MAX_TOKENS + 1);
        // over the limit: plain text
        let over = "A".repeat(MAX_BYTES + 1);
        let t = tokenize(&over);
        assert!(t.cap && t.t.is_empty());
        assert_eq!(tokens_json(&over), "{\"cap\":true,\"t\":[]}");
        // nasty shapes at length
        for s in [format!("={}", "(".repeat(MAX_BYTES - 1)), format!("=\"{}", "x".repeat(MAX_BYTES - 3)), format!("={}", "#".repeat(8_000)), format!("={}", "'".repeat(MAX_BYTES - 1)), format!("={}", "A1:".repeat(20_000))] {
            check(&s);
        }
    }

    #[test]
    fn every_name_is_supported_and_none_is_missing() {
        let all = function_names();
        assert!(all.len() >= 480, "{}", all.len());
        for must in ["SUM", "IF", "VLOOKUP", "XLOOKUP", "INDEX", "MATCH", "TEXT", "ERROR.TYPE", "LAMBDA", "LET"] {
            assert!(all.contains(&must.to_string()), "{must}");
        }
        assert!(all.windows(2).all(|w| w[0] < w[1]), "sorted, no duplicates");
        assert!(all.len() <= crate::formula_names::FIELD_COUNT);
        let json = function_names_json();
        assert!(json.starts_with("[\"") && json.contains("\"SUM\""));
        // every function we list is one the lexer calls a function
        for name in ["SUM", "ERROR.TYPE", "sum"] {
            assert_eq!(kinds(&format!("={name}(1)"))[1].0, Kind::Fn, "{name}");
        }
        assert_eq!(kinds("=SUMM(1)")[1].0, Kind::Unknown);
    }

    /// The data table behind completion hints (web/formula-help.json) only describes functions the engine has.
    #[test]
    fn help_table_matches_the_engine() {
        let help: std::collections::BTreeMap<String, serde_json::Value> = serde_json::from_str(include_str!("../../../web/formula-help.json")).unwrap();
        let all = function_names();
        assert!(help.len() >= 80, "{}", help.len());
        for (name, v) in &help {
            assert!(all.contains(name), "{name} is not an engine function");
            assert!(v["a"].is_string() && v["d"].as_str().is_some_and(|d| !d.is_empty()), "{name}");
        }
    }
}
