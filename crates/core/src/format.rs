//! Cell formats of Evolve Grid: the property model, its validation, number format codes and the mapping to
//! IronCalc's style model (used for display of dates and similar, and for xlsx).
//!
//! Every property of a cell is its own key in the sheet's Loro document (`fp_<tab>`: `"<row id>.<col id>.<prop>"`),
//! so two devices changing different properties of one cell both win, as with cell values. A value that comes
//! from another device is never trusted: it is parsed here and ignored if it is not exactly what we write.

use ironcalc_base::types::{
    Alignment, Border, BorderItem, BorderStyle, Color, Fill, Font, HorizontalAlignment, Style, VerticalAlignment,
};

/// All property names, in the order they are serialised.
pub const PROPS: [&str; 16] = ["b", "i", "u", "s", "fc", "bg", "fs", "ha", "va", "wr", "nf", "dp", "bt", "br", "bb", "bl"];

/// Smallest and largest font size (points) and decimal places accepted.
pub const FS_MIN: u8 = 6;
pub const FS_MAX: u8 = 96;
pub const DP_MAX: u8 = 10;
/// The font size (points) a cell has when none is set; its xlsx counterpart.
pub const FS_DEFAULT: u8 = 11;

pub const NUMBER_CODES: [&str; 12] = ["num", "int", "pct", "cur", "sci", "acc", "date", "time", "dt", "dur", "txt", ""];
pub const BORDER_STYLES: [&str; 6] = ["thin", "medium", "thick", "dashed", "dotted", "double"];

/// `#rrggbb` (any case) to lowercase `#rrggbb`; anything else is refused.
pub fn color(s: &str) -> Option<String> {
    let b = s.as_bytes();
    (b.len() == 7 && b[0] == b'#' && b[1..].iter().all(|c| c.is_ascii_hexdigit())).then(|| s.to_ascii_lowercase())
}

/// A border value `"<style>:<#rrggbb>"`.
pub fn border(s: &str) -> Option<String> {
    let (st, c) = s.split_once(':')?;
    BORDER_STYLES.contains(&st).then_some(())?;
    Some(format!("{st}:{}", color(c)?))
}

/// A number format: one of the codes, or `x:<xlsx format code>` kept from an imported file.
pub fn number_format(s: &str) -> Option<String> {
    if NUMBER_CODES.contains(&s) {
        return Some(s.to_string());
    }
    let code = s.strip_prefix("x:")?;
    let ok = !code.is_empty() && code.chars().count() <= 64 && code.chars().all(|c| c.is_ascii_alphanumeric() || " #0,.%_()@*?$\"-+/:[];\\€£¥".contains(c));
    ok.then(|| s.to_string())
}

#[derive(Clone, Default, PartialEq, Debug)]
pub struct CellP {
    pub b: Option<bool>,
    pub i: Option<bool>,
    pub u: Option<bool>,
    pub s: Option<bool>,
    pub fc: Option<String>,
    pub bg: Option<String>,
    pub fs: Option<u8>,
    pub ha: Option<char>,
    pub va: Option<char>,
    pub wr: Option<char>,
    pub nf: Option<String>,
    pub dp: Option<u8>,
    /// top, right, bottom, left
    pub bd: [Option<String>; 4],
}

impl CellP {
    pub fn is_empty(&self) -> bool {
        *self == CellP::default()
    }

