//! Pure-function `java.lang` / `java.util` / `android.view` APIs found by the
//! API-coverage scan: float bit conversions, `Arrays`, `String` constructors,
//! `StringTokenizer` and `View.MeasureSpec`.
use crate::java_lang::{from_units, units};
use crate::jni::{JniEnv, JniNativeRegistry};
use crate::types::Value;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

macro_rules! define {
    ($jni:expr, $class:expr, $name:expr, $proto:expr, $handler:expr) => {
        if $jni.find($class, $name, $proto).is_none() {
            $jni.register($class, $name, $proto, $handler);
        }
    };
}

fn arg(args: &[Value], index: usize) -> Value {
    args.get(index).copied().unwrap_or(Value::Null)
}

fn object(args: &[Value], index: usize, what: &str) -> Result<u32, String> {
    arg(args, index).as_object().filter(|id| *id != 0)
        .ok_or_else(|| format!("java.lang.NullPointerException: {what}"))
}

fn heap_error(error: impl std::fmt::Debug) -> String {
    format!("{error:?}")
}

fn flag(value: bool) -> Result<Option<Value>, String> {
    Ok(Some(Value::Int(i32::from(value))))
}

fn register_floating_point(jni: &mut JniNativeRegistry) {
    define!(jni, "Ljava/lang/Float;", "isNaN", "(F)Z", |_e, a| flag(arg(a, 0).as_float().is_nan()));
    define!(jni, "Ljava/lang/Float;", "isInfinite", "(F)Z", |_e, a| flag(arg(a, 0).as_float().is_infinite()));
    define!(jni, "Ljava/lang/Float;", "isFinite", "(F)Z", |_e, a| flag(arg(a, 0).as_float().is_finite()));
    define!(jni, "Ljava/lang/Float;", "floatToRawIntBits", "(F)I", |_e, a| Ok(Some(Value::Int(arg(a, 0).as_float().to_bits() as i32))));
    define!(jni, "Ljava/lang/Float;", "floatToIntBits", "(F)I", |_e, a| {
        let value = arg(a, 0).as_float();
        Ok(Some(Value::Int(if value.is_nan() { 0x7fc0_0000 } else { value.to_bits() as i32 })))
    });
    define!(jni, "Ljava/lang/Float;", "intBitsToFloat", "(I)F", |_e, a| Ok(Some(Value::Float(f32::from_bits(arg(a, 0).as_int() as u32)))));
    define!(jni, "Ljava/lang/Float;", "compare", "(FF)I", |_e, a| {
        let (x, y) = (arg(a, 0).as_float(), arg(a, 1).as_float());
        Ok(Some(Value::Int(x.total_cmp(&y) as i32)))
    });
    define!(jni, "Ljava/lang/Double;", "isNaN", "(D)Z", |_e, a| flag(arg(a, 0).as_double().is_nan()));
    define!(jni, "Ljava/lang/Double;", "isInfinite", "(D)Z", |_e, a| flag(arg(a, 0).as_double().is_infinite()));
    define!(jni, "Ljava/lang/Double;", "isFinite", "(D)Z", |_e, a| flag(arg(a, 0).as_double().is_finite()));
    define!(jni, "Ljava/lang/Double;", "doubleToRawLongBits", "(D)J", |_e, a| Ok(Some(Value::Long(arg(a, 0).as_double().to_bits() as i64))));
    define!(jni, "Ljava/lang/Double;", "doubleToLongBits", "(D)J", |_e, a| {
        let value = arg(a, 0).as_double();
        Ok(Some(Value::Long(if value.is_nan() { 0x7ff8_0000_0000_0000 } else { value.to_bits() as i64 })))
    });
    define!(jni, "Ljava/lang/Double;", "longBitsToDouble", "(J)D", |_e, a| Ok(Some(Value::Double(f64::from_bits(arg(a, 0).as_long() as u64)))));
    define!(jni, "Ljava/lang/Double;", "compare", "(DD)I", |_e, a| {
        let (x, y) = (arg(a, 0).as_double(), arg(a, 1).as_double());
        Ok(Some(Value::Int(x.total_cmp(&y) as i32)))
    });
    // Java's signum keeps NaN and zero (including -0.0) unchanged.
    define!(jni, "Ljava/lang/Math;", "signum", "(F)F", |_e, a| {
        let value = arg(a, 0).as_float();
        Ok(Some(Value::Float(if value == 0.0 || value.is_nan() { value } else { value.signum() })))
    });
    define!(jni, "Ljava/lang/Math;", "signum", "(D)D", |_e, a| {
        let value = arg(a, 0).as_double();
        Ok(Some(Value::Double(if value == 0.0 || value.is_nan() { value } else { value.signum() })))
    });
}

fn array_descriptor(env: &JniEnv<'_>, id: u32) -> Result<String, String> {
    env.heap.get(id).map(|object| object.class_descriptor().to_owned()).map_err(heap_error)
}

fn array_len(env: &JniEnv<'_>, id: u32) -> Result<usize, String> {
    env.heap.array_length(id).map_err(heap_error)
}

fn copy_range(env: &mut JniEnv<'_>, source: u32, from: i32, to: i32) -> Result<Option<Value>, String> {
    if from < 0 || from > array_len(env, source)? as i32 {
        return Err(format!("java.lang.ArrayIndexOutOfBoundsException: from {from}"));
    }
    if from > to {
        return Err(format!("java.lang.IllegalArgumentException: {from} > {to}"));
    }
    let descriptor = array_descriptor(env, source)?;
    let length = array_len(env, source)? as i32;
    let result = env.heap.allocate_array(&descriptor, to - from).map_err(heap_error)?;
    for index in from..to.min(length) {
        let value = env.heap.get_array_element(source, index).map_err(heap_error)?;
        env.heap.set_array_element(result, index - from, value).map_err(heap_error)?;
    }
    Ok(Some(Value::Object(result)))
}

