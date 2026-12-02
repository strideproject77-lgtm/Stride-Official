//! `java.util.Formatter` subset and CLDR plural selection used by Android
//! string resources (`getString(id, args)`, `getQuantityString`, `String.format`).

/// A guest argument after unboxing.
#[derive(Debug, Clone, PartialEq)]
pub enum FormatArg {
    Null,
    Str(String),
    Int(i64),
    /// A 32-bit integer, kept apart so `%x` of a negative `int` uses 32 bits.
    Int32(i32),
    Float(f64),
    Bool(bool),
    Char(char),
}

impl FormatArg {
    fn display(&self) -> String {
        match self {
            Self::Null => "null".into(),
            Self::Str(text) => text.clone(),
            Self::Int(value) => value.to_string(),
            Self::Int32(value) => value.to_string(),
            Self::Float(value) => {
                if value.is_finite() && value.fract() == 0.0 && value.abs() < 1e7 {
                    format!("{value:.1}")
                } else {
                    value.to_string()
                }
            }
            Self::Bool(value) => value.to_string(),
            Self::Char(value) => value.to_string(),
        }
    }
}

#[derive(Default)]
struct Spec {
    left: bool,
    zero: bool,
    plus: bool,
    space: bool,
    group: bool,
    alternate: bool,
    width: usize,
    precision: Option<usize>,
}

const MAX_FIELD: usize = 4096;