    /// Sets one property from its stored text. Returns false (and changes nothing) if the text is not valid.
    pub fn set(&mut self, prop: &str, v: &str) -> bool {
        let flag = |v: &str| match v {
            "1" => Some(true),
            "0" => Some(false),
            _ => None,
        };
        let one = |v: &str, allowed: &str| {
            let mut it = v.chars();
            match (it.next(), it.next()) {
                (Some(c), None) if allowed.contains(c) => Some(c),
                _ => None,
            }
        };
        match prop {
            "b" => flag(v).map(|x| self.b = Some(x)).is_some(),
            "i" => flag(v).map(|x| self.i = Some(x)).is_some(),
            "u" => flag(v).map(|x| self.u = Some(x)).is_some(),
            "s" => flag(v).map(|x| self.s = Some(x)).is_some(),
            "fc" => color(v).map(|x| self.fc = Some(x)).is_some(),
            "bg" => color(v).map(|x| self.bg = Some(x)).is_some(),
            "fs" => v.parse::<u8>().ok().filter(|n| (FS_MIN..=FS_MAX).contains(n)).map(|x| self.fs = Some(x)).is_some(),
            "ha" => one(v, "lcr").map(|x| self.ha = Some(x)).is_some(),
            "va" => one(v, "tmb").map(|x| self.va = Some(x)).is_some(),
            "wr" => one(v, "owc").map(|x| self.wr = Some(x)).is_some(),
            "nf" => number_format(v).map(|x| self.nf = Some(x)).is_some(),
            "dp" => v.parse::<u8>().ok().filter(|n| *n <= DP_MAX).map(|x| self.dp = Some(x)).is_some(),
            "bt" | "br" | "bb" | "bl" => {
                let k = ["bt", "br", "bb", "bl"].iter().position(|p| *p == prop).unwrap();
                border(v).map(|x| self.bd[k] = Some(x)).is_some()
            }
            _ => false,
        }
    }

    pub fn unset(&mut self, prop: &str) {
        match prop {
            "b" => self.b = None,
            "i" => self.i = None,
            "u" => self.u = None,
            "s" => self.s = None,
            "fc" => self.fc = None,
            "bg" => self.bg = None,
            "fs" => self.fs = None,
            "ha" => self.ha = None,
            "va" => self.va = None,
            "wr" => self.wr = None,
            "nf" => self.nf = None,
            "dp" => self.dp = None,
            "bt" => self.bd[0] = None,
            "br" => self.bd[1] = None,
            "bb" => self.bd[2] = None,
            "bl" => self.bd[3] = None,
            _ => {}
        }
    }

    /// The stored text of one property, if set.
    pub fn get(&self, prop: &str) -> Option<String> {
        let flag = |x: Option<bool>| x.map(|v| (if v { "1" } else { "0" }).to_string());
        match prop {
            "b" => flag(self.b),
            "i" => flag(self.i),
            "u" => flag(self.u),
            "s" => flag(self.s),
            "fc" => self.fc.clone(),
            "bg" => self.bg.clone(),
            "fs" => self.fs.map(|n| n.to_string()),
            "ha" => self.ha.map(String::from),
            "va" => self.va.map(String::from),
            "wr" => self.wr.map(String::from),
            "nf" => self.nf.clone(),
            "dp" => self.dp.map(|n| n.to_string()),
            "bt" => self.bd[0].clone(),
            "br" => self.bd[1].clone(),
            "bb" => self.bd[2].clone(),
            "bl" => self.bd[3].clone(),
            _ => None,
        }
    }

    pub fn pairs(&self) -> Vec<(&'static str, String)> {
        PROPS.iter().filter_map(|p| self.get(p).map(|v| (*p, v))).collect()
    }

    /// The format tokens older versions of this app wrote and the JSON view still carries: `b`, `i`, `f:<code>`.
    pub fn tokens(&self) -> String {
        let mut t = Vec::new();
        if self.b == Some(true) {
            t.push("b".to_string());
        }
        if self.i == Some(true) {
            t.push("i".to_string());
        }
        if let Some(n) = self.nf.as_deref().filter(|n| !n.is_empty()) {
            t.push(format!("f:{n}"));
        }
        t.sort();
        t.join(" ")
    }

    /// Applies the legacy tokens (`b i f:cur`) for properties that are not set.
    pub fn with_legacy(mut self, tokens: &str) -> CellP {
        for t in tokens.split_whitespace() {
            match t {
                "b" if self.b.is_none() => self.b = Some(true),
                "i" if self.i.is_none() => self.i = Some(true),
                _ => {
                    if let Some(c) = t.strip_prefix("f:") {
                        if self.nf.is_none() && NUMBER_CODES.contains(&c) {
                            self.nf = Some(c.to_string());
                        }
                    }
                }
            }
        }
        self
    }
}

// ---------------------------------------------------------------- number format codes