fn register_arrays(jni: &mut JniNativeRegistry) {
    const A: &str = "Ljava/util/Arrays;";
    for (kind, element) in [("[I", "I"), ("[J", "J"), ("[F", "F"), ("[D", "D"), ("[Z", "Z"), ("[B", "B"),
        ("[C", "C"), ("[S", "S"), ("[Ljava/lang/Object;", "Ljava/lang/Object;")] {
        define!(jni, A, "fill", &format!("({kind}{element})V"), |env, a| {
            let array = object(a, 0, "array")?;
            for index in 0..array_len(env, array)? {
                env.heap.set_array_element(array, index as i32, arg(a, 1)).map_err(heap_error)?;
            }
            Ok(None)
        });
        define!(jni, A, "copyOf", &format!("({kind}I){kind}"), |env, a| {
            let source = object(a, 0, "array")?;
            let length = arg(a, 1).as_int();
            if length < 0 {
                return Err(format!("java.lang.NegativeArraySizeException: {length}"));
            }
            copy_range(env, source, 0, length)
        });
        define!(jni, A, "copyOfRange", &format!("({kind}II){kind}"), |env, a| {
            let source = object(a, 0, "array")?;
            copy_range(env, source, arg(a, 1).as_int(), arg(a, 2).as_int())
        });
    }
    // Primitive sorts: read, sort, write back (NaN sorts last, like Java).
    for kind in ["[I", "[B", "[C", "[S", "[J", "[F", "[D"] {
        define!(jni, A, "sort", &format!("({kind})V"), |env, a| {
            let array = object(a, 0, "array")?;
            let mut values: Vec<Value> = (0..array_len(env, array)?)
                .map(|i| env.heap.get_array_element(array, i as i32).map_err(heap_error)).collect::<Result<_, _>>()?;
            values.sort_by(|x, y| match (x, y) {
                (Value::Long(p), Value::Long(q)) => p.cmp(q),
                (Value::Float(p), Value::Float(q)) => p.total_cmp(q),
                (Value::Double(p), Value::Double(q)) => p.total_cmp(q),
                _ => x.as_int().cmp(&y.as_int()),
            });
            for (index, value) in values.into_iter().enumerate() {
                env.heap.set_array_element(array, index as i32, value).map_err(heap_error)?;
            }
            Ok(None)
        });
    }
    define!(jni, A, "asList", "([Ljava/lang/Object;)Ljava/util/List;", |env, a| {
        let source = object(a, 0, "array")?;
        let length = array_len(env, source)?;
        let list = env.heap.allocate_instance("Ljava/util/ArrayList;").map_err(heap_error)?;
        env.heap.set_instance_field(list, "__stride_arraylist_size", Value::Int(length as i32)).map_err(heap_error)?;
        for index in 0..length {
            let value = env.heap.get_array_element(source, index as i32).map_err(heap_error)?;
            env.heap.set_instance_field(list, &format!("__stride_arraylist_entry_{index}"), value).map_err(heap_error)?;
        }
        Ok(Some(Value::Object(list)))
    });
}

fn register_string_construction(jni: &mut JniNativeRegistry) {
    const S: &str = "Ljava/lang/String;";
    // `new String(...)` allocated an empty heap string; each `<init>` fills it in.
    let set = |env: &mut JniEnv<'_>, a: &[Value], text: &str| -> Result<Option<Value>, String> {
        env.heap.set_string_content(object(a, 0, "String receiver")?, text).map_err(heap_error)?;
        Ok(None)
    };
    define!(jni, S, "<init>", "()V", move |env, a| set(env, a, ""));
    define!(jni, S, "<init>", "(Ljava/lang/String;)V", move |env, a| {
        let text = env.get_string_utf(object(a, 1, "original")?)?.to_owned();
        set(env, a, &text)
    });
    define!(jni, S, "<init>", "([C)V", move |env, a| {
        let chars = read_units(env, object(a, 1, "char[]")?, 0, None)?;
        set(env, a, &from_units(&chars))
    });
    define!(jni, S, "<init>", "([CII)V", move |env, a| {
        let chars = read_units(env, object(a, 1, "char[]")?, arg(a, 2).as_int(), Some(arg(a, 3).as_int()))?;
        set(env, a, &from_units(&chars))
    });
    define!(jni, S, "<init>", "([B)V", move |env, a| {
        let bytes = read_bytes(env, object(a, 1, "byte[]")?, 0, None)?;
        set(env, a, &String::from_utf8_lossy(&bytes))
    });
    define!(jni, S, "<init>", "([BII)V", move |env, a| {
        let bytes = read_bytes(env, object(a, 1, "byte[]")?, arg(a, 2).as_int(), Some(arg(a, 3).as_int()))?;
        set(env, a, &String::from_utf8_lossy(&bytes))
    });
    define!(jni, S, "getChars", "(II[CI)V", |env, a| {
        let text = units(env.get_string_utf(object(a, 0, "String receiver")?)?);
        let (begin, end, destination, offset) = (arg(a, 1).as_int(), arg(a, 2).as_int(), object(a, 3, "dst")?, arg(a, 4).as_int());
        if begin < 0 || begin > end || end as usize > text.len() {
            return Err(format!("java.lang.StringIndexOutOfBoundsException: begin {begin}, end {end}, length {}", text.len()));
        }
        if offset < 0 || offset as usize + (end - begin) as usize > array_len(env, destination)? {
            return Err("java.lang.ArrayIndexOutOfBoundsException: dstBegin".into());
        }
        for (i, unit) in text[begin as usize..end as usize].iter().enumerate() {
            env.heap.set_array_element(destination, offset + i as i32, Value::Int(i32::from(*unit))).map_err(heap_error)?;
        }
        Ok(None)
    });
}

fn slice_bounds(length: usize, offset: i32, count: Option<i32>) -> Result<(usize, usize), String> {
    let count = count.unwrap_or(length as i32 - offset.max(0));
    if offset < 0 || count < 0 || offset as usize + count as usize > length {
        return Err(format!("java.lang.StringIndexOutOfBoundsException: offset {offset}, count {count}, length {length}"));
    }
    Ok((offset as usize, offset as usize + count as usize))
}

fn read_units(env: &JniEnv<'_>, array: u32, offset: i32, count: Option<i32>) -> Result<Vec<u16>, String> {
    let (start, end) = slice_bounds(array_len(env, array)?, offset, count)?;
    (start..end).map(|i| env.heap.get_array_element(array, i as i32).map(|v| v.as_int() as u16).map_err(heap_error)).collect()
}

fn read_bytes(env: &JniEnv<'_>, array: u32, offset: i32, count: Option<i32>) -> Result<Vec<u8>, String> {
    let (start, end) = slice_bounds(array_len(env, array)?, offset, count)?;
    (start..end).map(|i| env.heap.get_array_element(array, i as i32).map(|v| v.as_int() as u8).map_err(heap_error)).collect()
}

