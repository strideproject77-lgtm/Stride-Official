//! `java.util.regex.Pattern` / `Matcher` over the in-crate regex engine.
use crate::jni::{JniEnv, JniNativeRegistry};
use crate::regex::{self, Captures};
use crate::types::Value;

macro_rules! define {
    ($jni:expr, $class:expr, $name:expr, $proto:expr, $handler:expr) => {
        if $jni.find($class, $name, $proto).is_none() { $jni.register($class, $name, $proto, $handler); }
    };
}

const P: &str = "Ljava/util/regex/Pattern;";
const M: &str = "Ljava/util/regex/Matcher;";

fn object(args: &[Value], index: usize, what: &str) -> Result<u32, String> {
    args.get(index).and_then(Value::as_object).filter(|id| *id != 0)
        .ok_or_else(|| format!("java.lang.NullPointerException: {what}"))
}
fn int(args: &[Value], index: usize) -> i32 { args.get(index).map_or(0, Value::as_int) }
fn flag(value: bool) -> Result<Option<Value>, String> { Ok(Some(Value::Int(i32::from(value)))) }

fn new_pattern(env: &mut JniEnv<'_>, pattern: &str, flags: i32) -> Result<u32, String> {
    regex::compile(pattern, flags)?; // surfaces PatternSyntaxException eagerly, like Java
    let id = env.heap.allocate_instance(P).map_err(|e| format!("{e:?}"))?;
    let text = env.new_string_utf(pattern)?;
    env.set_object_field(id, "mStridePattern", Value::Object(text))?;
    env.set_object_field(id, "mStrideFlags", Value::Int(flags))?;
    Ok(id)
}

struct State { chars: Vec<char>, regex: std::rc::Rc<regex::Regex>, next: usize, region_end: usize }

fn state(env: &JniEnv<'_>, matcher: u32) -> Result<State, String> {
    let get = |name: &str| env.get_object_field(matcher, name);
    let input = env.get_string_utf(get("mStrideInput")?.as_object().unwrap_or(0))?.to_owned();
    let pattern = env.get_string_utf(get("mStridePattern")?.as_object().unwrap_or(0))?.to_owned();
    let chars: Vec<char> = input.chars().collect();
    Ok(State {
        regex: regex::compile(&pattern, get("mStrideFlags")?.as_int())?,
        next: get("mStrideNext")?.as_int().max(0) as usize,
        region_end: chars.len(),
        chars,
    })
}

fn store(env: &mut JniEnv<'_>, matcher: u32, caps: Option<&Captures>, next: usize) -> Result<(), String> {
    env.set_object_field(matcher, "mStrideNext", Value::Int(next as i32))?;
    env.set_object_field(matcher, "mStrideMatched", Value::Int(i32::from(caps.is_some())))?;
    if let Some(caps) = caps {
        for (i, group) in caps.iter().enumerate() {
            let (s, e) = group.map_or((-1, -1), |(s, e)| (s as i32, e as i32));
            env.set_object_field(matcher, &format!("mStrideGroup{i}s"), Value::Int(s))?;
            env.set_object_field(matcher, &format!("mStrideGroup{i}e"), Value::Int(e))?;
        }
    }
    Ok(())
}

fn bounds(env: &JniEnv<'_>, matcher: u32, group: i32) -> Result<(i32, i32), String> {
    if env.get_object_field(matcher, "mStrideMatched")?.as_int() == 0 {
        return Err("java.lang.IllegalStateException: No match found".into());
    }
    let pattern = env.get_string_utf(env.get_object_field(matcher, "mStridePattern")?.as_object().unwrap_or(0))?.to_owned();
    let flags = env.get_object_field(matcher, "mStrideFlags")?.as_int();
    if group < 0 || group as usize > regex::compile(&pattern, flags)?.group_count() {
        return Err(format!("java.lang.IndexOutOfBoundsException: No group {group}"));
    }
    Ok((env.get_object_field(matcher, &format!("mStrideGroup{group}s"))?.as_int(),
        env.get_object_field(matcher, &format!("mStrideGroup{group}e"))?.as_int()))
}

fn substring(chars: &[char], s: i32, e: i32) -> String { chars[s as usize..e as usize].iter().collect() }

fn run(env: &mut JniEnv<'_>, matcher: u32, anchored_full: bool, anchored_start: bool, from: Option<usize>) -> Result<bool, String> {
    let st = state(env, matcher)?;
    let start = from.unwrap_or(st.next);
    if !anchored_full && !anchored_start && start > st.region_end { store(env, matcher, None, st.region_end + 1)?; return Ok(false); }
    let caps = if anchored_full || anchored_start { st.regex.match_at(&st.chars, 0, anchored_full) }
        else { st.regex.find_from(&st.chars, start) };
    let next = caps.as_ref().and_then(|c| c[0]).map_or(st.region_end + 1, |(s, e)| if e == s { e + 1 } else { e });
    store(env, matcher, caps.as_ref(), next)?;
    Ok(caps.is_some())
}