/// Codes shown by this app's own formatter (the rest go through IronCalc's).
pub fn native_code(nf: &str) -> bool {
    matches!(nf, "num" | "int" | "pct" | "cur" | "sci")
}

/// The decimal places a code shows when `dp` is not set.
pub fn default_dp(nf: &str) -> u8 {
    match nf {
        "num" | "pct" | "cur" | "sci" | "acc" => 2,
        _ => 0,
    }
}

fn zeros(n: u8) -> String {
    if n == 0 {
        String::new()
    } else {
        format!(".{}", "0".repeat(n as usize))
    }
}

/// The xlsx format code of a number format (None: General).
pub fn xlsx_code(nf: &str, dp: Option<u8>) -> Option<String> {
    let d = dp.unwrap_or_else(|| default_dp(nf));
    Some(match nf {
        "num" => format!("#,##0{}", zeros(d)),
        "int" => "#,##0".into(),
        "pct" => format!("0{}%", zeros(d)),
        "cur" => format!("$#,##0{}", zeros(d)),
        "sci" => format!("0{}E+00", zeros(d)),
        "acc" => {
            let z = zeros(d);
            format!("_($* #,##0{z}_);_($* (#,##0{z});_($* \"-\"??_);_(@_)")
        }
        "date" => "yyyy-mm-dd".into(),
        "time" => "hh:mm:ss".into(),
        "dt" => "yyyy-mm-dd hh:mm:ss".into(),
        "dur" => "[h]:mm:ss".into(),
        "txt" => "@".into(),
        "" => return dp.map(|d| format!("0{}", zeros(d))),
        x => return x.strip_prefix("x:").map(String::from),
    })
}

/// The reverse of `xlsx_code`: `(nf, dp)` for a code of an imported file; None for General or an unusable code.
pub fn from_xlsx_code(code: &str) -> Option<(String, Option<u8>)> {
    if code.eq_ignore_ascii_case("general") || code.is_empty() {
        return None;
    }
    for nf in NUMBER_CODES.iter().filter(|n| !n.is_empty()) {
        if xlsx_code(nf, None).as_deref() == Some(code) {
            return Some((nf.to_string(), None));
        }
    }
    for nf in ["num", "pct", "cur", "sci", "acc"] {
        for d in 0..=DP_MAX {
            if xlsx_code(nf, Some(d)).as_deref() == Some(code) {
                return Some((nf.to_string(), Some(d)));
            }
        }
    }
    for d in 0..=DP_MAX {
        if xlsx_code("", Some(d)).as_deref() == Some(code) {
            return Some((String::new(), Some(d)));
        }
    }
    let x = format!("x:{code}");
    number_format(&x).map(|x| (x, None))
}

// ---------------------------------------------------------------- IronCalc style model

fn rgb(c: &Option<String>) -> Color {
    c.as_deref().and_then(|c| Color::from_rgb(c).ok()).unwrap_or(Color::None)
}

fn bd_item(v: &Option<String>) -> Option<BorderItem> {
    let (st, c) = v.as_deref()?.split_once(':')?;
    // IronCalc has no plain dashed or dotted line: they travel as the nearest styles it can read back.
    let style = match st {
        "thin" => BorderStyle::Thin,
        "medium" => BorderStyle::Medium,
        "thick" => BorderStyle::Thick,
        "double" => BorderStyle::Double,
        "dashed" => BorderStyle::MediumDashed,
        "dotted" => BorderStyle::MediumDashDotDot,
        _ => return None,
    };
    Some(BorderItem { style, color: rgb(&Some(c.to_string())) })
}

