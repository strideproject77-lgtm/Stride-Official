//! `java.lang.StringBuilder` / `StringBuffer`. The buffer lives on the guest
//! object (`__stride_builder_value`), so builders stay independent and traceable.
//! Indices are UTF-16 code units like Java.
use crate::java_lang::{double_to_string, float_to_string, from_units, stringify, units};
use crate::jni::{JniEnv, JniNativeRegistry};
use crate::types::Value;

const FIELD: &str = "__stride_builder_value";

/// Current contents of a builder (empty when it was never constructed).
pub(crate) fn contents(env: &JniEnv<'_>, id: u32) -> String {
    env.get_object_field(id, FIELD).ok().and_then(|v| v.as_object()).filter(|s| *s != 0)
        .and_then(|s| env.get_string_utf(s).ok()).unwrap_or("").to_owned()
}

fn receiver(args: &[Value]) -> Result<u32, String> {
    args.first().and_then(Value::as_object).filter(|id| *id != 0)
        .ok_or_else(|| "java.lang.NullPointerException: StringBuilder receiver".to_owned())
}

fn store(env: &mut JniEnv<'_>, id: u32, value: &str) -> Result<(), String> {
    let text = env.new_string_utf(value)?;
    env.set_object_field(id, FIELD, Value::Object(text))
}

fn int(args: &[Value], index: usize) -> i32 {
    args.get(index).map(Value::as_int).unwrap_or(0)
}

fn bounds(what: &str, index: i32, length: usize) -> String {
    format!("java.lang.StringIndexOutOfBoundsException: {what} {index}, length {length}")
}

fn range(start: i32, end: i32, length: usize) -> Result<(usize, usize), String> {
    let end = end.min(length as i32);
    if start < 0 || start > end {
        return Err(bounds("start", start, length));
    }
    Ok((start as usize, end as usize))
}