pub(crate) fn register_java_regex(jni: &mut JniNativeRegistry) {
    define!(jni, P, "compile", "(Ljava/lang/String;)Ljava/util/regex/Pattern;", |env, a| {
        let text = env.get_string_utf(object(a, 0, "regex")?)?.to_owned();
        new_pattern(env, &text, 0).map(|id| Some(Value::Object(id)))
    });
    define!(jni, P, "compile", "(Ljava/lang/String;I)Ljava/util/regex/Pattern;", |env, a| {
        let text = env.get_string_utf(object(a, 0, "regex")?)?.to_owned();
        new_pattern(env, &text, int(a, 1)).map(|id| Some(Value::Object(id)))
    });
    define!(jni, P, "matches", "(Ljava/lang/String;Ljava/lang/CharSequence;)Z", |env, a| {
        let regex = regex::compile(env.get_string_utf(object(a, 0, "regex")?)?, 0)?;
        let input: Vec<char> = crate::java_lang::stringify(env, a.get(1).copied().unwrap_or(Value::Null))?.chars().collect();
        flag(regex.match_at(&input, 0, true).is_some())
    });
    for name in ["pattern", "toString"] {
        define!(jni, P, name, "()Ljava/lang/String;", |env, a| env.get_object_field(object(a, 0, "Pattern")?, "mStridePattern").map(Some));
    }
    define!(jni, P, "flags", "()I", |env, a| env.get_object_field(object(a, 0, "Pattern")?, "mStrideFlags").map(Some));
    define!(jni, P, "quote", "(Ljava/lang/String;)Ljava/lang/String;", |env, a| {
        let text = env.get_string_utf(object(a, 0, "s")?)?.to_owned();
        env.new_string_utf(&format!("\\Q{text}\\E")).map(|id| Some(Value::Object(id)))
    });
    define!(jni, P, "matcher", "(Ljava/lang/CharSequence;)Ljava/util/regex/Matcher;", |env, a| {
        let pattern = object(a, 0, "Pattern")?;
        let input = crate::java_lang::stringify(env, a.get(1).copied().unwrap_or(Value::Null))?;
        let matcher = env.heap.allocate_instance(M).map_err(|e| format!("{e:?}"))?;
        let input = env.new_string_utf(&input)?;
        env.set_object_field(matcher, "mStrideInput", Value::Object(input))?;
        env.set_object_field(matcher, "mStridePattern", env.get_object_field(pattern, "mStridePattern")?)?;
        env.set_object_field(matcher, "mStrideFlags", env.get_object_field(pattern, "mStrideFlags")?)?;
        env.set_object_field(matcher, "mStrideNext", Value::Int(0))?;
        env.set_object_field(matcher, "mStrideMatched", Value::Int(0))?;
        Ok(Some(Value::Object(matcher)))
    });
    define!(jni, P, "split", "(Ljava/lang/CharSequence;)[Ljava/lang/String;", |env, a| {
        let pattern = env.get_string_utf(env.get_object_field(object(a, 0, "Pattern")?, "mStridePattern")?.as_object().unwrap_or(0))?.to_owned();
        let flags = env.get_object_field(object(a, 0, "Pattern")?, "mStrideFlags")?.as_int();
        let input = crate::java_lang::stringify(env, a.get(1).copied().unwrap_or(Value::Null))?;
        let compiled = regex::compile(&pattern, flags)?;
        let parts = regex::split(&compiled, &input, 0);
        let array = env.heap.allocate_array("[Ljava/lang/String;", parts.len() as i32).map_err(|e| format!("{e:?}"))?;
        for (i, part) in parts.iter().enumerate() {
            let id = env.new_string_utf(part)?;
            env.heap.set_array_element(array, i as i32, Value::Object(id)).map_err(|e| format!("{e:?}"))?;
        }
        Ok(Some(Value::Object(array)))
    });

    define!(jni, M, "matches", "()Z", |env, a| { let m = object(a, 0, "Matcher")?; flag(run(env, m, true, false, None)?) });
    define!(jni, M, "lookingAt", "()Z", |env, a| { let m = object(a, 0, "Matcher")?; flag(run(env, m, false, true, None)?) });
    define!(jni, M, "find", "()Z", |env, a| { let m = object(a, 0, "Matcher")?; flag(run(env, m, false, false, None)?) });
    define!(jni, M, "find", "(I)Z", |env, a| {
        let m = object(a, 0, "Matcher")?;
        let length = state(env, m)?.chars.len();
        let from = int(a, 1);
        if from < 0 || from as usize > length { return Err("java.lang.IndexOutOfBoundsException: Illegal start index".into()); }
        flag(run(env, m, false, false, Some(from as usize))?)
    });
    define!(jni, M, "reset", "()Ljava/util/regex/Matcher;", |env, a| {
        let m = object(a, 0, "Matcher")?;
        store(env, m, None, 0)?;
        Ok(Some(Value::Object(m)))
    });
    define!(jni, M, "groupCount", "()I", |env, a| Ok(Some(Value::Int(state(env, object(a, 0, "Matcher")?)?.regex.group_count() as i32))));
    for (name, end) in [("start", false), ("end", true)] {
        define!(jni, M, name, "()I", move |env, a| { let (s, e) = bounds(env, object(a, 0, "Matcher")?, 0)?; Ok(Some(Value::Int(if end { e } else { s }))) });
        define!(jni, M, name, "(I)I", move |env, a| { let (s, e) = bounds(env, object(a, 0, "Matcher")?, int(a, 1))?; Ok(Some(Value::Int(if end { e } else { s }))) });
    }
    for proto in ["()Ljava/lang/String;", "(I)Ljava/lang/String;"] {
        define!(jni, M, "group", proto, |env, a| {
            let m = object(a, 0, "Matcher")?;
            let group = if a.len() > 1 { int(a, 1) } else { 0 };
            let (s, e) = bounds(env, m, group)?;
            if s < 0 { return Ok(Some(Value::Null)); }
            let chars = state(env, m)?.chars;
            env.new_string_utf(&substring(&chars, s, e)).map(|id| Some(Value::Object(id)))
        });
    }
    for (name, all) in [("replaceAll", true), ("replaceFirst", false)] {
        define!(jni, M, name, "(Ljava/lang/String;)Ljava/lang/String;", move |env, a| {
            let m = object(a, 0, "Matcher")?;
            let st = state(env, m)?;
            let replacement = env.get_string_utf(object(a, 1, "replacement")?)?.to_owned();
            let input: String = st.chars.iter().collect();
            env.new_string_utf(&regex::replace(&st.regex, &input, &replacement, all)?).map(|id| Some(Value::Object(id)))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap::ManagedHeap;

    fn call(jni: &JniNativeRegistry, heap: &mut ManagedHeap, class: &str, name: &str, proto: &str, args: &[Value]) -> Result<Option<Value>, String> {
        let handler = jni.find(class, name, proto).unwrap_or_else(|| panic!("{class}.{name}{proto}")).clone();
        handler(&mut JniEnv::new(heap), args)
    }

    #[test]
    fn matcher_find_group_start_end_and_replace() {
        let mut jni = JniNativeRegistry::new();
        register_java_regex(&mut jni);
        let mut heap = ManagedHeap::default();
        let (pattern_text, input) = (heap.allocate_string(r"(\w+)=(\d+)").unwrap(), heap.allocate_string("a=1, bb=22").unwrap());
        let pattern = call(&jni, &mut heap, P, "compile", "(Ljava/lang/String;)Ljava/util/regex/Pattern;", &[Value::Object(pattern_text)]).unwrap().unwrap();
        let matcher = call(&jni, &mut heap, P, "matcher", "(Ljava/lang/CharSequence;)Ljava/util/regex/Matcher;", &[pattern, Value::Object(input)]).unwrap().unwrap();
        let mut found = Vec::new();
        while call(&jni, &mut heap, M, "find", "()Z", &[matcher]).unwrap() == Some(Value::Int(1)) {
            let group = call(&jni, &mut heap, M, "group", "(I)Ljava/lang/String;", &[matcher, Value::Int(2)]).unwrap().unwrap();
            let start = call(&jni, &mut heap, M, "start", "()I", &[matcher]).unwrap().unwrap().as_int();
            found.push((heap.get_string(group.as_object().unwrap()).unwrap().to_owned(), start));
        }
        assert_eq!(found, [("1".to_owned(), 0), ("22".to_owned(), 5)]);
        assert!(call(&jni, &mut heap, M, "group", "()Ljava/lang/String;", &[matcher]).is_err(), "no current match");
        let replacement = heap.allocate_string("$2:$1").unwrap();
        let replaced = call(&jni, &mut heap, M, "replaceAll", "(Ljava/lang/String;)Ljava/lang/String;", &[matcher, Value::Object(replacement)]).unwrap().unwrap();
        assert_eq!(heap.get_string(replaced.as_object().unwrap()).unwrap(), "1:a, 22:bb");
        let bad = heap.allocate_string("(").unwrap();
        assert!(call(&jni, &mut heap, P, "compile", "(Ljava/lang/String;)Ljava/util/regex/Pattern;", &[Value::Object(bad)]).is_err());
    }

    #[test]
    fn matches_requires_the_whole_input_while_looking_at_requires_a_prefix() {
        let mut jni = JniNativeRegistry::new();
        register_java_regex(&mut jni);
        let mut heap = ManagedHeap::default();
        let (pattern_text, input) = (heap.allocate_string("ab").unwrap(), heap.allocate_string("abc").unwrap());
        let pattern = call(&jni, &mut heap, P, "compile", "(Ljava/lang/String;)Ljava/util/regex/Pattern;", &[Value::Object(pattern_text)]).unwrap().unwrap();
        let matcher = call(&jni, &mut heap, P, "matcher", "(Ljava/lang/CharSequence;)Ljava/util/regex/Matcher;", &[pattern, Value::Object(input)]).unwrap().unwrap();
        assert_eq!(call(&jni, &mut heap, M, "matches", "()Z", &[matcher]).unwrap(), Some(Value::Int(0)));
        assert_eq!(call(&jni, &mut heap, M, "lookingAt", "()Z", &[matcher]).unwrap(), Some(Value::Int(1)));
    }
}