/// The IronCalc style of a cell's properties.
pub fn to_style(p: &CellP) -> Style {
    let mut font = Font { sz: p.fs.unwrap_or(FS_DEFAULT) as i32, ..Font::default() };
    font.b = p.b == Some(true);
    font.i = p.i == Some(true);
    font.u = p.u == Some(true);
    font.strike = p.s == Some(true);
    font.color = rgb(&p.fc);
    let h = match p.ha {
        Some('l') => HorizontalAlignment::Left,
        Some('c') => HorizontalAlignment::Center,
        Some('r') => HorizontalAlignment::Right,
        _ => HorizontalAlignment::General,
    };
    let v = match p.va {
        Some('t') => VerticalAlignment::Top,
        Some('m') => VerticalAlignment::Center,
        _ => VerticalAlignment::Bottom,
    };
    let wrap_text = p.wr == Some('w');
    let alignment = (h != HorizontalAlignment::General || v != VerticalAlignment::Bottom || wrap_text).then_some(Alignment { horizontal: h, vertical: v, wrap_text });
    Style {
        alignment,
        num_fmt: p.nf.as_deref().and_then(|n| xlsx_code(n, p.dp)).or_else(|| p.dp.and_then(|d| xlsx_code("", Some(d)))).unwrap_or_else(|| "general".into()),
        fill: Fill { color: rgb(&p.bg) },
        font,
        border: Border { left: bd_item(&p.bd[3]), right: bd_item(&p.bd[1]), top: bd_item(&p.bd[0]), bottom: bd_item(&p.bd[2]), ..Border::default() },
        quote_prefix: false,
    }
}

fn from_item(i: &Option<BorderItem>, theme: &ironcalc_base::types::Theme) -> Option<String> {
    let it = i.as_ref()?;
    let st = match it.style {
        BorderStyle::Thin => "thin",
        BorderStyle::Medium => "medium",
        BorderStyle::Thick => "thick",
        BorderStyle::Double => "double",
        BorderStyle::MediumDashed | BorderStyle::SlantDashDot | BorderStyle::MediumDashDot => "dashed",
        BorderStyle::MediumDashDotDot | BorderStyle::Dotted => "dotted",
    };
    let c = color(&it.color.to_rgb(theme)).unwrap_or_else(|| "#000000".into());
    Some(format!("{st}:{c}"))
}

/// The properties of an imported cell style, left out where they equal the file's default style `base`.
pub fn from_style(s: &Style, base: &Style, theme: &ironcalc_base::types::Theme) -> CellP {
    let mut p = CellP::default();
    let (f, bf) = (&s.font, &base.font);
    if f.b != bf.b {
        p.b = Some(f.b);
    }
    if f.i != bf.i {
        p.i = Some(f.i);
    }
    if f.u != bf.u {
        p.u = Some(f.u);
    }
    if f.strike != bf.strike {
        p.s = Some(f.strike);
    }
    if f.sz != bf.sz {
        p.fs = u8::try_from(f.sz).ok().filter(|n| (FS_MIN..=FS_MAX).contains(n));
    }
    let fc = color(&f.color.to_rgb(theme));
    if fc != color(&bf.color.to_rgb(theme)) && fc.as_deref() != Some("#000000") {
        p.fc = fc;
    }
    p.bg = color(&s.fill.color.to_rgb(theme)).filter(|c| c != "#ffffff");
    if let Some(a) = &s.alignment {
        p.ha = match a.horizontal {
            HorizontalAlignment::Left => Some('l'),
            HorizontalAlignment::Center | HorizontalAlignment::CenterContinuous => Some('c'),
            HorizontalAlignment::Right => Some('r'),
            _ => None,
        };
        p.va = match a.vertical {
            VerticalAlignment::Top => Some('t'),
            VerticalAlignment::Center => Some('m'),
            _ => None,
        };
        if a.wrap_text {
            p.wr = Some('w');
        }
    }
    if s.num_fmt != base.num_fmt {
        if let Some((nf, dp)) = from_xlsx_code(&s.num_fmt) {
            p.nf = Some(nf);
            p.dp = dp;
        }
    }
    p.bd = [from_item(&s.border.top, theme), from_item(&s.border.right, theme), from_item(&s.border.bottom, theme), from_item(&s.border.left, theme)];
    p
}

// ---------------------------------------------------------------- number display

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

