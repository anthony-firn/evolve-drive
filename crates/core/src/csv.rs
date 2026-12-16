//! Delimited text (CSV, TSV) reading and writing. RFC 4180 style quoting.

/// Splits text into rows of fields. Quotes may contain delimiters, newlines and doubled quotes.
pub fn parse(text: &str, delim: char) -> Vec<Vec<String>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut any = false; // something seen on this line
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        if quoted {
            if c == '"' {
                if it.peek() == Some(&'"') {
                    it.next();
                    field.push('"');
                } else {
                    quoted = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if field.is_empty() => {
                quoted = true;
                any = true;
            }
            c if c == delim => {
                row.push(std::mem::take(&mut field));
                any = true;
            }
            '\r' => {}
            '\n' => {
                if any || !field.is_empty() || !row.is_empty() {
                    row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut row));
                } else {
                    rows.push(vec![]); // blank line
                }
                any = false;
            }
            c => {
                field.push(c);
                any = true;
            }
        }
    }
    if any || !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

fn quote(f: &str, delim: char) -> String {
    if f.contains(delim) || f.contains('"') || f.contains('\n') || f.contains('\r') {
        format!("\"{}\"", f.replace('"', "\"\""))
    } else {
        f.to_string()
    }
}

/// Spreadsheet programs run text that starts with `=`, `+`, `-`, `@`, a tab or a carriage return as a
/// formula when a CSV file is opened. For files that leave the app, such values get a leading `'`
/// (the convention Excel and Sheets read as "text"). Plain numbers, including signed and formatted
/// ones like `-5`, `+3.2`, `-$1,234.50` or `1e-9`, are left alone.
pub fn neutralize(f: &str) -> String {
    let risky = matches!(f.chars().next(), Some('=' | '+' | '-' | '@' | '\t' | '\r'));
    if !risky || looks_numeric(f) {
        return f.to_string();
    }
    format!("'{f}")
}

fn looks_numeric(f: &str) -> bool {
    let b = f.strip_prefix(['+', '-']).unwrap_or(f);
    let (mantissa, exp) = match b.find(['e', 'E']) {
        Some(i) => (&b[..i], Some(&b[i + 1..])),
        None => (b, None),
    };
    let exp_ok = exp.map(|e| { let d = e.strip_prefix(['+', '-']).unwrap_or(e); !d.is_empty() && d.bytes().all(|c| c.is_ascii_digit()) }).unwrap_or(true);
    exp_ok && mantissa.chars().any(|c| c.is_ascii_digit()) && mantissa.chars().all(|c| c.is_ascii_digit() || ".,$%€£¥ ".contains(c))
}

pub fn write(rows: &[Vec<String>], delim: char) -> String {
    let mut out = String::new();
    for r in rows {
        let line: Vec<String> = r.iter().map(|f| quote(f, delim)).collect();
        out.push_str(&line.join(&delim.to_string()));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_with_quotes() {
        let rows = vec![
            vec!["a".to_string(), "b,c".into(), "say \"hi\"".into()],
            vec!["line\nbreak".into(), "".into(), "x".into()],
        ];
        let text = write(&rows, ',');
        assert_eq!(parse(&text, ','), rows);
        let tsv = write(&rows, '\t');
        assert_eq!(parse(&tsv, '\t'), rows);
        assert_eq!(parse("a,b\r\n1,2", ','), vec![vec!["a", "b"], vec!["1", "2"]]);
    }

    #[test]
    fn exported_text_cannot_become_a_formula() {
        for bad in ["=1+1", "@SUM(A1)", "+cmd|' /C calc'!A0", "-2+3", "=HYPERLINK(\"http://x\")", "\tx", "\rx", "-", "+", "-abc", "=+="] {
            assert!(neutralize(bad).starts_with('\''), "{bad:?}");
        }
        for ok in ["-5", "+3.2", "-$1,234.50", "1e-9", "-1.5E+10", "42", "hello", "", "$13.50", "-12%"] {
            assert_eq!(neutralize(ok), ok, "{ok:?}");
        }
    }
}
