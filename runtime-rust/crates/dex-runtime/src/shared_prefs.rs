//! Managed SharedPreferences JNI bridge with staged editors and per-app disk persistence.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use crate::jni::JniNativeRegistry;
use crate::types::Value;

pub type PreferenceStore = Arc<Mutex<HashMap<String, HashMap<String, PreferenceValue>>>>;
pub type EditorStore = Arc<Mutex<HashMap<u32, EditorChanges>>>;
pub type PreferenceDir = Arc<Mutex<Option<PathBuf>>>;

#[derive(Debug, Clone, PartialEq)]
pub enum PreferenceValue { Primitive(Value), String(String) }
#[derive(Debug, Default)]
pub struct EditorChanges { clear: bool, changes: HashMap<String, Option<PreferenceValue>> }

static TEMP_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
const MAX_PREFERENCE_FILE_BYTES: u64 = 16 * 1024 * 1024;

fn string_arg(env: &crate::jni::JniEnv<'_>, args: &[Value], index: usize) -> Result<String, String> {
    let id = args.get(index).and_then(Value::as_object)
        .ok_or_else(|| format!("SharedPreferences string argument {index} is null"))?;
    Ok(env.get_string_utf(id)?.to_owned())
}
fn object(args: &[Value], index: usize) -> Result<u32, String> {
    args.get(index).and_then(Value::as_object).filter(|id| *id != 0)
        .ok_or_else(|| format!("SharedPreferences receiver argument {index} is null"))
}
fn preference_name(env: &crate::jni::JniEnv<'_>, receiver: u32) -> Result<String, String> {
    let id = env.get_object_field(receiver, "mStrideName")?.as_object()
        .ok_or("SharedPreferences name is missing")?;
    Ok(env.get_string_utf(id)?.to_owned())
}
fn stage(editors: &EditorStore, editor: u32, key: String, value: Option<PreferenceValue>) -> Result<(), String> {
    editors.lock().map_err(|_| "SharedPreferences editor lock poisoned")?
        .entry(editor).or_default().changes.insert(key, value);
    Ok(())
}
fn apply_editor(store: &PreferenceStore, editors: &EditorStore, editor: u32, file: &str) -> Result<(), String> {
    let pending = editors.lock().map_err(|_| "SharedPreferences editor lock poisoned")?
        .remove(&editor).unwrap_or_default();
    let mut guard = store.lock().map_err(|_| "SharedPreferences store lock poisoned")?;
    let entries = guard.entry(file.to_owned()).or_default();
    if pending.clear { entries.clear(); }
    for (key, value) in pending.changes {
        match value { Some(value) => { entries.insert(key, value); }, None => { entries.remove(&key); } }
    }
    Ok(())
}