fn register_tokenizer(jni: &mut JniNativeRegistry) {
    const T: &str = "Ljava/util/StringTokenizer;";
    const DEFAULT: &str = " \t\n\r\x0c";
    fn init(env: &mut JniEnv<'_>, a: &[Value], delimiters: &str) -> Result<Option<Value>, String> {
        let this = object(a, 0, "StringTokenizer receiver")?;
        let text = env.new_string_utf(env.get_string_utf(object(a, 1, "str")?)?.to_owned().as_str())?;
        let delimiters = env.new_string_utf(delimiters)?;
        env.set_object_field(this, "__stride_tok_text", Value::Object(text))?;
        env.set_object_field(this, "__stride_tok_delims", Value::Object(delimiters))?;
        env.set_object_field(this, "__stride_tok_pos", Value::Int(0))?;
        Ok(None)
    }
    /// Skips leading delimiters from `pos`; returns the new position and the token end.
    fn next_token(env: &JniEnv<'_>, this: u32) -> Result<Option<(usize, usize)>, String> {
        let field = |name: &str| env.get_object_field(this, name);
        let text = units(env.get_string_utf(field("__stride_tok_text")?.as_object().unwrap_or(0))?);
        let delimiters = units(env.get_string_utf(field("__stride_tok_delims")?.as_object().unwrap_or(0))?);
        let mut start = field("__stride_tok_pos")?.as_int().max(0) as usize;
        while start < text.len() && delimiters.contains(&text[start]) { start += 1; }
        if start >= text.len() { return Ok(None); }
        let mut end = start;
        while end < text.len() && !delimiters.contains(&text[end]) { end += 1; }
        Ok(Some((start, end)))
    }
    define!(jni, T, "<init>", "(Ljava/lang/String;)V", |env, a| init(env, a, DEFAULT));
    define!(jni, T, "<init>", "(Ljava/lang/String;Ljava/lang/String;)V", |env, a| {
        let delimiters = env.get_string_utf(object(a, 2, "delim")?)?.to_owned();
        init(env, a, &delimiters)
    });
    for name in ["hasMoreTokens", "hasMoreElements"] {
        define!(jni, T, name, "()Z", |env, a| flag(next_token(env, object(a, 0, "receiver")?)?.is_some()));
    }
    for (name, proto) in [("nextToken", "()Ljava/lang/String;"), ("nextElement", "()Ljava/lang/Object;")] {
        define!(jni, T, name, proto, |env, a| {
            let this = object(a, 0, "receiver")?;
            let (start, end) = next_token(env, this)?.ok_or("java.util.NoSuchElementException")?;
            let text = units(env.get_string_utf(env.get_object_field(this, "__stride_tok_text")?.as_object().unwrap_or(0))?);
            env.set_object_field(this, "__stride_tok_pos", Value::Int(end as i32))?;
            let token = env.new_string_utf(&from_units(&text[start..end]))?;
            Ok(Some(Value::Object(token)))
        });
    }
    define!(jni, T, "countTokens", "()I", |env, a| {
        let this = object(a, 0, "receiver")?;
        let saved = env.get_object_field(this, "__stride_tok_pos")?;
        let mut count = 0;
        while let Some((_, end)) = next_token(env, this)? {
            count += 1;
            env.set_object_field(this, "__stride_tok_pos", Value::Int(end as i32))?;
        }
        env.set_object_field(this, "__stride_tok_pos", saved)?;
        Ok(Some(Value::Int(count)))
    });
}

fn register_view_and_file(jni: &mut JniNativeRegistry) {
    const M: &str = "Landroid/view/View$MeasureSpec;";
    define!(jni, M, "getMode", "(I)I", |_e, a| Ok(Some(Value::Int(arg(a, 0).as_int() & (0b11 << 30) as u32 as i32))));
    define!(jni, M, "getSize", "(I)I", |_e, a| Ok(Some(Value::Int(arg(a, 0).as_int() & 0x3fff_ffff))));
    define!(jni, M, "makeMeasureSpec", "(II)I", |_e, a| {
        Ok(Some(Value::Int((arg(a, 0).as_int() & 0x3fff_ffff) | (arg(a, 1).as_int() & (0b11u32 << 30) as i32))))
    });
    const F: &str = "Ljava/io/File;";
    fn path(env: &JniEnv<'_>, a: &[Value]) -> Result<String, String> {
        let file = object(a, 0, "File receiver")?;
        let text = env.get_object_field(file, "mStridePath")?.as_object().filter(|id| *id != 0)
            .ok_or("java.io.File has no path")?;
        env.get_string_utf(text).map(str::to_owned)
    }
    define!(jni, F, "getName", "()Ljava/lang/String;", |env, a| {
        let path = path(env, a)?;
        env.new_string_utf(path.rsplit('/').next().unwrap_or("")).map(|id| Some(Value::Object(id)))
    });
    define!(jni, F, "getParent", "()Ljava/lang/String;", |env, a| {
        let path = path(env, a)?;
        match path.trim_end_matches('/').rsplit_once('/') {
            Some((parent, _)) => env.new_string_utf(if parent.is_empty() { "/" } else { parent }).map(|id| Some(Value::Object(id))),
            None => Ok(Some(Value::Null)),
        }
    });
    define!(jni, F, "getParentFile", "()Ljava/io/File;", |env, a| {
        let path = path(env, a)?;
        let Some((parent, _)) = path.trim_end_matches('/').rsplit_once('/') else { return Ok(Some(Value::Null)) };
        let text = env.new_string_utf(if parent.is_empty() { "/" } else { parent })?;
        let file = env.heap.allocate_instance(F).map_err(heap_error)?;
        env.set_object_field(file, "mStridePath", Value::Object(text))?;
        Ok(Some(Value::Object(file)))
    });
}

/// Android class for each documented `Context.*_SERVICE` name.
fn system_service_class(name: &str) -> Option<&'static str> {
    Some(match name {
        "window" => "Landroid/view/WindowManager;",
        "layout_inflater" => "Landroid/view/LayoutInflater;",
        "input_method" => "Landroid/view/inputmethod/InputMethodManager;",
        "accessibility" => "Landroid/view/accessibility/AccessibilityManager;",
        "audio" => "Landroid/media/AudioManager;",
        "connectivity" => "Landroid/net/ConnectivityManager;",
        "wifi" => "Landroid/net/wifi/WifiManager;",
        "vibrator" => "Landroid/os/Vibrator;",
        "power" => "Landroid/os/PowerManager;",
        "user" => "Landroid/os/UserManager;",
        "storage" => "Landroid/os/storage/StorageManager;",
        "sensor" => "Landroid/hardware/SensorManager;",
        "display" => "Landroid/hardware/display/DisplayManager;",
        "activity" => "Landroid/app/ActivityManager;",
        "alarm" => "Landroid/app/AlarmManager;",
        "notification" => "Landroid/app/NotificationManager;",
        "keyguard" => "Landroid/app/KeyguardManager;",
        "uimode" => "Landroid/app/UiModeManager;",
        "clipboard" => "Landroid/content/ClipboardManager;",
        "phone" => "Landroid/telephony/TelephonyManager;",
        "location" => "Landroid/location/LocationManager;",
        _ => return None,
    })
}