fn group_thousands(digits: &str) -> String {
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn finish_number(spec: &Spec, negative: bool, mut body: String) -> String {
    let sign = if negative { "-" } else if spec.plus { "+" } else if spec.space { " " } else { "" };
    if spec.zero && !spec.left {
        let used = sign.len() + body.len();
        if spec.width > used {
            body.insert_str(0, &"0".repeat(spec.width - used));
        }
    }
    format!("{sign}{body}")
}

fn scientific(value: f64, precision: usize) -> String {
    let raw = format!("{value:.precision$e}");
    match raw.split_once('e') {
        Some((mantissa, exponent)) => {
            let exponent: i32 = exponent.parse().unwrap_or(0);
            format!("{mantissa}e{}{:02}", if exponent < 0 { '-' } else { '+' }, exponent.abs())
        }
        None => raw,
    }
}

fn convert(spec: &Spec, conversion: char, arg: &FormatArg) -> Result<String, String> {
    let mismatch = || format!("IllegalFormatConversionException: %{conversion} cannot format {arg:?}");
    if *arg == FormatArg::Null && !matches!(conversion, 'b' | 'B') {
        return Ok("null".into());
    }
    let text = match conversion {
        's' | 'S' => {
            let mut text = arg.display();
            if let Some(limit) = spec.precision {
                text = text.chars().take(limit).collect();
            }
            text
        }
        'b' | 'B' => match arg {
            FormatArg::Null => "false".into(),
            FormatArg::Bool(value) => value.to_string(),
            _ => "true".into(),
        },
        'c' | 'C' => match arg {
            FormatArg::Char(value) => value.to_string(),
            FormatArg::Int32(value) => char::from_u32(*value as u32).ok_or_else(mismatch)?.to_string(),
            _ => return Err(mismatch()),
        },
        'd' => {
            let value = match arg {
                FormatArg::Int(value) => *value,
                FormatArg::Int32(value) => i64::from(*value),
                _ => return Err(mismatch()),
            };
            let mut digits = value.unsigned_abs().to_string();
            if spec.group {
                digits = group_thousands(&digits);
            }
            finish_number(spec, value < 0, digits)
        }
        'x' | 'X' | 'o' => {
            let value = match arg {
                FormatArg::Int(value) => *value as u64,
                FormatArg::Int32(value) => u64::from(*value as u32),
                _ => return Err(mismatch()),
            };
            let mut digits = if conversion == 'o' { format!("{value:o}") } else { format!("{value:x}") };
            if spec.alternate {
                digits.insert_str(0, if conversion == 'o' { "0" } else { "0x" });
            }
            finish_number(&Spec { plus: false, space: false, ..*spec }, false, digits)
        }
        'f' | 'e' | 'E' | 'g' | 'G' => {
            let value = match arg {
                FormatArg::Float(value) => *value,
                _ => return Err(mismatch()),
            };
            if !value.is_finite() {
                let name = if value.is_nan() { "NaN" } else { "Infinity" };
                return Ok(finish_number(&Spec { zero: false, ..*spec }, value < 0.0, name.into()));
            }
            let magnitude = value.abs();
            let precision = spec.precision.unwrap_or(6).min(40);
            let body = match conversion {
                'f' => {
                    let mut body = format!("{magnitude:.precision$}");
                    if spec.group {
                        let (whole, fraction) = match body.split_once('.') {
                            Some((whole, fraction)) => (group_thousands(whole), format!(".{fraction}")),
                            None => (group_thousands(&body), String::new()),
                        };
                        body = whole + &fraction;
                    }
                    body
                }
                'e' | 'E' => scientific(magnitude, precision),
                _ => {
                    let significant = precision.max(1);
                    if magnitude == 0.0 {
                        format!("{magnitude:.*}", significant - 1)
                    } else {
                        let exponent = magnitude.log10().floor() as i32;
                        if exponent < -4 || exponent >= significant as i32 {
                            scientific(magnitude, significant - 1)
                        } else {
                            let decimals = (significant as i32 - 1 - exponent).max(0) as usize;
                            format!("{magnitude:.decimals$}")
                        }
                    }
                }
            };
            finish_number(spec, value.is_sign_negative() && value != 0.0, body)
        }
        other => return Err(format!("UnknownFormatConversionException: %{other}")),
    };
    Ok(if conversion.is_ascii_uppercase() { text.to_uppercase() } else { text })
}

impl Clone for Spec {
    fn clone(&self) -> Self {
        *self
    }
}
impl Copy for Spec {}

/// Formats `template` with Java semantics, including `%1$s` positional indices.
pub fn format_java(template: &str, args: &[FormatArg]) -> Result<String, String> {
    let mut out = String::with_capacity(template.len() + 16);
    let mut chars = template.chars().peekable();
    let mut ordinary_index = 0usize;
    let mut previous_index: Option<usize> = None;
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let read_number = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>| {
            let mut value: Option<usize> = None;
            while let Some(digit) = chars.peek().and_then(|c| c.to_digit(10)) {
                chars.next();
                value = Some(value.unwrap_or(0).saturating_mul(10).saturating_add(digit as usize));
            }
            value
        };
        let mut spec = Spec::default();
        let mut explicit: Option<usize> = None;
        let mut reuse_previous = false;
        // A leading non-zero number is either an argument index or the width.
        if chars.peek().is_some_and(|c| c.is_ascii_digit() && *c != '0') {
            let number = read_number(&mut chars).unwrap_or(0);
            if chars.peek() == Some(&'$') {
                chars.next();
                explicit = Some(number.checked_sub(1).ok_or("illegal format argument index")?);
            } else {
                spec.width = number.min(MAX_FIELD);
            }
        }
        if spec.width == 0 {
            while let Some(flag) = chars.peek().copied() {
                match flag {
                    '-' => spec.left = true,
                    '0' => spec.zero = true,
                    '+' => spec.plus = true,
                    ' ' => spec.space = true,
                    ',' => spec.group = true,
                    '#' => spec.alternate = true,
                    '<' => reuse_previous = true,
                    _ => break,
                }
                chars.next();
            }
            spec.width = read_number(&mut chars).unwrap_or(0).min(MAX_FIELD);
        }
        if chars.peek() == Some(&'.') {
            chars.next();
            spec.precision = Some(read_number(&mut chars).unwrap_or(0).min(MAX_FIELD));
        }
        let conversion = chars.next().ok_or("UnknownFormatConversionException: trailing %")?;
        let text = match conversion {
            '%' => "%".to_owned(),
            'n' => "\n".to_owned(),
            _ => {
                let index = if reuse_previous {
                    previous_index.ok_or("MissingFormatArgumentException: no previous argument")?
                } else if let Some(index) = explicit {
                    index
                } else {
                    ordinary_index += 1;
                    ordinary_index - 1
                };
                previous_index = Some(index);
                let arg = args.get(index)
                    .ok_or_else(|| format!("MissingFormatArgumentException: %{conversion}"))?;
                convert(&spec, conversion, arg)?
            }
        };
        let length = text.chars().count();
        if spec.width > length {
            let padding = " ".repeat(spec.width - length);
            if spec.left {
                out.push_str(&text);
                out.push_str(&padding);
            } else {
                out.push_str(&padding);
                out.push_str(&text);
            }
        } else {
            out.push_str(&text);
        }
        if out.len() > 1 << 20 {
            return Err("formatted string exceeds 1 MiB".into());
        }
    }
    Ok(out)
}

/// `android:quantity` attribute IDs used as bag keys in plurals resources.
pub const PLURAL_OTHER: u32 = 0x0100_0004;
pub const PLURAL_ZERO: u32 = 0x0100_0005;
pub const PLURAL_ONE: u32 = 0x0100_0006;
pub const PLURAL_TWO: u32 = 0x0100_0007;
pub const PLURAL_FEW: u32 = 0x0100_0008;
pub const PLURAL_MANY: u32 = 0x0100_0009;

