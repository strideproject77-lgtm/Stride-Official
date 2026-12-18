//! `java.lang` text and number APIs: `String`, `Integer`, `Long`, `Double`,
//! `Float` parsing and `Character` classification.
//!
//! Strings are Rust UTF-8 on the host; index-based operations use UTF-16 code
//! units like Java. `String.split` and `replaceAll` accept literal patterns and
//! escaped single characters only; any other regular expression is reported as
//! unsupported instead of being guessed at.
use crate::jni::{JniEnv, JniNativeRegistry};
use crate::types::Value;

fn text(env: &JniEnv<'_>, args: &[Value], index: usize, what: &str) -> Result<String, String> {
    let id = args.get(index).and_then(Value::as_object).filter(|id| *id != 0)
        .ok_or_else(|| format!("java.lang.NullPointerException: {what}"))?;
    env.get_string_utf(id).map(str::to_owned)
}

fn int(args: &[Value], index: usize) -> i32 {
    args.get(index).map(Value::as_int).unwrap_or(0)
}

fn string(env: &mut JniEnv<'_>, value: &str) -> Result<Option<Value>, String> {
    env.new_string_utf(value).map(|id| Some(Value::Object(id)))
}

pub(crate) fn units(value: &str) -> Vec<u16> {
    value.encode_utf16().collect()
}

pub(crate) fn from_units(value: &[u16]) -> String {
    String::from_utf16_lossy(value)
}

fn index_of(haystack: &[u16], needle: &[u16], from: i32) -> i32 {
    let from = from.max(0) as usize;
    if needle.is_empty() {
        return from.min(haystack.len()) as i32;
    }
    (from..haystack.len().saturating_sub(needle.len() - 1))
        .find(|start| haystack[*start..].starts_with(needle))
        .map_or(-1, |found| found as i32)
}

fn last_index_of(haystack: &[u16], needle: &[u16]) -> i32 {
    if needle.len() > haystack.len() {
        return -1;
    }
    (0..=haystack.len() - needle.len()).rev()
        .find(|start| haystack[*start..].starts_with(needle))
        .map_or(-1, |found| found as i32)
}

/// Java's `String.hashCode` over UTF-16 code units.
pub(crate) fn java_hash(value: &str) -> i32 {
    value.encode_utf16().fold(0i32, |hash, unit| hash.wrapping_mul(31).wrapping_add(i32::from(unit)))
}

fn number_format_error(input: &str) -> String {
    format!("java.lang.NumberFormatException: For input string: \"{input}\"")
}

fn parse_integer(input: &str, radix: u32, min: i64, max: i64) -> Result<i64, String> {
    if !(2..=36).contains(&radix) {
        return Err(format!("java.lang.NumberFormatException: radix {radix}"));
    }
    let digits = input.strip_prefix('+').filter(|rest| !rest.starts_with('-')).unwrap_or(input);
    i64::from_str_radix(digits, radix).ok().filter(|value| (min..=max).contains(value))
        .ok_or_else(|| number_format_error(input))
}

/// Java's `Double.toString`: shortest round-trip digits, with `.0` for integers
/// and scientific notation outside 1e-3..1e7.
pub(crate) fn double_to_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0.0" } else { "0.0" }.into();
    }
    let magnitude = value.abs();
    if (1e-3..1e7).contains(&magnitude) {
        let plain = format!("{value}");
        return if plain.contains('.') { plain } else { format!("{plain}.0") };
    }
    let scientific = format!("{value:e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let mantissa = if mantissa.contains('.') { mantissa.to_owned() } else { format!("{mantissa}.0") };
    format!("{mantissa}E{exponent}")
}

/// `Float.toString` using the shortest digits that round-trip as an `f32`.
pub(crate) fn float_to_string(value: f32) -> String {
    if !value.is_finite() || value == 0.0 {
        return double_to_string(f64::from(value));
    }
    let shortest = format!("{value}").parse::<f64>().unwrap_or(f64::from(value));
    double_to_string(shortest)
}

/// Splits like `String.split(regex)` for a literal or escaped single-char pattern.
fn literal_pattern(pattern: &str) -> Result<Vec<u16>, String> {
    const META: &str = "\\[](){}.*+?^$|";
    let mut chars = pattern.chars();
    let literal = match (chars.next(), chars.next(), chars.next()) {
        (Some('\\'), Some(escaped), None) if META.contains(escaped) || escaped == '-' => escaped.to_string(),
        _ if !pattern.chars().any(|c| META.contains(c)) => pattern.to_owned(),
        _ => return Err(format!(
            "java.util.regex.PatternSyntaxException: regular expression {pattern:?} is not supported by this runtime"
        )),
    };
    Ok(units(&literal))
}

fn split(value: &[u16], separator: &[u16], limit: i32) -> Vec<Vec<u16>> {
    let mut parts = Vec::new();
    if separator.is_empty() {
        parts.extend(value.iter().map(|unit| vec![*unit]));
        return parts;
    }
    let mut start = 0;
    while let Some(found) = (start..=value.len().saturating_sub(separator.len()))
        .find(|at| value[*at..].starts_with(separator)).filter(|_| value.len() >= separator.len())
    {
        if limit > 0 && parts.len() as i32 == limit - 1 {
            break;
        }
        // A zero-width leading match never produces an empty first element.
        parts.push(value[start..found].to_vec());
        start = found + separator.len();
    }
    parts.push(value[start..].to_vec());
    if limit == 0 {
        while parts.len() > 1 && parts.last().is_some_and(Vec::is_empty) {
            parts.pop();
        }
        if parts.len() == 1 && parts[0].is_empty() && !value.is_empty() {
            parts.clear();
        }
    }
    parts
}

fn string_array(env: &mut JniEnv<'_>, items: &[String]) -> Result<Option<Value>, String> {
    let array = env.heap.allocate_array("[Ljava/lang/String;", items.len() as i32)
        .map_err(|error| format!("String[] allocation failed: {error:?}"))?;
    for (index, item) in items.iter().enumerate() {
        let item = env.new_string_utf(item)?;
        env.heap.set_array_element(array, index as i32, Value::Object(item))
            .map_err(|error| format!("String[] write failed: {error:?}"))?;
    }
    Ok(Some(Value::Object(array)))
}

