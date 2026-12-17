//! A1 range parsing: `B2`, `A1:C10`, `A:C` (whole columns) and `2:5` (whole rows).

pub const MAX_ROWS: usize = 100_000;
pub const MAX_COLS: usize = 702;

/// A parsed range. `None` ends mean "to the last used row or column".
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Range {
    pub r0: usize,
    pub c0: usize,
    pub r1: Option<usize>,
    pub c1: Option<usize>,
}

fn col(s: &str) -> Result<usize, String> {
    if s.is_empty() || s.len() > 2 || !s.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(format!("bad column '{s}' (columns go from A to ZZ)"));
    }
    Ok(s.bytes().fold(0usize, |a, b| a * 26 + (b.to_ascii_uppercase() - b'A') as usize + 1) - 1)
}

fn row(s: &str) -> Result<usize, String> {
    let n: usize = s.parse().map_err(|_| format!("bad row '{s}'"))?;
    if n == 0 || n > MAX_ROWS {
        return Err(format!("row {n} is outside 1 to {MAX_ROWS}"));
    }
    Ok(n - 1)
}

/// A cell like `B2` -> (row, col), zero based.
pub fn parse_cell(s: &str) -> Result<(usize, usize), String> {
    let s = s.trim().replace('$', "");
    let split = s.find(|c: char| c.is_ascii_digit()).ok_or_else(|| format!("'{s}' is not a cell like B2"))?;
    let (l, d) = s.split_at(split);
    if l.is_empty() {
        return Err(format!("'{s}' is not a cell like B2"));
    }
    Ok((row(d)?, col(l)?))
}

enum Part {
    Cell(usize, usize),
    Col(usize),
    Row(usize),
}

fn part(s: &str) -> Result<Part, String> {
    let s = s.trim().replace('$', "");
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Ok(Part::Col(col(&s)?));
    }
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(Part::Row(row(&s)?));
    }
    let (r, c) = parse_cell(&s)?;
    Ok(Part::Cell(r, c))
}

pub fn parse(s: &str) -> Result<Range, String> {
    let s = s.trim();
    if s.contains('!') {
        return Err("give the tab in the 'tab' argument, not in the range".into());
    }
    let (a, b) = match s.split_once(':') {
        Some((a, b)) => (part(a)?, part(b)?),
        None => {
            return match part(s)? {
                Part::Cell(r, c) => Ok(Range { r0: r, c0: c, r1: Some(r), c1: Some(c) }),
                _ => Err(format!("'{s}' is not a cell or a range like A1:C10")),
            }
        }
    };
    let mut rg = match (a, b) {
        (Part::Cell(r0, c0), Part::Cell(r1, c1)) => Range { r0, c0, r1: Some(r1), c1: Some(c1) },
        (Part::Col(c0), Part::Col(c1)) => Range { r0: 0, c0, r1: None, c1: Some(c1) },
        (Part::Row(r0), Part::Row(r1)) => Range { r0, c0: 0, r1: Some(r1), c1: None },
        _ => return Err(format!("'{s}' is not a range like A1:C10, A:C or 2:5")),
    };
    // Corners may come in any order.
    if let Some(r1) = rg.r1 {
        if r1 < rg.r0 {
            rg.r1 = Some(rg.r0);
            rg.r0 = r1;
        }
    }
    if let Some(c1) = rg.c1 {
        if c1 < rg.c0 {
            rg.c1 = Some(rg.c0);
            rg.c0 = c1;
        }
    }
    Ok(rg)
}

impl Range {
    /// Zero-based, end-exclusive bounds `(r0, c0, r1, c1)`, open ends filled from the used size.
    pub fn bounds(&self, used_rows: usize, used_cols: usize) -> (usize, usize, usize, usize) {
        (self.r0, self.c0, self.r1.map(|r| r + 1).unwrap_or(used_rows.max(self.r0)), self.c1.map(|c| c + 1).unwrap_or(used_cols.max(self.c0)))
    }
}

pub fn cell_name(r: usize, c: usize) -> String {
    format!("{}{}", evolve_drive_core::sheet::col_name(c), r + 1)
}

/// `A1:C3` for a block, `A1` for a single cell.
pub fn range_name(r0: usize, c0: usize, r1: usize, c1: usize) -> String {
    if r1 <= r0 + 1 && c1 <= c0 + 1 {
        cell_name(r0, c0)
    } else {
        format!("{}:{}", cell_name(r0, c0), cell_name(r1.saturating_sub(1), c1.saturating_sub(1)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_and_blocks() {
        assert_eq!(parse("B2").unwrap(), Range { r0: 1, c0: 1, r1: Some(1), c1: Some(1) });
        assert_eq!(parse("a1:c10").unwrap(), Range { r0: 0, c0: 0, r1: Some(9), c1: Some(2) });
        assert_eq!(parse("$A$1:$B$2").unwrap(), parse("A1:B2").unwrap());
        assert_eq!(parse("C3:A1").unwrap(), parse("A1:C3").unwrap(), "reversed corners");
        assert_eq!(parse("AA1").unwrap().c0, 26);
        assert_eq!(parse("ZZ100000").unwrap(), Range { r0: 99_999, c0: 701, r1: Some(99_999), c1: Some(701) });
    }

    #[test]
    fn whole_columns_and_rows_fill_from_used_size() {
        let c = parse("A:C").unwrap();
        assert_eq!(c.bounds(7, 2), (0, 0, 7, 3));
        let r = parse("2:5").unwrap();
        assert_eq!(r.bounds(9, 4), (1, 0, 5, 4));
        assert_eq!(parse("B2:C3").unwrap().bounds(0, 0), (1, 1, 3, 3));
    }

    #[test]
    fn rejects_bad_input() {
        for bad in ["", "A", "1", "A0", "A100001", "AAA1", "A1:B", "1:B", "A:3", "Sheet1!A1", "A1:", "::", "-1", "B 2x", "A1:B2:C3"] {
            assert!(parse(bad).is_err(), "{bad:?} should fail");
        }
    }

    #[test]
    fn names() {
        assert_eq!(cell_name(0, 0), "A1");
        assert_eq!(cell_name(9, 27), "AB10");
        assert_eq!(range_name(0, 0, 3, 2), "A1:B3");
        assert_eq!(range_name(4, 1, 5, 2), "B5");
    }
}