/// CLDR cardinal category for an integer quantity. Languages outside the listed
/// families use the English rule.
pub fn plural_category(language: &str, quantity: i64) -> u32 {
    let n = quantity.unsigned_abs();
    let (mod10, mod100) = (n % 10, n % 100);
    let few_slavic = (2..=4).contains(&mod10) && !(12..=14).contains(&mod100);
    match language {
        "ja" | "ko" | "zh" | "vi" | "th" | "id" | "in" | "ms" | "lo" | "my" | "km" => PLURAL_OTHER,
        "fr" | "pt" | "hi" | "bn" | "fa" | "am" => if n <= 1 { PLURAL_ONE } else { PLURAL_OTHER },
        "ru" | "uk" | "be" => {
            if mod10 == 1 && mod100 != 11 { PLURAL_ONE } else if few_slavic { PLURAL_FEW } else { PLURAL_MANY }
        }
        "sr" | "hr" | "bs" => {
            if mod10 == 1 && mod100 != 11 { PLURAL_ONE } else if few_slavic { PLURAL_FEW } else { PLURAL_OTHER }
        }
        "pl" => if n == 1 { PLURAL_ONE } else if few_slavic { PLURAL_FEW } else { PLURAL_MANY },
        "cs" | "sk" => match n {
            1 => PLURAL_ONE,
            2..=4 => PLURAL_FEW,
            _ => PLURAL_OTHER,
        },
        "ar" => match n {
            0 => PLURAL_ZERO,
            1 => PLURAL_ONE,
            2 => PLURAL_TWO,
            _ if (3..=10).contains(&mod100) => PLURAL_FEW,
            _ if mod100 >= 11 => PLURAL_MANY,
            _ => PLURAL_OTHER,
        },
        "he" | "iw" => match n {
            1 => PLURAL_ONE,
            2 => PLURAL_TWO,
            _ => PLURAL_OTHER,
        },
        "ro" => {
            if n == 1 { PLURAL_ONE } else if n == 0 || (1..=19).contains(&mod100) { PLURAL_FEW } else { PLURAL_OTHER }
        }
        "lt" => {
            if mod10 == 1 && !(11..=19).contains(&mod100) { PLURAL_ONE }
            else if mod10 >= 2 && !(11..=19).contains(&mod100) { PLURAL_FEW }
            else { PLURAL_OTHER }
        }
        _ => if n == 1 { PLURAL_ONE } else { PLURAL_OTHER },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use FormatArg::*;

    fn format(template: &str, args: &[FormatArg]) -> String {
        format_java(template, args).unwrap()
    }

    #[test]
    fn formats_common_android_string_resources() {
        assert_eq!(format("Score: %d", &[Int32(2048)]), "Score: 2048");
        assert_eq!(format("%2$s then %1$s", &[Str("a".into()), Str("b".into())]), "b then a");
        assert_eq!(format("%,d|%05d|%-4d|%+d", &[Int32(1234567), Int32(-42), Int32(7), Int32(3)]),
            "1,234,567|-0042|7   |+3");
        assert_eq!(format("%.2f%% %8.3f", &[Float(12.3456), Float(-1.5)]), "12.35%   -1.500");
        assert_eq!(format("%x %X %c %b", &[Int32(-1), Int32(255), Char('z'), Null]), "ffffffff FF z false");
        assert_eq!(format("%s/%S%n", &[Null, Str("ok".into())]), "null/OK\n");
        assert_eq!(format("%1$s %<s", &[Str("x".into())]), "x x");
        assert_eq!(format("%.3g", &[Float(1234567.0)]), "1.23e+06");
    }

    #[test]
    fn reports_invalid_formats_instead_of_guessing() {
        assert!(format_java("%d", &[]).is_err());
        assert!(format_java("%d", &[Str("1".into())]).is_err());
        assert!(format_java("%q", &[Int32(1)]).is_err());
        assert!(format_java("100%", &[]).is_err());
    }

    #[test]
    fn plural_categories_follow_language_rules() {
        assert_eq!(plural_category("en", 1), PLURAL_ONE);
        assert_eq!(plural_category("en", 0), PLURAL_OTHER);
        assert_eq!(plural_category("fr", 0), PLURAL_ONE);
        assert_eq!(plural_category("ru", 22), PLURAL_FEW);
        assert_eq!(plural_category("ru", 11), PLURAL_MANY);
        assert_eq!(plural_category("ar", 0), PLURAL_ZERO);
        assert_eq!(plural_category("ja", 1), PLURAL_OTHER);
    }
}