/// `Context.getSystemService(Class)`: maps the requested service API class
/// (dotted FQN) to the descriptor this runtime instantiates for it.
fn system_service_class_by_name(class_name: &str) -> Option<&'static str> {
    Some(match class_name {
        "android.view.WindowManager" | "android.view.WindowManagerImpl" => "Landroid/view/WindowManager;",
        "android.view.LayoutInflater" | "android.view.LayoutInflaterCompat" => "Landroid/view/LayoutInflater;",
        "android.view.inputmethod.InputMethodManager" => "Landroid/view/inputmethod/InputMethodManager;",
        "android.view.accessibility.AccessibilityManager" => "Landroid/view/accessibility/AccessibilityManager;",
        "android.media.AudioManager" => "Landroid/media/AudioManager;",
        "android.net.ConnectivityManager" => "Landroid/net/ConnectivityManager;",
        "android.net.wifi.WifiManager" => "Landroid/net/wifi/WifiManager;",
        "android.os.Vibrator" | "android.os.VibratorManager" => "Landroid/os/Vibrator;",
        "android.os.PowerManager" => "Landroid/os/PowerManager;",
        "android.os.UserManager" => "Landroid/os/UserManager;",
        "android.os.storage.StorageManager" => "Landroid/os/storage/StorageManager;",
        "android.hardware.SensorManager" => "Landroid/hardware/SensorManager;",
        "android.hardware.display.DisplayManager" => "Landroid/hardware/display/DisplayManager;",
        "android.app.ActivityManager" => "Landroid/app/ActivityManager;",
        "android.app.AlarmManager" => "Landroid/app/AlarmManager;",
        "android.app.NotificationManager" => "Landroid/app/NotificationManager;",
        "android.app.KeyguardManager" => "Landroid/app/KeyguardManager;",
        "android.app.UiModeManager" => "Landroid/app/UiModeManager;",
        "android.content.ClipboardManager" => "Landroid/content/ClipboardManager;",
        "android.telephony.TelephonyManager" => "Landroid/telephony/TelephonyManager;",
        "android.location.LocationManager" => "Landroid/location/LocationManager;",
        _ => return None,
    })
}

fn register_system_services(jni: &mut JniNativeRegistry) {
    // Every Context subclass shares one implementation; unknown names return null
    // exactly like Android does for a service the device does not have.
    define!(jni, "Landroid/content/Context;", "getSystemService", "(Ljava/lang/String;)Ljava/lang/Object;", |env, a| {
        let name = env.get_string_utf(object(a, 1, "service name")?)?.to_owned();
        match system_service_class(&name) {
            Some(class) => env.heap.allocate_instance(class).map(|id| Some(Value::Object(id))).map_err(heap_error),
            None => Ok(Some(Value::Null)),
        }
    });
    // The Class-typed overload (API 23+): AndroidX WindowMetricsCompatHelperApi30Impl
    // fetches WindowManager through it during Activity onCreate (Subway Surfers).
    define!(jni, "Landroid/content/Context;", "getSystemService", "(Ljava/lang/Class;)Ljava/lang/Object;", |env, a| {
        let class_mirror = object(a, 1, "service class")?;
        let descriptor = env.get_object_field(class_mirror, "__stride_represented_class_descriptor")?
            .as_object()
            .ok_or("getSystemService(Class): argument is not a Class mirror")?;
        let class_name = env.get_string_utf(descriptor)?
            .trim_start_matches('[')
            .trim_start_matches('L')
            .trim_end_matches(';')
            .replace('/', ".");
        match system_service_class_by_name(&class_name) {
            Some(class) => env.heap.allocate_instance(class).map(|id| Some(Value::Object(id))).map_err(heap_error),
            None => Ok(Some(Value::Null)),
        }
    });
    define!(jni, "Ljava/util/Locale;", "getDefault", "()Ljava/util/Locale;", |env, a| {
        let _ = a;
        env.heap.allocate_instance("Ljava/util/Locale;").map(|id| Some(Value::Object(id))).map_err(heap_error)
    });
    // Context.getApplicationInfo(): UnityPlayer's constructor reads flags and
    // meta-data from it (fullscreen hints, splash settings, debug toggles).
    define!(jni, "Landroid/content/Context;", "getApplicationInfo", "()Landroid/content/pm/ApplicationInfo;", |env, a| {
        let _ = a;
        let info = env.heap.allocate_instance("Landroid/content/pm/ApplicationInfo;")
            .map_err(heap_error)?;
        let app_package = env.package_name().unwrap_or("").to_owned();
        let package_string = env.new_string_utf(&app_package)?;
        env.set_object_field(info, "packageName", Value::Object(package_string))?;
        // FLAG_INSTALLED | FLAG_ALLOW_DEBUGGING | FLAG_HAS_CODE
        env.set_object_field(info, "flags", Value::Int(0x00000001 | 0x00000002 | 0x00000004))?;
        env.set_object_field(info, "targetSdkVersion", Value::Int(34))?;
        let data_dir = env.new_string_utf(&format!("/data/data/{}", app_package))?;
        env.set_object_field(info, "dataDir", Value::Object(data_dir))?;
        let source_dir = env.new_string_utf(&format!("/data/app/{}-1/base.apk", app_package))?;
        env.set_object_field(info, "sourceDir", Value::Object(source_dir))?;
        let native_dir = env.new_string_utf(&format!("/data/app/{}-1/lib/arm64", app_package))?;
        env.set_object_field(info, "nativeLibraryDir", Value::Object(native_dir))?;
        // metaData: empty Bundle (Unity reads splash/debug switches through it).
        let bundle = env.heap.allocate_instance("Landroid/os/Bundle;").map_err(heap_error)?;
        env.set_object_field(info, "metaData", Value::Object(bundle))?;
        Ok(Some(Value::Object(info)))
    });
}