fn char_array(env: &JniEnv<'_>, array: Value) -> Result<Vec<u16>, String> {
    let id = array.as_object().filter(|id| *id != 0).ok_or("java.lang.NullPointerException: char[]")?;
    let length = env.heap.array_length(id).map_err(|error| format!("char[] lookup failed: {error:?}"))?;
    (0..length).map(|index| env.heap.get_array_element(id, index as i32)
        .map(|value| value.as_int() as u16).map_err(|error| format!("char[] read failed: {error:?}"))).collect()
}

macro_rules! define {
    ($jni:expr, $class:expr, $name:expr, $proto:expr, $handler:expr) => {
        if $jni.find($class, $name, $proto).is_none() {
            $jni.register($class, $name, $proto, $handler);
        }
    };
}

/// `String.valueOf(Object)` for values native code can render itself.
pub(crate) fn stringify(env: &JniEnv<'_>, value: Value) -> Result<String, String> {
    let Some(id) = value.as_object().filter(|id| *id != 0) else { return Ok("null".to_owned()) };
    if let Ok(text) = env.get_string_utf(id) {
        return Ok(text.to_owned());
    }
    let class = env.heap.get(id).map_err(|error| format!("String.valueOf lookup failed: {error:?}"))?
        .class_descriptor().to_owned();
    let boxed = || env.get_object_field(id, "value");
    Ok(match class.as_str() {
        "Ljava/lang/Integer;" | "Ljava/lang/Short;" | "Ljava/lang/Byte;" => boxed()?.as_int().to_string(),
        "Ljava/lang/Long;" => boxed()?.as_long().to_string(),
        "Ljava/lang/Float;" => float_to_string(boxed()?.as_float()),
        "Ljava/lang/Double;" => double_to_string(boxed()?.as_double()),
        "Ljava/lang/Boolean;" => (boxed()?.as_int() != 0).to_string(),
        "Ljava/lang/Character;" => from_units(&[boxed()?.as_int() as u16]),
        "Ljava/lang/StringBuilder;" | "Ljava/lang/StringBuffer;" => crate::string_builder::contents(env, id),
        other => return Err(format!("String.valueOf(Object) cannot call toString() on {other} from native code yet")),
    })
}