/// Number formats shown by this app: `num` (1,234.50), `int` (1,235), `pct` (12.50%), `cur` ($1,234.50),
/// `sci` (1.23E+3), with `dp` decimal places instead of the usual ones if given.
pub fn fmt_number(n: f64, code: &str, dp: Option<u8>) -> Option<String> {
    let dec = dp.unwrap_or_else(|| if code == "int" { 0 } else { default_dp(code) }) as usize;
    let scale = if code == "pct" { 100.0 } else { 1.0 };
    if !n.is_finite() {
        return None;
    }
    if code == "sci" {
        return Some(format!("{:.*E}", dec, n).replace('E', "E+").replace("E+-", "E-"));
    }
    if !matches!(code, "num" | "int" | "pct" | "cur" | "") {
        return None;
    }
    let p = 10f64.powi(dec as i32);
    let s = format!("{:.*}", dec, ((n * scale).abs() * p).round() / p);
    let (int, frac) = s.split_once('.').map(|(a, b)| (a.to_string(), format!(".{b}"))).unwrap_or((s.clone(), String::new()));
    let neg = n * scale < 0.0 && s.chars().any(|c| c.is_ascii_digit() && c != '0');
    let body = format!("{}{}", if code.is_empty() { int } else { group_digits(&int) }, frac);
    let sign = if neg { "-" } else { "" };
    Some(match code {
        "cur" => format!("{sign}${body}"),
        "pct" => format!("{sign}{body}%"),
        _ => format!("{sign}{body}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_refuses_everything_unexpected() {
        assert_eq!(color("#FFaa00").as_deref(), Some("#ffaa00"));
        for bad in ["red", "#fff", "#gggggg", "#ffaa00;x", "url(x)", "#ffaa000", ""] {
            assert!(color(bad).is_none(), "{bad}");
        }
        assert_eq!(border("thick:#112233").as_deref(), Some("thick:#112233"));
        for bad in ["thick", "wavy:#000000", "thin:red", "thin:#12", ":#000000"] {
            assert!(border(bad).is_none(), "{bad}");
        }
        let mut p = CellP::default();
        assert!(p.set("fs", "12") && !p.set("fs", "5") && !p.set("fs", "99") && !p.set("fs", "1e3") && !p.set("fs", "-3"));
        assert!(p.set("ha", "c") && !p.set("ha", "x") && !p.set("ha", "cc") && !p.set("nope", "1"));
        assert!(p.set("dp", "10") && !p.set("dp", "11"));
        assert!(p.set("nf", "date") && p.set("nf", "x:0.0%") && !p.set("nf", "x:") && !p.set("nf", "x:<script>") && !p.set("nf", "bogus"));
        assert_eq!((p.fs, p.ha, p.dp), (Some(12), Some('c'), Some(10)));
    }

    #[test]
    fn number_codes_round_trip_through_xlsx_codes() {
        for nf in ["num", "int", "pct", "cur", "sci", "acc", "date", "time", "dt", "dur", "txt"] {
            let code = xlsx_code(nf, None).unwrap();
            assert_eq!(from_xlsx_code(&code), Some((nf.to_string(), None)), "{nf}");
        }
        for d in 0..=4 {
            for nf in ["num", "pct", "cur", "sci", "acc", ""] {
                if let Some(code) = xlsx_code(nf, Some(d)) {
                    let back = from_xlsx_code(&code).unwrap();
                    let again = xlsx_code(&back.0, back.1).unwrap();
                    assert_eq!(code, again, "{nf} {d}");
                }
            }
        }
        assert_eq!(from_xlsx_code("General"), None);
        assert_eq!(from_xlsx_code("0.000%"), Some(("pct".into(), Some(3))));
        assert_eq!(from_xlsx_code("[$-409]d mmm yy").map(|c| c.0), Some("x:[$-409]d mmm yy".into()));
    }

    #[test]
    fn numbers_with_places() {
        assert_eq!(fmt_number(1234.5, "num", Some(0)).unwrap(), "1,235");
        assert_eq!(fmt_number(1234.5, "num", Some(3)).unwrap(), "1,234.500");
        assert_eq!(fmt_number(0.125, "pct", Some(0)).unwrap(), "13%");
        assert_eq!(fmt_number(3.14159, "", Some(1)).unwrap(), "3.1");
        assert_eq!(fmt_number(1234.5, "sci", Some(0)).unwrap(), "1E+3");
    }
}