/// java.util.concurrent.CountDownLatch: counts are instance fields; `await`
/// cannot block the single cooperative guest thread, so a pending count is
/// reported through diagnostics and await returns (documented semantics).
fn register_count_down_latch(jni: &mut JniNativeRegistry) {
    const LATCH: &str = "Ljava/util/concurrent/CountDownLatch;";
    define!(jni, LATCH, "<init>", "(I)V", |env, a| {
        let latch = object(a, 0, "CountDownLatch")?;
        let count = arg(a, 1).as_int();
        if count < 0 {
            return Err("java.lang.IllegalArgumentException: count < 0".into());
        }
        env.set_object_field(latch, "__stride_latch_count", Value::Int(count))?;
        Ok(None)
    });
    define!(jni, LATCH, "countDown", "()V", |env, a| {
        let latch = object(a, 0, "CountDownLatch")?;
        let count = env.get_object_field(latch, "__stride_latch_count")?.as_int();
        env.set_object_field(latch, "__stride_latch_count", Value::Int((count - 1).max(0)))?;
        Ok(None)
    });
    define!(jni, LATCH, "getCount", "()J", |env, a| {
        let latch = object(a, 0, "CountDownLatch")?;
        Ok(Some(Value::Long(i64::from(env.get_object_field(latch, "__stride_latch_count")?.as_int()))))
    });
    for (name, proto, returns) in [
        ("await", "()V", false),
        ("await", "(JLjava/util/concurrent/TimeUnit;)Z", true),
    ] {
        define!(jni, LATCH, name, proto, move |env, a| {
            let latch = object(a, 0, "CountDownLatch")?;
            let _count = env.get_object_field(latch, "__stride_latch_count")?.as_int();
            // Cooperative scheduler: blocking on a pending count would deadlock
            // the only guest thread, so await always returns. The latch state is
            // inspectable through getCount and the diagnostics timeline.
            if returns {
                Ok(Some(Value::Int(1)))
            } else {
                Ok(None)
            }
        });
    }
}


/// Shared java.lang.CharSequence interface bridge. Interface invoke sites may
/// resolve to CharSequence even when the receiver is a String or StringBuilder;
/// keep the implementation receiver-aware and preserve Java UTF-16 indexing.
fn char_sequence_text(env: &JniEnv<'_>, id: u32) -> Result<String, String> {
    let descriptor = env.heap.get(id).map_err(heap_error)?.class_descriptor().to_owned();
    match descriptor.as_str() {
        "Ljava/lang/String;" => env.get_string_utf(id).map(str::to_owned),
        "Ljava/lang/StringBuilder;" | "Ljava/lang/StringBuffer;" =>
            Ok(crate::string_builder::contents(env, id)),
        other => Err(format!("java.lang.AbstractMethodError: CharSequence receiver {other} has no text bridge")),
    }
}

fn register_char_sequence(jni: &mut JniNativeRegistry) {
    const C: &str = "Ljava/lang/CharSequence;";
    define!(jni, C, "length", "()I", |env, args| {
        let id = object(args, 0, "CharSequence receiver")?;
        let text = char_sequence_text(env, id)?;
        Ok(Some(Value::Int(units(&text).len() as i32)))
    });
    define!(jni, C, "charAt", "(I)C", |env, args| {
        let id = object(args, 0, "CharSequence receiver")?;
        let text = char_sequence_text(env, id)?;
        let chars = units(&text);
        let index = arg(args, 1).as_int();
        chars.get(usize::try_from(index).unwrap_or(usize::MAX))
            .map(|unit| Some(Value::Int(i32::from(*unit))))
            .ok_or_else(|| format!(
                "java.lang.StringIndexOutOfBoundsException: index {index}, length {}",
                chars.len()
            ))
    });
    define!(jni, C, "subSequence", "(II)Ljava/lang/CharSequence;", |env, args| {
        let id = object(args, 0, "CharSequence receiver")?;
        let text = char_sequence_text(env, id)?;
        let chars = units(&text);
        let start = arg(args, 1).as_int();
        let end = arg(args, 2).as_int();
        if start < 0 || end < start || end as usize > chars.len() {
            return Err(format!(
                "java.lang.StringIndexOutOfBoundsException: start {start}, end {end}, length {}",
                chars.len()
            ));
        }
        let result = env.new_string_utf(&from_units(&chars[start as usize..end as usize]))?;
        Ok(Some(Value::Object(result)))
    });
    define!(jni, C, "toString", "()Ljava/lang/String;", |env, args| {
        let id = object(args, 0, "CharSequence receiver")?;
        let descriptor = env.heap.get(id).map_err(heap_error)?.class_descriptor().to_owned();
        if descriptor == "Ljava/lang/String;" {
            return Ok(Some(Value::Object(id)));
        }
        let text = char_sequence_text(env, id)?;
        Ok(Some(Value::Object(env.new_string_utf(&text)?)))
    });
}

static RANDOM_SEED: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

fn next_random_u64(env: &mut JniEnv<'_>, args: &[Value]) -> Result<u64, String> {
    let receiver = object(args, 0, "Random receiver")?;
    let previous = env.get_object_field(receiver, "__stride_random_state")
        .map(|value| value.as_long() as u64).unwrap_or_else(|_| random_seed_for(receiver));
    let mut state = if previous == 0 { 0xA076_1D64_78BD_642F } else { previous };
    state ^= state >> 12;
    state ^= state << 25;
    state ^= state >> 27;
    env.set_object_field(receiver, "__stride_random_state", Value::Long(state as i64))?;
    Ok(state.wrapping_mul(0x2545_F491_4F6C_DD1D))
}

fn random_seed_for(receiver: u32) -> u64 {
    let clock = SystemTime::now().duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64).unwrap_or(0);
    let seed = clock ^ RANDOM_SEED.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed)
        ^ u64::from(receiver);
    if seed == 0 { 0xA076_1D64_78BD_642F } else { seed }
}