fn register_string(jni: &mut JniNativeRegistry) {
    const S: &str = "Ljava/lang/String;";
    define!(jni, S, "length", "()I", |env, args| {
        Ok(Some(Value::Int(units(&text(env, args, 0, "String receiver")?).len() as i32)))
    });
    define!(jni, S, "charAt", "(I)C", |env, args| {
        let value = units(&text(env, args, 0, "String receiver")?);
        let index = int(args, 1);
        value.get(usize::try_from(index).map_err(|_| "java.lang.StringIndexOutOfBoundsException")?)
            .map(|unit| Some(Value::Int(i32::from(*unit))))
            .ok_or_else(|| format!("java.lang.StringIndexOutOfBoundsException: index {index}, length {}", value.len()))
    });
    define!(jni, S, "hashCode", "()I", |env, args| {
        Ok(Some(Value::Int(java_hash(&text(env, args, 0, "String receiver")?))))
    });
    define!(jni, S, "equalsIgnoreCase", "(Ljava/lang/String;)Z", |env, args| {
        let left = text(env, args, 0, "String receiver")?;
        let equal = args.get(1).and_then(Value::as_object).filter(|id| *id != 0)
            .map(|id| env.get_string_utf(id).map(|right| left.to_lowercase() == right.to_lowercase()))
            .transpose()?.unwrap_or(false);
        Ok(Some(Value::Int(i32::from(equal))))
    });
    for (name, ignore_case) in [("compareTo", false), ("compareToIgnoreCase", true)] {
        define!(jni, S, name, "(Ljava/lang/String;)I", move |env, args| {
            let (mut left, mut right) = (text(env, args, 0, "String receiver")?, text(env, args, 1, "argument")?);
            if ignore_case {
                left = left.to_lowercase();
                right = right.to_lowercase();
            }
            let (left, right) = (units(&left), units(&right));
            let shared = left.len().min(right.len());
            let result = (0..shared).find(|at| left[*at] != right[*at])
                .map_or(left.len() as i32 - right.len() as i32, |at| i32::from(left[at]) - i32::from(right[at]));
            Ok(Some(Value::Int(result)))
        });
    }
    for (proto, by_string, from_index) in [
        ("(I)I", false, false), ("(II)I", false, true),
        ("(Ljava/lang/String;)I", true, false), ("(Ljava/lang/String;I)I", true, true),
    ] {
        define!(jni, S, "indexOf", proto, move |env, args| {
            let haystack = units(&text(env, args, 0, "String receiver")?);
            let needle = if by_string { units(&text(env, args, 1, "argument")?) }
                else { vec![int(args, 1) as u16] };
            Ok(Some(Value::Int(index_of(&haystack, &needle, if from_index { int(args, 2) } else { 0 }))))
        });
    }
    for (proto, by_string) in [("(I)I", false), ("(Ljava/lang/String;)I", true)] {
        define!(jni, S, "lastIndexOf", proto, move |env, args| {
            let haystack = units(&text(env, args, 0, "String receiver")?);
            let needle = if by_string { units(&text(env, args, 1, "argument")?) } else { vec![int(args, 1) as u16] };
            Ok(Some(Value::Int(last_index_of(&haystack, &needle))))
        });
    }
    define!(jni, S, "endsWith", "(Ljava/lang/String;)Z", |env, args| {
        let (value, suffix) = (text(env, args, 0, "String receiver")?, text(env, args, 1, "suffix")?);
        Ok(Some(Value::Int(i32::from(value.ends_with(&suffix)))))
    });
    define!(jni, S, "startsWith", "(Ljava/lang/String;I)Z", |env, args| {
        let (value, prefix) = (units(&text(env, args, 0, "String receiver")?), units(&text(env, args, 1, "prefix")?));
        let offset = int(args, 2);
        let hit = usize::try_from(offset).ok().filter(|offset| *offset <= value.len())
            .is_some_and(|offset| value[offset..].starts_with(&prefix));
        Ok(Some(Value::Int(i32::from(hit))))
    });
    define!(jni, S, "trim", "()Ljava/lang/String;", |env, args| {
        let value = text(env, args, 0, "String receiver")?;
        string(env, value.trim_matches(|c: char| c <= ' '))
    });
    for (name, upper) in [("toLowerCase", false), ("toUpperCase", true)] {
        for proto in ["()Ljava/lang/String;", "(Ljava/util/Locale;)Ljava/lang/String;"] {
            define!(jni, S, name, proto, move |env, args| {
                let value = text(env, args, 0, "String receiver")?;
                string(env, &if upper { value.to_uppercase() } else { value.to_lowercase() })
            });
        }
    }
    define!(jni, S, "replace", "(CC)Ljava/lang/String;", |env, args| {
        let value = units(&text(env, args, 0, "String receiver")?);
        let (from, to) = (int(args, 1) as u16, int(args, 2) as u16);
        string(env, &from_units(&value.iter().map(|unit| if *unit == from { to } else { *unit }).collect::<Vec<_>>()))
    });
    define!(jni, S, "replace", "(Ljava/lang/CharSequence;Ljava/lang/CharSequence;)Ljava/lang/String;", |env, args| {
        let (value, from, to) = (text(env, args, 0, "String receiver")?, text(env, args, 1, "target")?,
            text(env, args, 2, "replacement")?);
        string(env, &value.replace(&from, &to))
    });
    for (name, all) in [("replaceAll", true), ("replaceFirst", false)] {
        define!(jni, S, name, "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;", move |env, args| {
            let value = text(env, args, 0, "String receiver")?;
            let regex = crate::regex::compile(&text(env, args, 1, "regex")?, 0)?;
            let replacement = text(env, args, 2, "replacement")?;
            string(env, &crate::regex::replace(&regex, &value, &replacement, all)?)
        });
    }
    define!(jni, S, "matches", "(Ljava/lang/String;)Z", |env, args| {
        let value: Vec<char> = text(env, args, 0, "String receiver")?.chars().collect();
        let regex = crate::regex::compile(&text(env, args, 1, "regex")?, 0)?;
        Ok(Some(Value::Int(i32::from(regex.match_at(&value, 0, true).is_some()))))
    });
    for proto in ["(Ljava/lang/String;)[Ljava/lang/String;", "(Ljava/lang/String;I)[Ljava/lang/String;"] {
        define!(jni, S, "split", proto, move |env, args| {
            let receiver = text(env, args, 0, "String receiver")?;
            let pattern = text(env, args, 1, "regex")?;
            let limit = if args.len() > 2 { int(args, 2) } else { 0 };
            // Plain separators keep the exact UTF-16 fast path; real regexes use the engine.
            let parts: Vec<String> = match literal_pattern(&pattern) {
                Ok(separator) => split(&units(&receiver), &separator, limit).iter().map(|part| from_units(part)).collect(),
                Err(_) => { let regex = crate::regex::compile(&pattern, 0)?; crate::regex::split(&regex, &receiver, limit) }
            };
            string_array(env, &parts)
        });
    }
    define!(jni, S, "toCharArray", "()[C", |env, args| {
        let value = units(&text(env, args, 0, "String receiver")?);
        let array = env.heap.allocate_array("[C", value.len() as i32)
            .map_err(|error| format!("char[] allocation failed: {error:?}"))?;
        for (index, unit) in value.iter().enumerate() {
            env.heap.set_array_element(array, index as i32, Value::Int(i32::from(*unit)))
                .map_err(|error| format!("char[] write failed: {error:?}"))?;
        }
        Ok(Some(Value::Object(array)))
    });
    define!(jni, S, "getBytes", "()[B", |env, args| {
        let value = text(env, args, 0, "String receiver")?;
        let array = env.heap.allocate_array("[B", value.len() as i32)
            .map_err(|error| format!("byte[] allocation failed: {error:?}"))?;
        for (index, byte) in value.bytes().enumerate() {
            env.heap.set_array_element(array, index as i32, Value::Int(i32::from(byte as i8)))
                .map_err(|error| format!("byte[] write failed: {error:?}"))?;
        }
        Ok(Some(Value::Object(array)))
    });
    define!(jni, S, "toString", "()Ljava/lang/String;", |_env, args| Ok(args.first().copied()));
    define!(jni, S, "intern", "()Ljava/lang/String;", |_env, args| Ok(args.first().copied()));
    define!(jni, S, "valueOf", "(I)Ljava/lang/String;", |env, args| string(env, &int(args, 0).to_string()));
    define!(jni, S, "valueOf", "(C)Ljava/lang/String;", |env, args| {
        string(env, &from_units(&[int(args, 0) as u16]))
    });
    define!(jni, S, "valueOf", "(Z)Ljava/lang/String;", |env, args| {
        string(env, if int(args, 0) != 0 { "true" } else { "false" })
    });
    define!(jni, S, "valueOf", "(F)Ljava/lang/String;", |env, args| {
        string(env, &float_to_string(args.first().map(Value::as_float).unwrap_or(0.0)))
    });
    define!(jni, S, "valueOf", "([C)Ljava/lang/String;", |env, args| {
        let value = from_units(&char_array(env, args.first().copied().unwrap_or(Value::Null))?);
        string(env, &value)
    });
    define!(jni, S, "valueOf", "(Ljava/lang/Object;)Ljava/lang/String;", |env, args| {
        let rendered = stringify(env, args.first().copied().unwrap_or(Value::Null))?;
        string(env, &rendered)
    });
    define!(jni, S, "join", "(Ljava/lang/CharSequence;[Ljava/lang/CharSequence;)Ljava/lang/String;", |env, args| {
        let separator = text(env, args, 0, "delimiter")?;
        let array = args.get(1).and_then(Value::as_object).filter(|id| *id != 0)
            .ok_or("java.lang.NullPointerException: elements")?;
        let length = env.heap.array_length(array).map_err(|error| format!("array lookup failed: {error:?}"))?;
        let mut parts = Vec::with_capacity(length);
        for index in 0..length {
            let element = env.heap.get_array_element(array, index as i32)
                .map_err(|error| format!("array read failed: {error:?}"))?;
            parts.push(match element.as_object().filter(|id| *id != 0) {
                Some(id) => env.get_string_utf(id)?.to_owned(),
                None => "null".to_owned(),
            });
        }
        string(env, &parts.join(&separator))
    });
}