fn register_for(jni: &mut JniNativeRegistry, class: &'static str) {
    let this = format!("L{};", class.trim_matches(|c| c == 'L' || c == ';'));
    let ret = this.clone();
    let proto = move |params: &str| format!("({params}){ret}");

    jni.register(class, "<init>", "()V", |env, args| {
        store(env, receiver(args)?, "")?;
        Ok(None)
    });
    jni.register(class, "<init>", "(I)V", |env, args| {
        if int(args, 1) < 0 {
            return Err("java.lang.NegativeArraySizeException".into());
        }
        store(env, receiver(args)?, "")?;
        Ok(None)
    });
    for param in ["Ljava/lang/String;", "Ljava/lang/CharSequence;"] {
        jni.register(class, "<init>", &format!("({param})V"), |env, args| {
            let initial = stringify(env, args.get(1).copied().unwrap_or(Value::Null))?;
            if args.get(1).and_then(Value::as_object).unwrap_or(0) == 0 {
                return Err("java.lang.NullPointerException: initial text".into());
            }
            store(env, receiver(args)?, &initial)?;
            Ok(None)
        });
    }

    // append: every overload renders its argument like Java, null as "null".
    type Render = fn(&JniEnv<'_>, Value) -> Result<String, String>;
    let appends: [(&str, Render); 10] = [
        ("Ljava/lang/String;", |e, v| stringify(e, v)),
        ("Ljava/lang/Object;", |e, v| stringify(e, v)),
        ("Ljava/lang/CharSequence;", |e, v| stringify(e, v)),
        ("I", |_, v| Ok(v.as_int().to_string())),
        ("J", |_, v| Ok(v.as_long().to_string())),
        ("C", |_, v| Ok(from_units(&[v.as_int() as u16]))),
        ("Z", |_, v| Ok((v.as_int() != 0).to_string())),
        ("F", |_, v| Ok(float_to_string(v.as_float()))),
        ("D", |_, v| Ok(double_to_string(v.as_double()))),
        ("[C", |e, v| {
            let id = v.as_object().filter(|id| *id != 0).ok_or("java.lang.NullPointerException: char[]")?;
            let length = e.heap.array_length(id).map_err(|x| format!("{x:?}"))?;
            let mut out = Vec::with_capacity(length);
            for index in 0..length {
                out.push(e.heap.get_array_element(id, index as i32).map_err(|x| format!("{x:?}"))?.as_int() as u16);
            }
            Ok(from_units(&out))
        }),
    ];
    for (param, render) in appends {
        jni.register(class, "append", &proto(param), move |env, args| {
            let id = receiver(args)?;
            let piece = render(env, args.get(1).copied().unwrap_or(Value::Null))?;
            let current = contents(env, id);
            store(env, id, &(current + &piece))?;
            Ok(Some(Value::Object(id)))
        });
    }
    jni.register(class, "append", &proto("Ljava/lang/CharSequence;II"), |env, args| {
        let id = receiver(args)?;
        let sequence = units(&stringify(env, args.get(1).copied().unwrap_or(Value::Null))?);
        let (start, end) = range(int(args, 2), int(args, 3), sequence.len())?;
        let current = contents(env, id);
        store(env, id, &(current + &from_units(&sequence[start..end])))?;
        Ok(Some(Value::Object(id)))
    });

    jni.register(class, "toString", "()Ljava/lang/String;", |env, args| {
        let value = contents(env, receiver(args)?);
        env.new_string_utf(&value).map(|id| Some(Value::Object(id)))
    });
    jni.register(class, "length", "()I", |env, args| {
        Ok(Some(Value::Int(units(&contents(env, receiver(args)?)).len() as i32)))
    });
    jni.register(class, "isEmpty", "()Z", |env, args| {
        Ok(Some(Value::Int(i32::from(contents(env, receiver(args)?).is_empty()))))
    });
    jni.register(class, "charAt", "(I)C", |env, args| {
        let value = units(&contents(env, receiver(args)?));
        let index = int(args, 1);
        usize::try_from(index).ok().and_then(|i| value.get(i)).map(|u| Some(Value::Int(i32::from(*u))))
            .ok_or_else(|| bounds("index", index, value.len()))
    });
    jni.register(class, "setLength", "(I)V", |env, args| {
        let id = receiver(args)?;
        let mut value = units(&contents(env, id));
        let length = usize::try_from(int(args, 1)).map_err(|_| bounds("length", int(args, 1), value.len()))?;
        value.resize(length, 0);
        store(env, id, &from_units(&value))?;
        Ok(None)
    });
    jni.register(class, "setCharAt", "(IC)V", |env, args| {
        let id = receiver(args)?;
        let mut value = units(&contents(env, id));
        let index = int(args, 1);
        let slot = usize::try_from(index).ok().filter(|i| *i < value.len()).ok_or_else(|| bounds("index", index, value.len()))?;
        value[slot] = int(args, 2) as u16;
        store(env, id, &from_units(&value))?;
        Ok(None)
    });
    jni.register(class, "deleteCharAt", &proto("I"), |env, args| {
        let id = receiver(args)?;
        let mut value = units(&contents(env, id));
        let index = int(args, 1);
        let slot = usize::try_from(index).ok().filter(|i| *i < value.len()).ok_or_else(|| bounds("index", index, value.len()))?;
        value.remove(slot);
        store(env, id, &from_units(&value))?;
        Ok(Some(Value::Object(id)))
    });
    jni.register(class, "delete", &proto("II"), |env, args| {
        let id = receiver(args)?;
        let mut value = units(&contents(env, id));
        let (start, end) = range(int(args, 1), int(args, 2), value.len())?;
        value.drain(start..end);
        store(env, id, &from_units(&value))?;
        Ok(Some(Value::Object(id)))
    });
    jni.register(class, "replace", &proto("IILjava/lang/String;"), |env, args| {
        let id = receiver(args)?;
        let mut value = units(&contents(env, id));
        let (start, end) = range(int(args, 1), int(args, 2), value.len())?;
        let with = units(&stringify(env, args.get(3).copied().unwrap_or(Value::Null))?);
        value.splice(start..end, with);
        store(env, id, &from_units(&value))?;
        Ok(Some(Value::Object(id)))
    });
    for param in ["Ljava/lang/String;", "C", "I", "Ljava/lang/Object;"] {
        jni.register(class, "insert", &proto(&format!("I{param}")), move |env, args| {
            let id = receiver(args)?;
            let mut value = units(&contents(env, id));
            let offset = int(args, 1);
            let at = usize::try_from(offset).ok().filter(|o| *o <= value.len()).ok_or_else(|| bounds("offset", offset, value.len()))?;
            let piece = match param {
                "C" => from_units(&[int(args, 2) as u16]),
                "I" => int(args, 2).to_string(),
                _ => stringify(env, args.get(2).copied().unwrap_or(Value::Null))?,
            };
            value.splice(at..at, units(&piece));
            store(env, id, &from_units(&value))?;
            Ok(Some(Value::Object(id)))
        });
    }
    jni.register(class, "reverse", &proto(""), |env, args| {
        let id = receiver(args)?;
        let reversed: String = contents(env, id).chars().rev().collect();
        store(env, id, &reversed)?;
        Ok(Some(Value::Object(id)))
    });
    jni.register(class, "indexOf", "(Ljava/lang/String;)I", |env, args| {
        let value = units(&contents(env, receiver(args)?));
        let needle = units(&stringify(env, args.get(1).copied().unwrap_or(Value::Null))?);
        let found = (0..=value.len().saturating_sub(needle.len())).find(|at| value[*at..].starts_with(&needle) && needle.len() <= value.len());
        Ok(Some(Value::Int(found.map_or(-1, |at| at as i32))))
    });
    for (param, whole) in [("I", true), ("II", false)] {
        jni.register(class, "substring", &format!("({param})Ljava/lang/String;"), move |env, args| {
            let value = units(&contents(env, receiver(args)?));
            let end = if whole { value.len() as i32 } else { int(args, 2) };
            if end > value.len() as i32 {
                return Err(bounds("end", end, value.len()));
            }
            let (start, end) = range(int(args, 1), end, value.len())?;
            env.new_string_utf(&from_units(&value[start..end])).map(|id| Some(Value::Object(id)))
        });
    }
}

pub(crate) fn register_string_builders(jni: &mut JniNativeRegistry) {
    register_for(jni, "Ljava/lang/StringBuilder;");
    register_for(jni, "Ljava/lang/StringBuffer;");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap::ManagedHeap;

    fn run(jni: &JniNativeRegistry, heap: &mut ManagedHeap, name: &str, proto: &str, args: &[Value]) -> Result<Option<Value>, String> {
        let handler = jni.find("Ljava/lang/StringBuilder;", name, proto).unwrap_or_else(|| panic!("{name}{proto}")).clone();
        handler(&mut JniEnv::new(heap), args)
    }

    #[test]
    fn append_handles_null_and_every_primitive_like_java() {
        let mut jni = JniNativeRegistry::new();
        register_string_builders(&mut jni);
        let mut heap = ManagedHeap::default();
        let sb = Value::Object(heap.allocate_instance("Ljava/lang/StringBuilder;").unwrap());
        run(&jni, &mut heap, "<init>", "()V", &[sb]).unwrap();
        let text = Value::Object(heap.allocate_string("a").unwrap());
        let chain = |heap: &mut ManagedHeap, proto: &str, value: Value| {
            run(&jni, heap, "append", &format!("({proto})Ljava/lang/StringBuilder;"), &[sb, value]).unwrap();
        };
        chain(&mut heap, "Ljava/lang/String;", text);
        chain(&mut heap, "Ljava/lang/String;", Value::Object(0)); // null String
        chain(&mut heap, "Ljava/lang/Object;", Value::Null);
        chain(&mut heap, "C", Value::Int('x' as i32));
        chain(&mut heap, "Z", Value::Int(1));
        chain(&mut heap, "J", Value::Long(-5));
        chain(&mut heap, "D", Value::Double(2.0));
        chain(&mut heap, "I", Value::Int(7));
        let out = run(&jni, &mut heap, "toString", "()Ljava/lang/String;", &[sb]).unwrap().unwrap();
        assert_eq!(heap.get_string(out.as_object().unwrap()).unwrap(), "anullnullxtrue-52.07");
    }

    #[test]
    fn editing_operations_validate_bounds() {
        let mut jni = JniNativeRegistry::new();
        register_string_builders(&mut jni);
        let mut heap = ManagedHeap::default();
        let initial = Value::Object(heap.allocate_string("hello").unwrap());
        let sb = Value::Object(heap.allocate_instance("Ljava/lang/StringBuilder;").unwrap());
        run(&jni, &mut heap, "<init>", "(Ljava/lang/String;)V", &[sb, initial]).unwrap();
        let ret = "Ljava/lang/StringBuilder;";
        run(&jni, &mut heap, "reverse", &format!("(){ret}"), &[sb]).unwrap();
        run(&jni, &mut heap, "deleteCharAt", &format!("(I){ret}"), &[sb, Value::Int(0)]).unwrap();
        run(&jni, &mut heap, "insert", &format!("(IC){ret}"), &[sb, Value::Int(0), Value::Int('H' as i32)]).unwrap();
        let out = run(&jni, &mut heap, "toString", "()Ljava/lang/String;", &[sb]).unwrap().unwrap();
        assert_eq!(heap.get_string(out.as_object().unwrap()).unwrap(), "Hlleh");
        assert_eq!(run(&jni, &mut heap, "length", "()I", &[sb]).unwrap(), Some(Value::Int(5)));
        assert!(run(&jni, &mut heap, "charAt", "(I)C", &[sb, Value::Int(5)]).unwrap_err().contains("StringIndexOutOfBounds"));
        assert!(run(&jni, &mut heap, "delete", &format!("(II){ret}"), &[sb, Value::Int(3), Value::Int(1)]).is_err());
    }
}