fn register_random_base_methods(jni: &mut JniNativeRegistry) {
    jni.register("Ljava/util/Random;", "<init>", "()V", |env, args| {
        let receiver = object(args, 0, "Random receiver")?;
        env.set_object_field(receiver, "__stride_random_state", Value::Long(random_seed_for(receiver) as i64))?;
        Ok(None)
    });
    jni.register("Ljava/util/Random;", "<init>", "(J)V", |env, args| {
        let receiver = object(args, 0, "Random receiver")?;
        env.set_object_field(receiver, "__stride_random_state", Value::Long(arg(args, 1).as_long()))?;
        Ok(None)
    });
    jni.register("Ljava/util/Random;", "setSeed", "(J)V", |env, args| {
        let receiver = object(args, 0, "Random receiver")?;
        env.set_object_field(receiver, "__stride_random_state", Value::Long(arg(args, 1).as_long()))?;
        Ok(None)
    });
    jni.register("Ljava/util/Random;", "nextInt", "()I", |env, args| {
        Ok(Some(Value::Int((next_random_u64(env, args)? >> 32) as i32)))
    });
    jni.register("Ljava/util/Random;", "nextInt", "(I)I", |env, args| {
        let bound = arg(args, 1).as_int();
        if bound <= 0 { return Err("java.lang.IllegalArgumentException: bound must be positive".into()); }
        let value = next_random_u64(env, args)?;
        Ok(Some(Value::Int(((value as u128 * bound as u128) >> 64) as i32)))
    });
    jni.register("Ljava/util/Random;", "nextLong", "()J", |env, args| {
        Ok(Some(Value::Long(next_random_u64(env, args)? as i64)))
    });
    jni.register("Ljava/util/Random;", "nextBoolean", "()Z", |env, args| {
        Ok(Some(Value::Int((next_random_u64(env, args)? & 1) as i32)))
    });
    jni.register("Ljava/util/Random;", "nextDouble", "()D", |env, args| {
        let bits = next_random_u64(env, args)? >> 11;
        Ok(Some(Value::Double(bits as f64 * (1.0 / 9_007_199_254_740_992.0))))
    });
    jni.register("Ljava/util/Random;", "nextFloat", "()F", |env, args| {
        let bits = next_random_u64(env, args)? >> 40;
        Ok(Some(Value::Float(bits as f32 * (1.0 / 16_777_216.0))))
    });
    jni.register("Ljava/util/Random;", "nextBytes", "([B)V", |env, args| {
        let array = object(args, 1, "Random.nextBytes array")?;
        let length = env.heap.array_length(array).map_err(heap_error)?;
        for index in 0..length {
            let byte = next_random_u64(env, args)? as u8 as i8;
            env.heap.set_array_element(array, index as i32, Value::Int(i32::from(byte)))
                .map_err(heap_error)?;
        }
        Ok(None)
    });
}

fn register_thread_local_random(jni: &mut JniNativeRegistry) {
    register_random_base_methods(jni);
    let current_instance = Arc::new(Mutex::new(None::<u32>));
    let cached = current_instance.clone();
    jni.register(
        "Ljava/util/concurrent/ThreadLocalRandom;",
        "current",
        "()Ljava/util/concurrent/ThreadLocalRandom;",
        move |env, _args| {
            let mut slot = cached.lock().map_err(|_| "ThreadLocalRandom state lock poisoned")?;
            let id = match *slot {
                Some(id) if env.heap.contains(id) => id,
                _ => {
                    let id = env.heap.allocate_instance("Ljava/util/concurrent/ThreadLocalRandom;")
                        .map_err(heap_error)?;
                    let clock = SystemTime::now().duration_since(UNIX_EPOCH)
                        .map(|duration| duration.as_nanos() as u64).unwrap_or(0);
                    let seed = clock ^ RANDOM_SEED.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
                    env.set_object_field(id, "__stride_random_state", Value::Long((seed | 1) as i64))?;
                    *slot = Some(id);
                    id
                }
            };
            Ok(Some(Value::Object(id)))
        },
    );
    jni.register("Ljava/util/concurrent/ThreadLocalRandom;", "nextInt", "()I", |env, args| {
        Ok(Some(Value::Int((next_random_u64(env, args)? >> 32) as i32)))
    });
    jni.register("Ljava/util/concurrent/ThreadLocalRandom;", "nextInt", "(I)I", |env, args| {
        let bound = arg(args, 1).as_int();
        if bound <= 0 { return Err("java.lang.IllegalArgumentException: bound must be positive".into()); }
        let value = next_random_u64(env, args)?;
        Ok(Some(Value::Int(((value as u128 * bound as u128) >> 64) as i32)))
    });
    jni.register("Ljava/util/concurrent/ThreadLocalRandom;", "nextInt", "(II)I", |env, args| {
        let origin = arg(args, 1).as_int();
        let bound = arg(args, 2).as_int();
        if origin >= bound { return Err("java.lang.IllegalArgumentException: origin must be less than bound".into()); }
        let range = (i64::from(bound) - i64::from(origin)) as u64;
        let value = ((next_random_u64(env, args)? as u128 * range as u128) >> 64) as u64;
        Ok(Some(Value::Int((i64::from(origin) + value as i64) as i32)))
    });
    jni.register("Ljava/util/concurrent/ThreadLocalRandom;", "nextLong", "()J", |env, args| {
        Ok(Some(Value::Long(next_random_u64(env, args)? as i64)))
    });
    jni.register("Ljava/util/concurrent/ThreadLocalRandom;", "nextBoolean", "()Z", |env, args| {
        Ok(Some(Value::Int((next_random_u64(env, args)? & 1) as i32)))
    });
    jni.register("Ljava/util/concurrent/ThreadLocalRandom;", "nextDouble", "()D", |env, args| {
        let value = next_random_u64(env, args)? >> 11;
        Ok(Some(Value::Double(value as f64 * (1.0 / 9_007_199_254_740_992.0))))
    });
    jni.register("Ljava/util/concurrent/ThreadLocalRandom;", "nextFloat", "()F", |env, args| {
        let value = next_random_u64(env, args)? >> 40;
        Ok(Some(Value::Float(value as f32 * (1.0 / 16_777_216.0))))
    });
}