fn register_numbers(jni: &mut JniNativeRegistry) {
    let boxed = |env: &mut JniEnv<'_>, class: &str, value: Value| -> Result<Option<Value>, String> {
        let object = env.heap.allocate_instance(class).map_err(|error| format!("{class} allocation failed: {error:?}"))?;
        env.set_object_field(object, "value", value)?;
        Ok(Some(Value::Object(object)))
    };
    for (class, valued) in [("Ljava/lang/Integer;", true), ("Ljava/lang/Short;", false)] {
        let (parse, prim) = if valued { ("parseInt", "I") } else { ("parseShort", "S") };
        let (min, max) = if valued { (i64::from(i32::MIN), i64::from(i32::MAX)) }
            else { (i64::from(i16::MIN), i64::from(i16::MAX)) };
        define!(jni, class, parse, "(Ljava/lang/String;)I", move |env, args| {
            let value = text(env, args, 0, "number text")?;
            parse_integer(&value, 10, min, max).map(|number| Some(Value::Int(number as i32)))
        });
        define!(jni, class, parse, "(Ljava/lang/String;I)I", move |env, args| {
            let value = text(env, args, 0, "number text")?;
            parse_integer(&value, int(args, 1) as u32, min, max).map(|number| Some(Value::Int(number as i32)))
        });
        let proto = format!("(Ljava/lang/String;){class}");
        define!(jni, class, "valueOf", &proto, move |env, args| {
            let value = text(env, args, 0, "number text")?;
            let number = parse_integer(&value, 10, min, max)?;
            boxed(env, class, Value::Int(number as i32))
        });
        let _ = prim;
    }
    define!(jni, "Ljava/lang/Integer;", "toString", "(I)Ljava/lang/String;", |env, args| string(env, &int(args, 0).to_string()));
    define!(jni, "Ljava/lang/Integer;", "toHexString", "(I)Ljava/lang/String;", |env, args| {
        string(env, &format!("{:x}", int(args, 0)))
    });
    define!(jni, "Ljava/lang/Integer;", "toBinaryString", "(I)Ljava/lang/String;", |env, args| {
        string(env, &format!("{:b}", int(args, 0)))
    });
    define!(jni, "Ljava/lang/Integer;", "compare", "(II)I", |_env, args| {
        Ok(Some(Value::Int(int(args, 0).cmp(&int(args, 1)) as i32)))
    });
    define!(jni, "Ljava/lang/Integer;", "bitCount", "(I)I", |_env, args| Ok(Some(Value::Int(int(args, 0).count_ones() as i32))));
    define!(jni, "Ljava/lang/Long;", "parseLong", "(Ljava/lang/String;)J", |env, args| {
        let value = text(env, args, 0, "number text")?;
        parse_integer(&value, 10, i64::MIN, i64::MAX).map(|number| Some(Value::Long(number)))
    });
    define!(jni, "Ljava/lang/Long;", "toString", "(J)Ljava/lang/String;", |env, args| {
        string(env, &args.first().map(Value::as_long).unwrap_or(0).to_string())
    });
    define!(jni, "Ljava/lang/Long;", "compare", "(JJ)I", |_env, args| {
        let (left, right) = (args.first().map(Value::as_long).unwrap_or(0), args.get(1).map(Value::as_long).unwrap_or(0));
        Ok(Some(Value::Int(left.cmp(&right) as i32)))
    });
    define!(jni, "Ljava/lang/Double;", "parseDouble", "(Ljava/lang/String;)D", |env, args| {
        let value = text(env, args, 0, "number text")?;
        value.trim().parse::<f64>().map(|number| Some(Value::Double(number)))
            .map_err(|_| number_format_error(&value))
    });
    define!(jni, "Ljava/lang/Float;", "parseFloat", "(Ljava/lang/String;)F", |env, args| {
        let value = text(env, args, 0, "number text")?;
        value.trim().parse::<f32>().map(|number| Some(Value::Float(number)))
            .map_err(|_| number_format_error(&value))
    });
    define!(jni, "Ljava/lang/Double;", "toString", "(D)Ljava/lang/String;", |env, args| {
        string(env, &double_to_string(args.first().map(Value::as_double).unwrap_or(0.0)))
    });
    define!(jni, "Ljava/lang/Float;", "toString", "(F)Ljava/lang/String;", |env, args| {
        string(env, &float_to_string(args.first().map(Value::as_float).unwrap_or(0.0)))
    });
    define!(jni, "Ljava/lang/Boolean;", "parseBoolean", "(Ljava/lang/String;)Z", |env, args| {
        let value = args.first().and_then(Value::as_object).filter(|id| *id != 0)
            .map(|id| env.get_string_utf(id).map(|text| text.eq_ignore_ascii_case("true"))).transpose()?;
        Ok(Some(Value::Int(i32::from(value.unwrap_or(false)))))
    });
    let character = "Ljava/lang/Character;";
    let classify: [(&str, fn(char) -> bool); 6] = [
        ("isDigit", |c| c.is_numeric() && c.is_ascii_digit() || c.to_digit(10).is_some()),
        ("isLetter", char::is_alphabetic),
        ("isLetterOrDigit", char::is_alphanumeric),
        ("isWhitespace", char::is_whitespace),
        ("isUpperCase", char::is_uppercase),
        ("isLowerCase", char::is_lowercase),
    ];
    for (name, test) in classify {
        define!(jni, character, name, "(C)Z", move |_env, args| {
            let unit = int(args, 0) as u32;
            Ok(Some(Value::Int(i32::from(char::from_u32(unit).is_some_and(test)))))
        });
    }
    for (name, upper) in [("toUpperCase", true), ("toLowerCase", false)] {
        define!(jni, character, name, "(C)C", move |_env, args| {
            let unit = int(args, 0) as u32;
            let converted = char::from_u32(unit).map(|c| {
                let mut mapped = if upper { c.to_uppercase().collect::<Vec<_>>() } else { c.to_lowercase().collect() };
                // Java maps one char to one char: multi-char expansions keep the input.
                if mapped.len() == 1 { mapped.remove(0) } else { c }
            }).map_or(unit, |c| c as u32);
            Ok(Some(Value::Int(converted as i32)))
        });
    }
    define!(jni, character, "valueOf", "(C)Ljava/lang/Character;", move |env, args| {
        boxed(env, "Ljava/lang/Character;", Value::Int(int(args, 0)))
    });
}