fn register(jni: &mut JniNativeRegistry, store: PreferenceStore, editors: EditorStore) {
    let shared = store.clone();
    jni.register("Landroid/app/Activity;", "getSharedPreferences",
        "(Ljava/lang/String;I)Landroid/content/SharedPreferences;", move |env, args| {
            let activity = object(args, 0)?;
            let name = string_arg(env, args, 1)?;
            let prefs = env.heap.allocate_instance("Landroid/content/SharedPreferences;")
                .map_err(|error| format!("SharedPreferences allocation failed: {error:?}"))?;
            let name_id = env.heap.allocate_string(&name)
                .map_err(|error| format!("SharedPreferences name allocation failed: {error:?}"))?;
            env.set_object_field(prefs, "mStrideName", Value::Object(name_id))?;
            env.set_object_field(prefs, "mStrideActivity", Value::Object(activity))?;
            shared.lock().map_err(|_| "SharedPreferences store lock poisoned")?.entry(name).or_default();
            Ok(Some(Value::Object(prefs)))
        });
    let default_store = store.clone();
    jni.register("Landroid/preference/PreferenceManager;", "getDefaultSharedPreferences",
        "(Landroid/content/Context;)Landroid/content/SharedPreferences;", move |env, args| {
            let context = object(args, 0)?;
            let prefs = env.heap.allocate_instance("Landroid/content/SharedPreferences;")
                .map_err(|error| format!("Default SharedPreferences allocation failed: {error:?}"))?;
            let name = env.heap.allocate_string("default")
                .map_err(|error| format!("Default SharedPreferences name allocation failed: {error:?}"))?;
            env.set_object_field(prefs, "mStrideName", Value::Object(name))?;
            env.set_object_field(prefs, "mStrideContext", Value::Object(context))?;
            default_store.lock().map_err(|_| "SharedPreferences store lock poisoned")?
                .entry("default".to_owned()).or_default();
            Ok(Some(Value::Object(prefs)))
        });
    jni.register("Landroid/content/SharedPreferences;", "edit",
        "()Landroid/content/SharedPreferences$Editor;", {
            let editors = editors.clone();
            move |env, args| {
                let prefs = object(args, 0)?;
                let editor = env.heap.allocate_instance("Landroid/content/SharedPreferences$Editor;")
                    .map_err(|error| format!("SharedPreferences.Editor allocation failed: {error:?}"))?;
                let name = env.get_object_field(prefs, "mStrideName")?;
                env.set_object_field(editor, "mStrideName", name)?;
                editors.lock().map_err(|_| "SharedPreferences editor lock poisoned")?
                    .insert(editor, EditorChanges::default());
                Ok(Some(Value::Object(editor)))
            }
        });

    for (name, prototype, fallback) in [
        ("getBoolean", "(Ljava/lang/String;Z)Z", Value::Int(0)),
        ("getInt", "(Ljava/lang/String;I)I", Value::Int(0)),
        ("getLong", "(Ljava/lang/String;J)J", Value::Long(0)),
        ("getFloat", "(Ljava/lang/String;F)F", Value::Float(0.0)),
    ] {
        let store = store.clone();
        jni.register("Landroid/content/SharedPreferences;", name, prototype, move |env, args| {
            let file = preference_name(env, object(args, 0)?)?;
            let key = string_arg(env, args, 1)?;
            let fallback = args.get(2).copied().unwrap_or(fallback);
            let guard = store.lock().map_err(|_| "SharedPreferences store lock poisoned")?;
            let value = guard.get(&file).and_then(|entries| entries.get(&key));
            Ok(Some(match value { Some(PreferenceValue::Primitive(value)) => *value, _ => fallback }))
        });
    }
    jni.register("Landroid/content/SharedPreferences;", "getString",
        "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;", {
            let store = store.clone();
            move |env, args| {
                let file = preference_name(env, object(args, 0)?)?;
                let key = string_arg(env, args, 1)?;
                let guard = store.lock().map_err(|_| "SharedPreferences store lock poisoned")?;
                let text = match guard.get(&file).and_then(|entries| entries.get(&key)) {
                    Some(PreferenceValue::String(value)) => Some(value.as_str()), _ => None,
                };
                if let Some(text) = text {
                    let id = env.heap.allocate_string(text)
                        .map_err(|error| format!("SharedPreferences string allocation failed: {error:?}"))?;
                    Ok(Some(Value::Object(id)))
                } else { Ok(Some(args.get(2).copied().unwrap_or(Value::Null))) }
            }
        });
    jni.register("Landroid/content/SharedPreferences;", "contains", "(Ljava/lang/String;)Z", {
        let store = store.clone();
        move |env, args| {
            let file = preference_name(env, object(args, 0)?)?;
            let key = string_arg(env, args, 1)?;
            let found = store.lock().map_err(|_| "SharedPreferences store lock poisoned")?
                .get(&file).is_some_and(|entries| entries.contains_key(&key));
            Ok(Some(Value::Int(if found { 1 } else { 0 })))
        }
    });
    for (name, prototype) in [
        ("putBoolean", "(Ljava/lang/String;Z)Landroid/content/SharedPreferences$Editor;"),
        ("putInt", "(Ljava/lang/String;I)Landroid/content/SharedPreferences$Editor;"),
        ("putLong", "(Ljava/lang/String;J)Landroid/content/SharedPreferences$Editor;"),
        ("putFloat", "(Ljava/lang/String;F)Landroid/content/SharedPreferences$Editor;"),
    ] {
        let editors = editors.clone();
        jni.register("Landroid/content/SharedPreferences$Editor;", name, prototype, move |env, args| {
            let editor = object(args, 0)?;
            stage(&editors, editor, string_arg(env, args, 1)?,
                Some(PreferenceValue::Primitive(args.get(2).copied().unwrap_or(Value::Int(0)))))?;
            Ok(Some(Value::Object(editor)))
        });
    }
    {
        let editors = editors.clone();
        jni.register("Landroid/content/SharedPreferences$Editor;", "putString",
            "(Ljava/lang/String;Ljava/lang/String;)Landroid/content/SharedPreferences$Editor;", move |env, args| {
                let editor = object(args, 0)?;
                let value = match args.get(2).copied().unwrap_or(Value::Null).as_object() {
                    Some(id) if id != 0 => Some(PreferenceValue::String(env.get_string_utf(id)?.to_owned())),
                    _ => None,
                };
                stage(&editors, editor, string_arg(env, args, 1)?, value)?;
                Ok(Some(Value::Object(editor)))
            });
    }
    jni.register("Landroid/content/SharedPreferences$Editor;", "remove",
        "(Ljava/lang/String;)Landroid/content/SharedPreferences$Editor;", {
            let editors = editors.clone();
            move |env, args| {
                let editor = object(args, 0)?;
                stage(&editors, editor, string_arg(env, args, 1)?, None)?;
                Ok(Some(Value::Object(editor)))
            }
        });
    jni.register("Landroid/content/SharedPreferences$Editor;", "clear",
        "()Landroid/content/SharedPreferences$Editor;", {
            let editors = editors.clone();
            move |_env, args| {
                let editor = object(args, 0)?;
                let mut guard = editors.lock().map_err(|_| "SharedPreferences editor lock poisoned")?;
                let pending = guard.entry(editor).or_default();
                pending.clear = true;
                pending.changes.clear();
                Ok(Some(Value::Object(editor)))
            }
        });
    for (name, prototype, returns_bool) in [("apply", "()V", false), ("commit", "()Z", true)] {
        let store = store.clone();
        let editors = editors.clone();
        jni.register("Landroid/content/SharedPreferences$Editor;", name, prototype, move |env, args| {
            let editor = object(args, 0)?;
            let file = preference_name(env, editor)?;
            let success = apply_editor(&store, &editors, editor, &file).is_ok();
            Ok(if returns_bool { Some(Value::Int(if success { 1 } else { 0 })) } else { None })
        });
    }
}
pub(crate) fn register_shared_preferences(jni: &mut JniNativeRegistry, store: PreferenceStore, editors: EditorStore) {
    register(jni, store, editors);
}