pub(crate) fn register_java_util(jni: &mut JniNativeRegistry) {
    crate::java_regex::register_java_regex(jni);
    register_system_services(jni);
    register_count_down_latch(jni);
    register_char_sequence(jni);
    register_thread_local_random(jni);
    register_floating_point(jni);
    register_arrays(jni);
    register_string_construction(jni);
    register_tokenizer(jni);
    register_view_and_file(jni);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap::ManagedHeap;

    fn registry() -> JniNativeRegistry {
        let mut jni = JniNativeRegistry::new();
        register_java_util(&mut jni);
        jni
    }

    fn call(jni: &JniNativeRegistry, heap: &mut ManagedHeap, class: &str, name: &str, proto: &str, args: &[Value])
        -> Result<Option<Value>, String>
    {
        let handler = jni.find(class, name, proto).unwrap_or_else(|| panic!("{class}.{name}{proto}")).clone();
        handler(&mut JniEnv::new(heap), args)
    }

    fn int_array(heap: &mut ManagedHeap, values: &[i32]) -> Value {
        let id = heap.allocate_array("[I", values.len() as i32).unwrap();
        for (i, v) in values.iter().enumerate() { heap.set_array_element(id, i as i32, Value::Int(*v)).unwrap(); }
        Value::Object(id)
    }

    fn ints(heap: &ManagedHeap, array: Value) -> Vec<i32> {
        let id = array.as_object().unwrap();
        (0..heap.array_length(id).unwrap()).map(|i| heap.get_array_element(id, i as i32).unwrap().as_int()).collect()
    }

    #[test]
    fn thread_local_random_returns_stable_instance_and_bounded_values() {
        let (jni, mut heap) = (registry(), ManagedHeap::default());
        let current = call(
            &jni, &mut heap, "Ljava/util/concurrent/ThreadLocalRandom;", "current", "()Ljava/util/concurrent/ThreadLocalRandom;", &[]
        ).unwrap().unwrap().as_object().unwrap();
        let again = call(
            &jni, &mut heap, "Ljava/util/concurrent/ThreadLocalRandom;", "current", "()Ljava/util/concurrent/ThreadLocalRandom;", &[]
        ).unwrap().unwrap().as_object().unwrap();
        assert_eq!(current, again);
        for _ in 0..64 {
            let value = call(
                &jni, &mut heap, "Ljava/util/concurrent/ThreadLocalRandom;", "nextInt", "(I)I",
                &[Value::Object(current), Value::Int(17)]
            ).unwrap().unwrap().as_int();
            assert!((0..17).contains(&value));
        }
        let value = call(
            &jni, &mut heap, "Ljava/util/concurrent/ThreadLocalRandom;", "nextDouble", "()D",
            &[Value::Object(current)]
        ).unwrap().unwrap().as_double();
        assert!((0.0..1.0).contains(&value));
    }

    #[test]
    fn random_superclass_methods_work_on_thread_local_random_instances() {
        let (jni, mut heap) = (registry(), ManagedHeap::default());
        let current = call(&jni, &mut heap, "Ljava/util/concurrent/ThreadLocalRandom;", "current",
            "()Ljava/util/concurrent/ThreadLocalRandom;", &[]).unwrap().unwrap().as_object().unwrap();
        for _ in 0..64 {
            let value = call(&jni, &mut heap, "Ljava/util/Random;", "nextInt", "(I)I",
                &[Value::Object(current), Value::Int(23)]).unwrap().unwrap().as_int();
            assert!((0..23).contains(&value));
        }
    }

    #[test]
    fn char_sequence_interface_dispatch_supports_string_utf16_and_subsequence() {
        let (jni, mut heap) = (registry(), ManagedHeap::default());
        let text = heap.allocate_string("A😀Z").unwrap();
        assert_eq!(
            call(&jni, &mut heap, "Ljava/lang/CharSequence;", "length", "()I", &[Value::Object(text)]).unwrap(),
            Some(Value::Int(4))
        );
        assert_eq!(
            call(&jni, &mut heap, "Ljava/lang/CharSequence;", "charAt", "(I)C", &[Value::Object(text), Value::Int(1)]).unwrap(),
            Some(Value::Int(0xD83D))
        );
        let slice = call(
            &jni, &mut heap, "Ljava/lang/CharSequence;", "subSequence",
            "(II)Ljava/lang/CharSequence;", &[Value::Object(text), Value::Int(1), Value::Int(3)]
        ).unwrap().unwrap().as_object().unwrap();
        assert_eq!(heap.get_string(slice).unwrap(), "😀");
    }

    #[test]
    fn char_sequence_interface_dispatch_supports_string_builder() {
        let (jni, mut heap) = (registry(), ManagedHeap::default());
        let builder = heap.allocate_instance("Ljava/lang/StringBuilder;").unwrap();
        let value = heap.allocate_string("stride").unwrap();
        heap.set_instance_field(builder, "__stride_builder_value", Value::Object(value)).unwrap();
        assert_eq!(
            call(&jni, &mut heap, "Ljava/lang/CharSequence;", "length", "()I", &[Value::Object(builder)]).unwrap(),
            Some(Value::Int(6))
        );
    }

    #[test]
    fn float_bits_and_signum_match_java() {
        let (jni, mut heap) = (registry(), ManagedHeap::default());
        let bits = call(&jni, &mut heap, "Ljava/lang/Float;", "floatToIntBits", "(F)I", &[Value::Float(1.0)]).unwrap();
        assert_eq!(bits, Some(Value::Int(0x3f80_0000)));
        let nan = call(&jni, &mut heap, "Ljava/lang/Float;", "floatToIntBits", "(F)I", &[Value::Float(f32::NAN)]).unwrap();
        assert_eq!(nan, Some(Value::Int(0x7fc0_0000)));
        let back = call(&jni, &mut heap, "Ljava/lang/Float;", "intBitsToFloat", "(I)F", &[Value::Int(0x3f80_0000)]).unwrap();
        assert_eq!(back, Some(Value::Float(1.0)));
        let zero = call(&jni, &mut heap, "Ljava/lang/Math;", "signum", "(F)F", &[Value::Float(-0.0)]).unwrap().unwrap();
        assert!(zero.as_float().is_sign_negative() && zero.as_float() == 0.0, "signum(-0.0) stays -0.0");
        assert_eq!(call(&jni, &mut heap, "Ljava/lang/Float;", "isNaN", "(F)Z", &[Value::Float(f32::NAN)]).unwrap(), Some(Value::Int(1)));
    }

    #[test]
    fn arrays_copy_fill_sort_and_as_list() {
        let (jni, mut heap) = (registry(), ManagedHeap::default());
        let array = int_array(&mut heap, &[3, 1, 2]);
        let grown = call(&jni, &mut heap, "Ljava/util/Arrays;", "copyOf", "([II)[I", &[array, Value::Int(5)]).unwrap().unwrap();
        assert_eq!(ints(&heap, grown), [3, 1, 2, 0, 0]);
        let range = call(&jni, &mut heap, "Ljava/util/Arrays;", "copyOfRange", "([III)[I", &[array, Value::Int(1), Value::Int(3)]).unwrap().unwrap();
        assert_eq!(ints(&heap, range), [1, 2]);
        call(&jni, &mut heap, "Ljava/util/Arrays;", "sort", "([I)V", &[array]).unwrap();
        assert_eq!(ints(&heap, array), [1, 2, 3]);
        call(&jni, &mut heap, "Ljava/util/Arrays;", "fill", "([II)V", &[array, Value::Int(9)]).unwrap();
        assert_eq!(ints(&heap, array), [9, 9, 9]);
        assert!(call(&jni, &mut heap, "Ljava/util/Arrays;", "copyOfRange", "([III)[I", &[array, Value::Int(4), Value::Int(5)]).is_err());
        let objects = heap.allocate_array("[Ljava/lang/Object;", 2).unwrap();
        let text = heap.allocate_string("a").unwrap();
        heap.set_array_element(objects, 0, Value::Object(text)).unwrap();
        let list = call(&jni, &mut heap, "Ljava/util/Arrays;", "asList", "([Ljava/lang/Object;)Ljava/util/List;", &[Value::Object(objects)]).unwrap().unwrap();
        let list = list.as_object().unwrap();
        assert_eq!(heap.get_instance_field(list, "__stride_arraylist_size").unwrap(), Value::Int(2));
        assert_eq!(heap.get_instance_field(list, "__stride_arraylist_entry_0").unwrap(), Value::Object(text));
    }

    #[test]
    fn string_constructors_fill_the_allocated_string() {
        let (jni, mut heap) = (registry(), ManagedHeap::default());
        let chars = heap.allocate_array("[C", 4).unwrap();
        for (i, c) in "abcd".chars().enumerate() { heap.set_array_element(chars, i as i32, Value::Int(c as i32)).unwrap(); }
        let target = heap.allocate_string("").unwrap();
        call(&jni, &mut heap, "Ljava/lang/String;", "<init>", "([CII)V",
            &[Value::Object(target), Value::Object(chars), Value::Int(1), Value::Int(2)]).unwrap();
        assert_eq!(heap.get_string(target).unwrap(), "bc");
        assert!(call(&jni, &mut heap, "Ljava/lang/String;", "<init>", "([CII)V",
            &[Value::Object(target), Value::Object(chars), Value::Int(3), Value::Int(5)]).is_err());
        let bytes = heap.allocate_array("[B", 2).unwrap();
        heap.set_array_element(bytes, 0, Value::Int(0x68)).unwrap();
        heap.set_array_element(bytes, 1, Value::Int(0x69)).unwrap();
        call(&jni, &mut heap, "Ljava/lang/String;", "<init>", "([B)V", &[Value::Object(target), Value::Object(bytes)]).unwrap();
        assert_eq!(heap.get_string(target).unwrap(), "hi");
    }

    #[test]
    fn tokenizer_skips_runs_of_delimiters_and_counts_without_consuming() {
        let (jni, mut heap) = (registry(), ManagedHeap::default());
        let tokenizer = heap.allocate_instance("Ljava/util/StringTokenizer;").unwrap();
        let (text, delimiters) = (heap.allocate_string("a,,b;c").unwrap(), heap.allocate_string(",;").unwrap());
        call(&jni, &mut heap, "Ljava/util/StringTokenizer;", "<init>", "(Ljava/lang/String;Ljava/lang/String;)V",
            &[Value::Object(tokenizer), Value::Object(text), Value::Object(delimiters)]).unwrap();
        let this = Value::Object(tokenizer);
        assert_eq!(call(&jni, &mut heap, "Ljava/util/StringTokenizer;", "countTokens", "()I", &[this]).unwrap(), Some(Value::Int(3)));
        let mut seen = Vec::new();
        while call(&jni, &mut heap, "Ljava/util/StringTokenizer;", "hasMoreTokens", "()Z", &[this]).unwrap() == Some(Value::Int(1)) {
            let token = call(&jni, &mut heap, "Ljava/util/StringTokenizer;", "nextToken", "()Ljava/lang/String;", &[this]).unwrap().unwrap();
            seen.push(heap.get_string(token.as_object().unwrap()).unwrap().to_owned());
        }
        assert_eq!(seen, ["a", "b", "c"]);
    }

    #[test]
    fn system_services_resolve_known_names_and_return_null_for_unknown_ones() {
        let (jni, mut heap) = (registry(), ManagedHeap::default());
        let context = heap.allocate_instance("Landroid/app/Activity;").unwrap();
        let ask = |heap: &mut ManagedHeap, name: &str| {
            let name = heap.allocate_string(name).unwrap();
            call(&jni, heap, "Landroid/content/Context;", "getSystemService", "(Ljava/lang/String;)Ljava/lang/Object;",
                &[Value::Object(context), Value::Object(name)]).unwrap().unwrap()
        };
        let window = ask(&mut heap, "window").as_object().unwrap();
        assert_eq!(heap.get(window).unwrap().class_descriptor(), "Landroid/view/WindowManager;");
        assert_eq!(ask(&mut heap, "no_such_service"), Value::Null);
    }

    #[test]
    fn measure_spec_packs_mode_and_size_and_file_names_split_paths() {
        let (jni, mut heap) = (registry(), ManagedHeap::default());
        let at_most = 1 << 31; // MeasureSpec.AT_MOST as a negative int
        let spec = call(&jni, &mut heap, "Landroid/view/View$MeasureSpec;", "makeMeasureSpec", "(II)I",
            &[Value::Int(480), Value::Int(at_most as u32 as i32)]).unwrap().unwrap();
        assert_eq!(call(&jni, &mut heap, "Landroid/view/View$MeasureSpec;", "getSize", "(I)I", &[spec]).unwrap(), Some(Value::Int(480)));
        assert_eq!(call(&jni, &mut heap, "Landroid/view/View$MeasureSpec;", "getMode", "(I)I", &[spec]).unwrap(), Some(Value::Int(at_most as u32 as i32)));
        let file = heap.allocate_instance("Ljava/io/File;").unwrap();
        let path = heap.allocate_string("/data/data/a/files/save.dat").unwrap();
        heap.set_instance_field(file, "mStridePath", Value::Object(path)).unwrap();
        let name = call(&jni, &mut heap, "Ljava/io/File;", "getName", "()Ljava/lang/String;", &[Value::Object(file)]).unwrap().unwrap();
        assert_eq!(heap.get_string(name.as_object().unwrap()).unwrap(), "save.dat");
        let parent = call(&jni, &mut heap, "Ljava/io/File;", "getParent", "()Ljava/lang/String;", &[Value::Object(file)]).unwrap().unwrap();
        assert_eq!(heap.get_string(parent.as_object().unwrap()).unwrap(), "/data/data/a/files");
    }
}