fn enum_object(args: &[Value]) -> Result<u32, String> {
    args.first().and_then(Value::as_object).filter(|id| *id != 0)
        .ok_or_else(|| "java.lang.NullPointerException: enum receiver".to_owned())
}

/// java.lang.Object methods for receivers whose static type is Object (e.g. a String
/// reached through a generic collection). Strings compare by content, others by identity.
fn register_object_basics(jni: &mut JniNativeRegistry) {
    const O: &str = "Ljava/lang/Object;";
    define!(jni, O, "equals", "(Ljava/lang/Object;)Z", |env, args| {
        let left = args.first().and_then(Value::as_object).filter(|id| *id != 0)
            .ok_or_else(|| "java.lang.NullPointerException: Object.equals receiver".to_owned())?;
        let right = args.get(1).and_then(Value::as_object).filter(|id| *id != 0);
        let same = match right {
            None => false,
            Some(r) if r == left => true,
            Some(r) => match (env.get_string_utf(left), env.get_string_utf(r)) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            },
        };
        Ok(Some(Value::Int(i32::from(same))))
    });
    define!(jni, O, "hashCode", "()I", |env, args| {
        let id = args.first().and_then(Value::as_object).filter(|id| *id != 0)
            .ok_or_else(|| "java.lang.NullPointerException: Object.hashCode receiver".to_owned())?;
        if let Ok(text) = env.get_string_utf(id) {
            let mut h: i32 = 0;
            for unit in text.encode_utf16() { h = h.wrapping_mul(31).wrapping_add(unit as i32); }
            return Ok(Some(Value::Int(h)));
        }
        Ok(Some(Value::Int(id as i32)))
    });
    // Object.toString default: "binary.name.ClassName@hex(identityHashCode)".
    // Strings and boxed types keep their own registered toString; this handler is
    // the last-resort inherited form for arbitrary app objects.
    define!(jni, O, "toString", "()Ljava/lang/String;", |env, args| {
        let id = args.first().and_then(Value::as_object).filter(|id| *id != 0)
            .ok_or_else(|| "java.lang.NullPointerException: Object.toString receiver".to_owned())?;
        if let Ok(text) = env.get_string_utf(id).map(str::to_owned) {
            return string(env, &text);
        }
        let descriptor = env.heap.get(id)
            .map_err(|error| format!("Object.toString receiver lookup failed: {error:?}"))?
            .class_descriptor().to_owned();
        let binary = descriptor
            .trim_start_matches('[')
            .trim_start_matches('L')
            .trim_end_matches(';')
            .replace('/', ".");
        let name = if descriptor.starts_with('[') {
            format!("[{binary}")
        } else {
            binary
        };
        string(env, &format!("{}@{:x}", name, id))
    });
    // Object.getClass is an interpreter intrinsic (mirror identity); Object.wait
    // and the notification family would need real monitor integration, so they
    // are deliberately not stubbed here.
}

fn register_enum(jni: &mut JniNativeRegistry) {
    const E: &str = "Ljava/lang/Enum;";
    define!(jni, E, "<init>", "(Ljava/lang/String;I)V", |env, args| {
        let id = enum_object(args)?;
        env.set_object_field(id, "name", args.get(1).copied().unwrap_or(Value::Null))?;
        env.set_object_field(id, "ordinal", Value::Int(int(args, 2)))?;
        Ok(None)
    });
    define!(jni, E, "ordinal", "()I", |env, args| env.get_object_field(enum_object(args)?, "ordinal").map(Some));
    for name in ["name", "toString"] {
        define!(jni, E, name, "()Ljava/lang/String;", |env, args| env.get_object_field(enum_object(args)?, "name").map(Some));
    }
    define!(jni, E, "hashCode", "()I", |_env, args| Ok(Some(Value::Int(enum_object(args)? as i32))));
    define!(jni, E, "equals", "(Ljava/lang/Object;)Z", |_env, args| {
        let same = args.get(1).and_then(Value::as_object) == Some(enum_object(args)?);
        Ok(Some(Value::Int(i32::from(same))))
    });
    // Both the erased bridge form and the Enum-typed form javac/D8 emit for Enum<E>.
    for proto in ["(Ljava/lang/Object;)I", "(Ljava/lang/Enum;)I"] {
        define!(jni, E, "compareTo", proto, |env, args| {
            let other = args.get(1).and_then(Value::as_object).filter(|id| *id != 0)
                .ok_or("java.lang.NullPointerException: compareTo argument")?;
            let left = env.get_object_field(enum_object(args)?, "ordinal")?.as_int();
            Ok(Some(Value::Int(left - env.get_object_field(other, "ordinal")?.as_int())))
        });
    }
}

fn long(args: &[Value], index: usize) -> i64 {
    args.get(index).map(Value::as_long).unwrap_or(0)
}

fn double(args: &[Value], index: usize) -> f64 {
    args.get(index).map(Value::as_double).unwrap_or(0.0)
}

fn overflow(kind: &str) -> String {
    format!("java.lang.ArithmeticException: {kind} overflow")
}