fn escape_field(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() { match ch { '\\' => out.push_str("\\\\"), '\t' => out.push_str("\\t"),
        '\n' => out.push_str("\\n"), '\r' => out.push_str("\\r"), other => out.push(other) } }
    out
}
fn unescape_field(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' { out.push(ch); continue; }
        match chars.next() { Some('t') => out.push('\t'), Some('n') => out.push('\n'),
            Some('r') => out.push('\r'), Some('\\') => out.push('\\'),
            Some(other) => { out.push('\\'); out.push(other); }, None => out.push('\\') }
    }
    out
}
fn file_stem_for(name: &str) -> String {
    if name.is_empty() { return "%EMPTY".to_owned(); }
    let mut out = String::with_capacity(name.len());
    for byte in name.bytes() { match byte {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => out.push(byte as char),
        _ => out.push_str(&format!("%{byte:02X}")),
    }}
    out
}
fn decode_file_stem(stem: &str) -> Option<String> {
    if stem == "%EMPTY" { return Some(String::new()); }
    let bytes = stem.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?); index += 3;
        } else { out.push(bytes[index]); index += 1; }
    }
    String::from_utf8(out).ok()
}
fn encode_entries(entries: &HashMap<String, PreferenceValue>) -> String {
    let mut keys: Vec<&String> = entries.keys().collect(); keys.sort();
    let mut out = String::new();
    for key in keys {
        let line = match &entries[key] {
            PreferenceValue::Primitive(Value::Int(v)) => format!("i\t{}\t{v}\n", escape_field(key)),
            PreferenceValue::Primitive(Value::Long(v)) => format!("l\t{}\t{v}\n", escape_field(key)),
            PreferenceValue::Primitive(Value::Float(v)) => format!("f\t{}\t{}\n", escape_field(key), v.to_bits()),
            PreferenceValue::Primitive(Value::Double(v)) => format!("d\t{}\t{}\n", escape_field(key), v.to_bits()),
            PreferenceValue::String(v) => format!("s\t{}\t{}\n", escape_field(key), escape_field(v)),
            PreferenceValue::Primitive(Value::Null | Value::Object(_)) => continue,
        };
        out.push_str(&line);
    }
    out
}
fn decode_entries(text: &str) -> HashMap<String, PreferenceValue> {
    let mut entries = HashMap::new();
    for line in text.lines() {
        let mut parts = line.splitn(3, '\t');
        let (Some(kind), Some(key), Some(raw)) = (parts.next(), parts.next(), parts.next()) else { continue; };
        let value = match kind {
            "i" => raw.parse::<i32>().ok().map(|v| PreferenceValue::Primitive(Value::Int(v))),
            "l" => raw.parse::<i64>().ok().map(|v| PreferenceValue::Primitive(Value::Long(v))),
            "f" => raw.parse::<u32>().ok().map(|v| PreferenceValue::Primitive(Value::Float(f32::from_bits(v)))),
            "d" => raw.parse::<u64>().ok().map(|v| PreferenceValue::Primitive(Value::Double(f64::from_bits(v)))),
            "s" => Some(PreferenceValue::String(unescape_field(raw))), _ => None,
        };
        if let Some(value) = value { entries.insert(unescape_field(key), value); }
    }
    entries
}
pub(crate) fn flush_preference_file(store: &PreferenceStore, dir: &PreferenceDir, name: &str) -> Result<(), String> {
    let directory_guard = dir.lock().map_err(|_| "preference directory lock poisoned")?;
    let Some(directory) = directory_guard.as_ref() else { return Ok(()); };
    let text = {
        let guard = store.lock().map_err(|_| "SharedPreferences store lock poisoned")?;
        guard.get(name).map(encode_entries).unwrap_or_default()
    };
    let final_path = directory.join(format!("{}.tsv", file_stem_for(name)));
    let sequence = TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temp_path = directory.join(format!(".prefs-{}-{sequence}.tmp", std::process::id()));
    std::fs::write(&temp_path, text.as_bytes())
        .map_err(|error| format!("cannot write {}: {error}", temp_path.display()))?;
    if let Err(error) = std::fs::rename(&temp_path, &final_path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(format!("cannot replace {}: {error}", final_path.display()));
    }
    Ok(())
}
pub fn load_preferences_dir(store: &PreferenceStore, directory: &Path) -> Result<usize, String> {
    let read = std::fs::read_dir(directory)
        .map_err(|error| format!("cannot read preference directory {}: {error}", directory.display()))?;
    let mut loaded = 0;
    for entry in read {
        let path = entry.map_err(|error| format!("cannot enumerate preferences: {error}"))?.path();
        if !path.is_file() || path.extension().and_then(|ext| ext.to_str()) != Some("tsv") { continue; }
        let metadata = std::fs::metadata(&path).map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
        if metadata.len() > MAX_PREFERENCE_FILE_BYTES { continue; }
        let Some(stem) = path.file_stem().and_then(|v| v.to_str()) else { continue; };
        let Some(name) = decode_file_stem(stem) else { continue; };
        let text = std::fs::read_to_string(&path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        store.lock().map_err(|_| "SharedPreferences store lock poisoned")?.insert(name, decode_entries(&text));
        loaded += 1;
    }
    Ok(loaded)
}
pub(crate) fn register_persistence(jni: &mut JniNativeRegistry, store: PreferenceStore,
    editors: EditorStore, dir: PreferenceDir) {
    for (name, prototype, returns_bool) in [("apply", "()V", false), ("commit", "()Z", true)] {
        let store = store.clone();
        let editors = editors.clone();
        let dir = dir.clone();
        jni.register("Landroid/content/SharedPreferences$Editor;", name, prototype, move |env, args| {
            let editor = object(args, 0)?;
            let file = preference_name(env, editor)?;
            apply_editor(&store, &editors, editor, &file)?;
            if returns_bool {
                let success = flush_preference_file(&store, &dir, &file).is_ok();
                Ok(Some(Value::Int(if success { 1 } else { 0 })))
            } else {
                let store = store.clone();
                let dir = dir.clone();
                std::thread::spawn(move || { let _ = flush_preference_file(&store, &dir, &file); });
                Ok(None)
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap::ManagedHeap;
    use crate::jni::JniEnv;
    fn scratch_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("stride-prefs-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap(); dir
    }
    #[test]
    fn editor_stages_until_commit_and_round_trips_string_values() {
        let dir = scratch_dir("jni");
        let store: PreferenceStore = Arc::new(Mutex::new(HashMap::new()));
        let editors: EditorStore = Arc::new(Mutex::new(HashMap::new()));
        let location: PreferenceDir = Arc::new(Mutex::new(Some(dir.clone())));
        let mut registry = JniNativeRegistry::new();
        register(&mut registry, store.clone(), editors.clone());
        register_persistence(&mut registry, store.clone(), editors, location);
        let mut heap = ManagedHeap::default();
        let activity = heap.allocate_instance("Lgame/MainActivity;").unwrap();
        let name = heap.allocate_string("scores").unwrap();
        let key = heap.allocate_string("best").unwrap();
        let text_key = heap.allocate_string("label").unwrap();
        let text_value = heap.allocate_string("2048").unwrap();
        let get = registry.find("Landroid/app/Activity;", "getSharedPreferences",
            "(Ljava/lang/String;I)Landroid/content/SharedPreferences;").unwrap().clone();
        let prefs = get(&mut JniEnv::new(&mut heap), &[Value::Object(activity), Value::Object(name), Value::Int(0)])
            .unwrap().unwrap().as_object().unwrap();
        let edit = registry.find("Landroid/content/SharedPreferences;", "edit",
            "()Landroid/content/SharedPreferences$Editor;").unwrap().clone();
        let editor = edit(&mut JniEnv::new(&mut heap), &[Value::Object(prefs)]).unwrap().unwrap().as_object().unwrap();
        let put = registry.find("Landroid/content/SharedPreferences$Editor;", "putInt",
            "(Ljava/lang/String;I)Landroid/content/SharedPreferences$Editor;").unwrap().clone();
        put(&mut JniEnv::new(&mut heap), &[Value::Object(editor), Value::Object(key), Value::Int(2048)]).unwrap();
        let read = registry.find("Landroid/content/SharedPreferences;", "getInt", "(Ljava/lang/String;I)I").unwrap().clone();
        assert_eq!(read(&mut JniEnv::new(&mut heap), &[Value::Object(prefs), Value::Object(key), Value::Int(0)]).unwrap(), Some(Value::Int(0)));
        let put_string = registry.find("Landroid/content/SharedPreferences$Editor;", "putString",
            "(Ljava/lang/String;Ljava/lang/String;)Landroid/content/SharedPreferences$Editor;").unwrap().clone();
        put_string(&mut JniEnv::new(&mut heap), &[Value::Object(editor), Value::Object(text_key), Value::Object(text_value)]).unwrap();
        let commit = registry.find("Landroid/content/SharedPreferences$Editor;", "commit", "()Z").unwrap().clone();
        assert_eq!(commit(&mut JniEnv::new(&mut heap), &[Value::Object(editor)]).unwrap(), Some(Value::Int(1)));
        assert_eq!(read(&mut JniEnv::new(&mut heap), &[Value::Object(prefs), Value::Object(key), Value::Int(0)]).unwrap(), Some(Value::Int(2048)));
        let get_string = registry.find("Landroid/content/SharedPreferences;", "getString",
            "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;").unwrap().clone();
        let value = get_string(&mut JniEnv::new(&mut heap), &[Value::Object(prefs), Value::Object(text_key), Value::Null])
            .unwrap().unwrap().as_object().unwrap();
        assert_eq!(heap.get_string(value).unwrap(), "2048");
        assert!(dir.join("scores.tsv").exists());
        let restored: PreferenceStore = Arc::new(Mutex::new(HashMap::new()));
        assert_eq!(load_preferences_dir(&restored, &dir).unwrap(), 1);
        let restored_values = restored.lock().unwrap();
        assert!(matches!(restored_values.get("scores").and_then(|values| values.get("best")),
            Some(PreferenceValue::Primitive(Value::Int(2048)))));
        assert!(matches!(restored_values.get("scores").and_then(|values| values.get("label")),
            Some(PreferenceValue::String(value)) if value == "2048"));
        drop(restored_values);
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn clear_and_remove_are_staged_until_commit() {
        let store: PreferenceStore = Arc::new(Mutex::new(HashMap::new()));
        let editors: EditorStore = Arc::new(Mutex::new(HashMap::new()));
        store.lock().unwrap().entry("prefs".into()).or_default()
            .insert("old".into(), PreferenceValue::Primitive(Value::Int(1)));
        let mut registry = JniNativeRegistry::new(); register(&mut registry, store.clone(), editors);
        let mut heap = ManagedHeap::default();
        let activity = heap.allocate_instance("Lgame/MainActivity;").unwrap();
        let name = heap.allocate_string("prefs").unwrap();
        let key = heap.allocate_string("old").unwrap();
        let get = registry.find("Landroid/app/Activity;", "getSharedPreferences",
            "(Ljava/lang/String;I)Landroid/content/SharedPreferences;").unwrap().clone();
        let prefs = get(&mut JniEnv::new(&mut heap), &[Value::Object(activity), Value::Object(name), Value::Int(0)])
            .unwrap().unwrap().as_object().unwrap();
        let edit = registry.find("Landroid/content/SharedPreferences;", "edit",
            "()Landroid/content/SharedPreferences$Editor;").unwrap().clone();
        let editor = edit(&mut JniEnv::new(&mut heap), &[Value::Object(prefs)]).unwrap().unwrap().as_object().unwrap();
        let remove = registry.find("Landroid/content/SharedPreferences$Editor;", "remove",
            "(Ljava/lang/String;)Landroid/content/SharedPreferences$Editor;").unwrap().clone();
        remove(&mut JniEnv::new(&mut heap), &[Value::Object(editor), Value::Object(key)]).unwrap();
        assert!(store.lock().unwrap().get("prefs").unwrap().contains_key("old"));
        let commit = registry.find("Landroid/content/SharedPreferences$Editor;", "commit", "()Z").unwrap().clone();
        commit(&mut JniEnv::new(&mut heap), &[Value::Object(editor)]).unwrap();
        assert!(!store.lock().unwrap().get("prefs").unwrap().contains_key("old"));
    }
    #[test]
    fn file_stems_are_injective_and_path_safe() {
        for name in ["default", "my prefs", "../escape", "a.b", "%41", "", "ünï"] {
            let stem = file_stem_for(name);
            assert!(!stem.contains('/') && !stem.contains('.'));
            assert_eq!(decode_file_stem(&stem).as_deref(), Some(name));
        }
        assert_ne!(file_stem_for("a b"), file_stem_for("a%20b"));
    }
    #[test]
    fn concurrent_flushes_round_trip_and_leave_no_temp_files() {
        let dir = scratch_dir("concurrent");
        let store: PreferenceStore = Arc::new(Mutex::new(HashMap::new()));
        let location: PreferenceDir = Arc::new(Mutex::new(Some(dir.clone())));
        store.lock().unwrap().entry("game state".into()).or_default()
            .insert("score".into(), PreferenceValue::Primitive(Value::Long(4096)));
        store.lock().unwrap().get_mut("game state").unwrap()
            .insert("label".into(), PreferenceValue::String("hello\tworld".into()));
        let mut workers = Vec::new();
        for _ in 0..8 {
            let store = store.clone(); let location = location.clone();
            workers.push(std::thread::spawn(move || flush_preference_file(&store, &location, "game state").unwrap()));
        }
        for worker in workers { worker.join().unwrap(); }
        let restored: PreferenceStore = Arc::new(Mutex::new(HashMap::new()));
        assert_eq!(load_preferences_dir(&restored, &dir).unwrap(), 1);
        assert_eq!(restored.lock().unwrap().get("game state").unwrap().get("score"),
            Some(&PreferenceValue::Primitive(Value::Long(4096))));
        assert_eq!(restored.lock().unwrap().get("game state").unwrap().get("label"),
            Some(&PreferenceValue::String("hello\tworld".into())));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}