fn register_math_and_bits(jni: &mut JniNativeRegistry) {
    const M: &str = "Ljava/lang/Math;";
    let unary: [(&str, fn(f64) -> f64); 14] = [
        ("sin", f64::sin), ("cos", f64::cos), ("tan", f64::tan), ("asin", f64::asin), ("acos", f64::acos),
        ("atan", f64::atan), ("exp", f64::exp), ("log", f64::ln), ("log10", f64::log10), ("cbrt", f64::cbrt),
        ("toRadians", f64::to_radians), ("toDegrees", f64::to_degrees), ("signum", f64::signum), ("sinh", f64::sinh),
    ];
    for (name, function) in unary {
        define!(jni, M, name, "(D)D", move |_env, args| Ok(Some(Value::Double(function(double(args, 0))))));
    }
    define!(jni, M, "atan2", "(DD)D", |_e, a| Ok(Some(Value::Double(double(a, 0).atan2(double(a, 1))))));
    define!(jni, M, "hypot", "(DD)D", |_e, a| Ok(Some(Value::Double(double(a, 0).hypot(double(a, 1))))));
    for (name, int_op, long_op) in [
        ("addExact", i32::checked_add as fn(i32, i32) -> Option<i32>, i64::checked_add as fn(i64, i64) -> Option<i64>),
        ("subtractExact", i32::checked_sub, i64::checked_sub),
        ("multiplyExact", i32::checked_mul, i64::checked_mul),
    ] {
        define!(jni, M, name, "(II)I", move |_e, a| {
            int_op(int(a, 0), int(a, 1)).map(|v| Some(Value::Int(v))).ok_or_else(|| overflow("integer"))
        });
        define!(jni, M, name, "(JJ)J", move |_e, a| {
            long_op(long(a, 0), long(a, 1)).map(|v| Some(Value::Long(v))).ok_or_else(|| overflow("long"))
        });
    }
    define!(jni, M, "toIntExact", "(J)I", |_e, a| {
        i32::try_from(long(a, 0)).map(|v| Some(Value::Int(v))).map_err(|_| overflow("integer"))
    });
    define!(jni, M, "floorDiv", "(II)I", |_e, a| {
        if int(a, 1) == 0 { return Err("java.lang.ArithmeticException: / by zero".into()); }
        Ok(Some(Value::Int(int(a, 0).wrapping_div_euclid(int(a, 1)) - i32::from(int(a, 1) < 0 && int(a, 0).wrapping_rem_euclid(int(a, 1)) != 0))))
    });
    define!(jni, M, "floorMod", "(II)I", |_e, a| {
        if int(a, 1) == 0 { return Err("java.lang.ArithmeticException: / by zero".into()); }
        let (x, y) = (i64::from(int(a, 0)), i64::from(int(a, 1)));
        Ok(Some(Value::Int((((x % y) + y) % y) as i32)))
    });
    define!(jni, M, "floorMod", "(JJ)J", |_e, a| {
        if long(a, 1) == 0 { return Err("java.lang.ArithmeticException: / by zero".into()); }
        let (x, y) = (i128::from(long(a, 0)), i128::from(long(a, 1)));
        Ok(Some(Value::Long((((x % y) + y) % y) as i64)))
    });
    define!(jni, "Ljava/lang/Integer;", "numberOfLeadingZeros", "(I)I", |_e, a| Ok(Some(Value::Int(int(a, 0).leading_zeros() as i32))));
    define!(jni, "Ljava/lang/Integer;", "numberOfTrailingZeros", "(I)I", |_e, a| Ok(Some(Value::Int(int(a, 0).trailing_zeros() as i32))));
    define!(jni, "Ljava/lang/Integer;", "highestOneBit", "(I)I", |_e, a| {
        let v = int(a, 0) as u32;
        Ok(Some(Value::Int(if v == 0 { 0 } else { (1u32 << (31 - v.leading_zeros())) as i32 })))
    });
    define!(jni, "Ljava/lang/Integer;", "signum", "(I)I", |_e, a| Ok(Some(Value::Int(int(a, 0).signum()))));
    define!(jni, "Ljava/lang/Long;", "numberOfLeadingZeros", "(J)I", |_e, a| Ok(Some(Value::Int(long(a, 0).leading_zeros() as i32))));
    define!(jni, "Ljava/lang/Long;", "numberOfTrailingZeros", "(J)I", |_e, a| Ok(Some(Value::Int(long(a, 0).trailing_zeros() as i32))));
    define!(jni, "Ljava/lang/Long;", "bitCount", "(J)I", |_e, a| Ok(Some(Value::Int(long(a, 0).count_ones() as i32))));
    define!(jni, "Ljava/lang/Long;", "signum", "(J)I", |_e, a| Ok(Some(Value::Int(long(a, 0).signum() as i32))));
    define!(jni, "Ljava/lang/Long;", "hashCode", "(J)I", |_e, a| {
        let v = long(a, 0) as u64;
        Ok(Some(Value::Int((v ^ (v >> 32)) as i32)))
    });
}

fn register_android_misc(jni: &mut JniNativeRegistry) {
    const A: &str = "Landroid/app/Activity;";
    // Orientation is stored on the activity; the host decides the actual rotation.
    define!(jni, A, "setRequestedOrientation", "(I)V", |env, args| {
        env.set_object_field(enum_object(args)?, "__stride_requested_orientation", Value::Int(int(args, 1)))?;
        Ok(None)
    });
    define!(jni, A, "getRequestedOrientation", "()I", |env, args| {
        let id = enum_object(args)?;
        let stored = env.get_object_field(id, "__stride_requested_orientation")?.as_int();
        // The field defaults to 0 (landscape) in a fresh object; UNSPECIFIED is -1.
        Ok(Some(Value::Int(if env.heap.has_instance_field(id, "__stride_requested_orientation").unwrap_or(false) { stored } else { -1 })))
    });
    // Abstract JDK bases that app classes (e.g. Kotlin's ArrayDeque) extend: they hold no state.
    for class in ["Ljava/util/AbstractList;", "Ljava/util/AbstractCollection;", "Ljava/util/AbstractSet;",
        "Ljava/util/AbstractMap;", "Ljava/util/AbstractQueue;", "Ljava/util/AbstractSequentialList;", "Ljava/lang/Number;"] {
        define!(jni, class, "<init>", "()V", |_env, _args| Ok(None));
    }
    // This runtime has a single Context object per app, so the application context is
    // the receiver itself; code that needs a distinct Application object is not supported.
    for name in ["getApplicationContext", "getBaseContext"] {
        define!(jni, "Landroid/content/Context;", name, "()Landroid/content/Context;", |_env, args| Ok(args.first().copied()));
    }
    // App-specific "external" storage lives inside the same private sandbox directory.
    for name in ["getExternalFilesDir", "getExternalCacheDir"] {
        let proto = if name == "getExternalFilesDir" { "(Ljava/lang/String;)Ljava/io/File;" } else { "()Ljava/io/File;" };
        define!(jni, "Landroid/content/Context;", name, proto, move |env, args| {
            let package = env.package_name().ok_or("Context directory query before app identity was configured")?.to_owned();
            let mut path = format!("/data/data/{package}/{}", if name == "getExternalFilesDir" { "files/external" } else { "cache/external" });
            if let Some(kind) = args.get(1).and_then(Value::as_object).filter(|id| *id != 0) {
                path = format!("{path}/{}", env.get_string_utf(kind)?);
            }
            let text = env.new_string_utf(&path)?;
            let file = env.heap.allocate_instance("Ljava/io/File;").map_err(|e| format!("{e:?}"))?;
            env.set_object_field(file, "mStridePath", Value::Object(text))?;
            Ok(Some(Value::Object(file)))
        });
    }
    define!(jni, "Landroid/util/TypedValue;", "applyDimension", "(IFLandroid/util/DisplayMetrics;)F", |env, args| {
        let metrics = args.get(2).and_then(Value::as_object).filter(|id| *id != 0)
            .ok_or("java.lang.NullPointerException: DisplayMetrics")?;
        let field = |name: &str| env.get_object_field(metrics, name).map(|v| v.as_float());
        let value = args.get(1).map(Value::as_float).unwrap_or(0.0);
        let converted = match int(args, 0) {
            0 => value,
            1 => value * field("density")?,
            2 => value * field("scaledDensity")?,
            3 => value * field("xdpi")? * (1.0 / 72.0),
            4 => value * field("xdpi")?,
            5 => value * field("xdpi")? * (1.0 / 25.4),
            unit => return Err(format!("java.lang.IllegalArgumentException: Invalid unit {unit}")),
        };
        Ok(Some(Value::Float(converted)))
    });
}

pub(crate) fn register_java_lang(jni: &mut JniNativeRegistry) {
    register_android_misc(jni);
    register_math_and_bits(jni);
    crate::java_util::register_java_util(jni);
    register_enum(jni);
    register_object_basics(jni);
    register_string(jni);
    register_numbers(jni);
    crate::string_builder::register_string_builders(jni);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap::ManagedHeap;

    fn call(jni: &JniNativeRegistry, heap: &mut ManagedHeap, class: &str, name: &str, proto: &str, args: &[Value])
        -> Result<Option<Value>, String>
    {
        let handler = jni.find(class, name, proto).unwrap_or_else(|| panic!("{class}.{name}{proto} missing")).clone();
        handler(&mut JniEnv::new(heap), args)
    }

    fn registry() -> JniNativeRegistry {
        let mut jni = JniNativeRegistry::new();
        register_java_lang(&mut jni);
        jni
    }

    fn read_strings(heap: &ManagedHeap, array: Value) -> Vec<String> {
        let id = array.as_object().unwrap();
        (0..heap.array_length(id).unwrap()).map(|index| {
            let item = heap.get_array_element(id, index as i32).unwrap();
            heap.get_string(item.as_object().unwrap()).unwrap().to_owned()
        }).collect()
    }

    #[test]
    fn string_length_uses_java_utf16_code_units() {
        let (jni, mut heap) = (registry(), ManagedHeap::default());
        let value = heap.allocate_string("A😀Z").unwrap();
        assert_eq!(
            call(&jni, &mut heap, "Ljava/lang/String;", "length", "()I", &[Value::Object(value)]).unwrap(),
            Some(Value::Int(4))
        );
    }

    #[test]
    fn split_follows_java_trailing_empty_and_limit_rules() {
        let (jni, mut heap) = (registry(), ManagedHeap::default());
        let split = |heap: &mut ManagedHeap, input: &str, pattern: &str, limit: Option<i32>| {
            let (value, pattern) = (heap.allocate_string(input).unwrap(), heap.allocate_string(pattern).unwrap());
            let mut args = vec![Value::Object(value), Value::Object(pattern)];
            let proto = match limit {
                Some(limit) => { args.push(Value::Int(limit)); "(Ljava/lang/String;I)[Ljava/lang/String;" }
                None => "(Ljava/lang/String;)[Ljava/lang/String;",
            };
            let result = call(&jni, heap, "Ljava/lang/String;", "split", proto, &args).unwrap().unwrap();
            read_strings(heap, result)
        };
        assert_eq!(split(&mut heap, "a,b,,c,,", ",", None), ["a", "b", "", "c"]);
        assert_eq!(split(&mut heap, "a,b,,c,,", ",", Some(-1)), ["a", "b", "", "c", "", ""]);
        assert_eq!(split(&mut heap, "a,b,c", ",", Some(2)), ["a", "b,c"]);
        assert_eq!(split(&mut heap, "1.5.2", "\\.", None), ["1", "5", "2"]);
        assert_eq!(split(&mut heap, "", ",", None), [""]);
        let (value, pattern) = (heap.allocate_string("a1b").unwrap(), heap.allocate_string("[0-9]").unwrap());
        let parts = call(&jni, &mut heap, "Ljava/lang/String;", "split", "(Ljava/lang/String;)[Ljava/lang/String;",
            &[Value::Object(value), Value::Object(pattern)]).unwrap().unwrap().as_object().unwrap();
        assert_eq!(heap.array_length(parts).unwrap(), 2, "a1b splits on the digit class: [a, b]");
    }

    #[test]
    fn string_queries_use_utf16_indices_and_java_hash() {
        let (jni, mut heap) = (registry(), ManagedHeap::default());
        let value = Value::Object(heap.allocate_string("hello").unwrap());
        assert_eq!(call(&jni, &mut heap, "Ljava/lang/String;", "hashCode", "()I", &[value]).unwrap(),
            Some(Value::Int(99162322)));
        let needle = Value::Object(heap.allocate_string("ll").unwrap());
        assert_eq!(call(&jni, &mut heap, "Ljava/lang/String;", "indexOf", "(Ljava/lang/String;)I",
            &[value, needle]).unwrap(), Some(Value::Int(2)));
        assert_eq!(call(&jni, &mut heap, "Ljava/lang/String;", "charAt", "(I)C", &[value, Value::Int(1)]).unwrap(),
            Some(Value::Int('e' as i32)));
        assert!(call(&jni, &mut heap, "Ljava/lang/String;", "charAt", "(I)C", &[value, Value::Int(9)]).is_err());
    }

    #[test]
    fn enum_base_class_stores_name_and_ordinal() {
        let (jni, mut heap) = (registry(), ManagedHeap::default());
        let (a, b) = (heap.allocate_instance("LColor;").unwrap(), heap.allocate_instance("LColor;").unwrap());
        for (id, name, ordinal) in [(a, "RED", 0), (b, "BLUE", 1)] {
            let label = Value::Object(heap.allocate_string(name).unwrap());
            call(&jni, &mut heap, "Ljava/lang/Enum;", "<init>", "(Ljava/lang/String;I)V",
                &[Value::Object(id), label, Value::Int(ordinal)]).unwrap();
        }
        let ordinal = call(&jni, &mut heap, "Ljava/lang/Enum;", "ordinal", "()I", &[Value::Object(b)]).unwrap();
        assert_eq!(ordinal, Some(Value::Int(1)));
        let order = call(&jni, &mut heap, "Ljava/lang/Enum;", "compareTo", "(Ljava/lang/Object;)I",
            &[Value::Object(a), Value::Object(b)]).unwrap();
        assert_eq!(order, Some(Value::Int(-1)));
        let name = call(&jni, &mut heap, "Ljava/lang/Enum;", "name", "()Ljava/lang/String;", &[Value::Object(a)])
            .unwrap().unwrap();
        assert_eq!(heap.get_string(name.as_object().unwrap()).unwrap(), "RED");
    }

    #[test]
    fn exact_math_and_bit_operations_follow_java() {
        let (jni, mut heap) = (registry(), ManagedHeap::default());
        let math = |heap: &mut ManagedHeap, class: &str, name: &str, proto: &str, args: &[Value]| call(&jni, heap, class, name, proto, args);
        assert_eq!(math(&mut heap, "Ljava/lang/Long;", "numberOfLeadingZeros", "(J)I", &[Value::Long(1)]).unwrap(), Some(Value::Int(63)));
        assert_eq!(math(&mut heap, "Ljava/lang/Math;", "floorMod", "(II)I", &[Value::Int(-7), Value::Int(3)]).unwrap(), Some(Value::Int(2)));
        assert_eq!(math(&mut heap, "Ljava/lang/Math;", "floorDiv", "(II)I", &[Value::Int(-7), Value::Int(2)]).unwrap(), Some(Value::Int(-4)));
        assert_eq!(math(&mut heap, "Ljava/lang/Math;", "multiplyExact", "(JJ)J", &[Value::Long(6), Value::Long(7)]).unwrap(), Some(Value::Long(42)));
        let error = math(&mut heap, "Ljava/lang/Math;", "addExact", "(II)I", &[Value::Int(i32::MAX), Value::Int(1)]).unwrap_err();
        assert!(error.contains("ArithmeticException"));
        assert!(math(&mut heap, "Ljava/lang/Math;", "toIntExact", "(J)I", &[Value::Long(1 << 40)]).is_err());
    }

    #[test]
    fn dimension_units_use_display_metrics() {
        let (jni, mut heap) = (registry(), ManagedHeap::default());
        let metrics = heap.allocate_instance("Landroid/util/DisplayMetrics;").unwrap();
        heap.set_instance_field(metrics, "density", Value::Float(2.0)).unwrap();
        heap.set_instance_field(metrics, "scaledDensity", Value::Float(3.0)).unwrap();
        heap.set_instance_field(metrics, "xdpi", Value::Float(144.0)).unwrap();
        let apply = |heap: &mut ManagedHeap, unit: i32| call(&jni, heap, "Landroid/util/TypedValue;", "applyDimension",
            "(IFLandroid/util/DisplayMetrics;)F", &[Value::Int(unit), Value::Float(10.0), Value::Object(metrics)]).unwrap();
        assert_eq!(apply(&mut heap, 0), Some(Value::Float(10.0)));
        assert_eq!(apply(&mut heap, 1), Some(Value::Float(20.0)));
        assert_eq!(apply(&mut heap, 2), Some(Value::Float(30.0)));
        assert_eq!(apply(&mut heap, 3), Some(Value::Float(20.0)));
        let activity = Value::Object(heap.allocate_instance("Landroid/app/Activity;").unwrap());
        assert_eq!(call(&jni, &mut heap, "Landroid/app/Activity;", "getRequestedOrientation", "()I", &[activity]).unwrap(), Some(Value::Int(-1)));
        call(&jni, &mut heap, "Landroid/app/Activity;", "setRequestedOrientation", "(I)V", &[activity, Value::Int(1)]).unwrap();
        assert_eq!(call(&jni, &mut heap, "Landroid/app/Activity;", "getRequestedOrientation", "()I", &[activity]).unwrap(), Some(Value::Int(1)));
    }

    #[test]
    fn number_parsing_and_formatting_match_java() {
        let (jni, mut heap) = (registry(), ManagedHeap::default());
        let parse = |heap: &mut ManagedHeap, input: &str| {
            let value = heap.allocate_string(input).unwrap();
            call(&jni, heap, "Ljava/lang/Integer;", "parseInt", "(Ljava/lang/String;)I", &[Value::Object(value)])
        };
        assert_eq!(parse(&mut heap, "-2048").unwrap(), Some(Value::Int(-2048)));
        assert_eq!(parse(&mut heap, "+7").unwrap(), Some(Value::Int(7)));
        for bad in ["", "12x", "2147483648", "+-1", " 1"] {
            assert!(parse(&mut heap, bad).unwrap_err().contains("NumberFormatException"), "{bad:?}");
        }
        assert_eq!(double_to_string(2.0), "2.0");
        assert_eq!(double_to_string(0.5), "0.5");
        assert_eq!(double_to_string(1.0e7), "1.0E7");
        assert_eq!(double_to_string(0.0001), "1.0E-4");
        assert_eq!(double_to_string(-0.0), "-0.0");
        assert_eq!(float_to_string(0.1), "0.1");
    }
}
