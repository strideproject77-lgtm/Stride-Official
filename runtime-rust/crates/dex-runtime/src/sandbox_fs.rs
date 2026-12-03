//! Real, sandboxed app-private filesystem for `java.io.File` and the file
//! streams. Guest paths under `/data/data/<package>/` map into the directory
//! configured with `set_storage_dir`; any other path, and any `..` component,
//! is refused, so guest code can never reach host files outside its data dir.
//! Without a configured directory nothing exists and nothing can be created.
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::jni::{JniEnv, JniNativeRegistry};
use crate::types::Value;

pub type StorageRoot = Arc<Mutex<Option<PathBuf>>>;

const FILE: &str = "Ljava/io/File;";
const IN: &str = "Ljava/io/FileInputStream;";
const OUT: &str = "Ljava/io/FileOutputStream;";

fn file_not_found(path: &str) -> String {
    format!("java.io.FileNotFoundException: {path}")
}

/// Maps a guest path onto the host sandbox, or `None` when it is outside it.
pub(crate) fn host_path(root: &StorageRoot, package: &str, guest: &str) -> Option<PathBuf> {
    let base = root.lock().ok()?.clone()?;
    let prefix = format!("/data/data/{package}");
    let rest = guest.strip_prefix(&prefix)?;
    if !(rest.is_empty() || rest.starts_with('/')) {
        return None;
    }
    let relative = Path::new(rest.trim_start_matches('/'));
    relative.components().all(|part| matches!(part, Component::Normal(_)))
        .then(|| base.join(relative))
}

fn guest_path(env: &JniEnv<'_>, value: Value) -> Result<String, String> {
    let id = value.as_object().filter(|id| *id != 0)
        .ok_or("java.lang.NullPointerException: file")?;
    // A File carries `mStridePath`; a String is the path itself.
    if let Ok(field) = env.get_object_field(id, "mStridePath") {
        if let Some(path) = field.as_object().filter(|p| *p != 0) {
            return env.get_string_utf(path).map(str::to_owned);
        }
    }
    env.get_string_utf(id).map(str::to_owned)
}

fn resolve(env: &JniEnv<'_>, root: &StorageRoot, value: Value) -> Result<(String, Option<PathBuf>), String> {
    let guest = guest_path(env, value)?;
    let package = env.package_name().unwrap_or_default().to_owned();
    let host = host_path(root, &package, &guest);
    Ok((guest, host))
}

fn flag(value: bool) -> Result<Option<Value>, String> {
    Ok(Some(Value::Int(i32::from(value))))
}

fn bytes_of(env: &JniEnv<'_>, array: Value) -> Result<Vec<u8>, String> {
    let id = array.as_object().filter(|id| *id != 0).ok_or("java.lang.NullPointerException: byte[]")?;
    let length = env.heap.array_length(id).map_err(|e| format!("{e:?}"))?;
    (0..length).map(|i| env.heap.get_array_element(id, i as i32).map(|v| v.as_int() as u8)
        .map_err(|e| format!("{e:?}"))).collect()
}

fn register_file(jni: &mut JniNativeRegistry, root: &StorageRoot) {
    macro_rules! file_op {
        ($name:expr, $proto:expr, |$env:ident, $host:ident| $body:expr) => {{
            let root = root.clone();
            jni.register(FILE, $name, $proto, move |$env, args| {
                let (_, $host) = resolve($env, &root, args.first().copied().unwrap_or(Value::Null))?;
                $body
            });
        }};
    }
    file_op!("exists", "()Z", |_env, host| flag(host.is_some_and(|p| p.exists())));
    file_op!("isFile", "()Z", |_env, host| flag(host.is_some_and(|p| p.is_file())));
    file_op!("isDirectory", "()Z", |_env, host| flag(host.is_some_and(|p| p.is_dir())));
    file_op!("canRead", "()Z", |_env, host| flag(host.is_some_and(|p| p.exists())));
    file_op!("canWrite", "()Z", |_env, host| flag(host.is_some_and(|p| p.exists())));
    file_op!("length", "()J", |_env, host| {
        Ok(Some(Value::Long(host.and_then(|p| std::fs::metadata(p).ok()).filter(|m| m.is_file()).map_or(0, |m| m.len() as i64))))
    });
    file_op!("lastModified", "()J", |_env, host| {
        let millis = host.and_then(|p| std::fs::metadata(p).ok()).and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as i64);
        Ok(Some(Value::Long(millis)))
    });
    file_op!("mkdir", "()Z", |_env, host| flag(host.is_some_and(|p| !p.exists() && std::fs::create_dir(p).is_ok())));
    file_op!("mkdirs", "()Z", |_env, host| flag(host.is_some_and(|p| !p.exists() && std::fs::create_dir_all(p).is_ok())));
    file_op!("createNewFile", "()Z", |_env, host| {
        let Some(path) = host else { return Err("java.io.IOException: path is outside the app data directory".into()) };
        match std::fs::OpenOptions::new().write(true).create_new(true).open(path) {
            Ok(_) => flag(true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => flag(false),
            Err(error) => Err(format!("java.io.IOException: {error}")),
        }
    });
    file_op!("delete", "()Z", |_env, host| {
        flag(host.is_some_and(|p| if p.is_dir() { std::fs::remove_dir(&p).is_ok() } else { std::fs::remove_file(&p).is_ok() }))
    });
    file_op!("list", "()[Ljava/lang/String;", |env, host| {
        let Some(entries) = host.and_then(|p| std::fs::read_dir(p).ok()) else { return Ok(Some(Value::Null)) };
        let mut names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
        names.sort();
        let array = env.heap.allocate_array("[Ljava/lang/String;", names.len() as i32).map_err(|e| format!("{e:?}"))?;
        for (index, name) in names.iter().enumerate() {
            let text = env.new_string_utf(name)?;
            env.heap.set_array_element(array, index as i32, Value::Object(text)).map_err(|e| format!("{e:?}"))?;
        }
        Ok(Some(Value::Object(array)))
    });
    let rename_root = root.clone();
    jni.register(FILE, "renameTo", "(Ljava/io/File;)Z", move |env, args| {
        let (_, from) = resolve(env, &rename_root, args.first().copied().unwrap_or(Value::Null))?;
        let (_, to) = resolve(env, &rename_root, args.get(1).copied().unwrap_or(Value::Null))?;
        flag(from.zip(to).is_some_and(|(from, to)| std::fs::rename(from, to).is_ok()))
    });
}

fn register_streams(jni: &mut JniNativeRegistry, root: &StorageRoot) {
    for (proto, append) in [("(Ljava/lang/String;)V", false), ("(Ljava/io/File;)V", false),
        ("(Ljava/lang/String;Z)V", true), ("(Ljava/io/File;Z)V", true)] {
        let root = root.clone();
        jni.register(OUT, "<init>", proto, move |env, args| {
            let this = args.first().and_then(Value::as_object).filter(|id| *id != 0).ok_or("FileOutputStream receiver is null")?;
            let (guest, host) = resolve(env, &root, args.get(1).copied().unwrap_or(Value::Null))?;
            let host = host.ok_or_else(|| file_not_found(&guest))?;
            let keep = append && args.get(2).map(Value::as_int).unwrap_or(0) != 0;
            std::fs::OpenOptions::new().write(true).create(true).append(keep).truncate(!keep).open(&host)
                .map_err(|error| file_not_found(&format!("{guest} ({error})")))?;
            let path = env.new_string_utf(&host.to_string_lossy())?;
            env.set_object_field(this, "__stride_host_path", Value::Object(path))?;
            Ok(None)
        });
    }
    let append_bytes = |env: &JniEnv<'_>, this: u32, data: &[u8]| -> Result<(), String> {
        let path = env.get_object_field(this, "__stride_host_path").ok().and_then(|v| v.as_object()).filter(|p| *p != 0)
            .ok_or("java.io.IOException: Stream Closed")?;
        let path = env.get_string_utf(path)?.to_owned();
        std::fs::OpenOptions::new().append(true).open(&path)
            .and_then(|mut file| file.write_all(data)).map_err(|e| format!("java.io.IOException: {e}"))
    };
    jni.register(OUT, "write", "(I)V", move |env, args| {
        let this = args.first().and_then(Value::as_object).filter(|id| *id != 0).ok_or("receiver is null")?;
        append_bytes(env, this, &[args.get(1).map(Value::as_int).unwrap_or(0) as u8])?;
        Ok(None)
    });
    jni.register(OUT, "write", "([B)V", move |env, args| {
        let this = args.first().and_then(Value::as_object).filter(|id| *id != 0).ok_or("receiver is null")?;
        let data = bytes_of(env, args.get(1).copied().unwrap_or(Value::Null))?;
        append_bytes(env, this, &data)?;
        Ok(None)
    });
    jni.register(OUT, "write", "([BII)V", move |env, args| {
        let this = args.first().and_then(Value::as_object).filter(|id| *id != 0).ok_or("receiver is null")?;
        let data = bytes_of(env, args.get(1).copied().unwrap_or(Value::Null))?;
        let (offset, length) = (args.get(2).map(Value::as_int).unwrap_or(0), args.get(3).map(Value::as_int).unwrap_or(0));
        let slice = usize::try_from(offset).ok().zip(usize::try_from(length).ok())
            .and_then(|(o, l)| data.get(o..o.checked_add(l)?))
            .ok_or("java.lang.IndexOutOfBoundsException: write range")?;
        append_bytes(env, this, slice)?;
        Ok(None)
    });
    jni.register(OUT, "flush", "()V", |_env, _args| Ok(None));
    jni.register(OUT, "close", "()V", |env, args| {
        if let Some(this) = args.first().and_then(Value::as_object).filter(|id| *id != 0) {
            let _ = env.set_object_field(this, "__stride_host_path", Value::Null);
        }
        Ok(None)
    });

    for proto in ["(Ljava/lang/String;)V", "(Ljava/io/File;)V"] {
        let root = root.clone();
        jni.register(IN, "<init>", proto, move |env, args| {
            let this = args.first().and_then(Value::as_object).filter(|id| *id != 0).ok_or("FileInputStream receiver is null")?;
            let (guest, host) = resolve(env, &root, args.get(1).copied().unwrap_or(Value::Null))?;
            let host = host.filter(|p| p.is_file()).ok_or_else(|| file_not_found(&guest))?;
            let mut data = Vec::new();
            std::fs::File::open(&host).and_then(|mut f| f.read_to_end(&mut data))
                .map_err(|error| file_not_found(&format!("{guest} ({error})")))?;
            let array = env.heap.allocate_array("[B", data.len() as i32).map_err(|e| format!("{e:?}"))?;
            for (index, byte) in data.iter().enumerate() {
                env.heap.set_array_element(array, index as i32, Value::Int(i32::from(*byte as i8))).map_err(|e| format!("{e:?}"))?;
            }
            env.set_object_field(this, "__stride_data", Value::Object(array))?;
            env.set_object_field(this, "__stride_pos", Value::Int(0))?;
            Ok(None)
        });
    }
    fn state(env: &JniEnv<'_>, args: &[Value]) -> Result<(u32, u32, usize, usize), String> {
        let this = args.first().and_then(Value::as_object).filter(|id| *id != 0).ok_or("receiver is null")?;
        let data = env.get_object_field(this, "__stride_data").ok().and_then(|v| v.as_object()).filter(|d| *d != 0)
            .ok_or("java.io.IOException: Stream Closed")?;
        let length = env.heap.array_length(data).map_err(|e| format!("{e:?}"))?;
        let pos = env.get_object_field(this, "__stride_pos")?.as_int().max(0) as usize;
        Ok((this, data, pos, length))
    }
    jni.register(IN, "read", "()I", |env, args| {
        let (this, data, pos, length) = state(env, args)?;
        if pos >= length { return Ok(Some(Value::Int(-1))); }
        let byte = env.heap.get_array_element(data, pos as i32).map_err(|e| format!("{e:?}"))?.as_int() as u8;
        env.set_object_field(this, "__stride_pos", Value::Int(pos as i32 + 1))?;
        Ok(Some(Value::Int(i32::from(byte))))
    });
    for (proto, ranged) in [("([B)I", false), ("([BII)I", true)] {
        jni.register(IN, "read", proto, move |env, args| {
            let (this, data, pos, length) = state(env, args)?;
            let target = args.get(1).and_then(Value::as_object).filter(|id| *id != 0).ok_or("java.lang.NullPointerException: buffer")?;
            let capacity = env.heap.array_length(target).map_err(|e| format!("{e:?}"))?;
            let (offset, wanted) = if ranged {
                let (o, l) = (args.get(2).map(Value::as_int).unwrap_or(0), args.get(3).map(Value::as_int).unwrap_or(0));
                if o < 0 || l < 0 || o as usize + l as usize > capacity { return Err("java.lang.IndexOutOfBoundsException: read range".into()); }
                (o as usize, l as usize)
            } else { (0, capacity) };
            if wanted == 0 { return Ok(Some(Value::Int(0))); }
            if pos >= length { return Ok(Some(Value::Int(-1))); }
            let count = wanted.min(length - pos);
            for i in 0..count {
                let byte = env.heap.get_array_element(data, (pos + i) as i32).map_err(|e| format!("{e:?}"))?;
                env.heap.set_array_element(target, (offset + i) as i32, byte).map_err(|e| format!("{e:?}"))?;
            }
            env.set_object_field(this, "__stride_pos", Value::Int((pos + count) as i32))?;
            Ok(Some(Value::Int(count as i32)))
        });
    }
    jni.register(IN, "available", "()I", |env, args| {
        let (_, _, pos, length) = state(env, args)?;
        Ok(Some(Value::Int(length.saturating_sub(pos) as i32)))
    });
    jni.register(IN, "skip", "(J)J", |env, args| {
        let (this, _, pos, length) = state(env, args)?;
        let skipped = args.get(1).map(Value::as_long).unwrap_or(0).clamp(0, (length - pos.min(length)) as i64);
        env.set_object_field(this, "__stride_pos", Value::Int((pos as i64 + skipped) as i32))?;
        Ok(Some(Value::Long(skipped)))
    });
    jni.register(IN, "close", "()V", |env, args| {
        if let Some(this) = args.first().and_then(Value::as_object).filter(|id| *id != 0) {
            let _ = env.set_object_field(this, "__stride_data", Value::Null);
        }
        Ok(None)
    });
}

pub(crate) fn register_sandbox_fs(jni: &mut JniNativeRegistry, root: StorageRoot) {
    register_file(jni, &root);
    register_streams(jni, &root);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap::ManagedHeap;

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("stride-fs-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn call(jni: &JniNativeRegistry, heap: &mut ManagedHeap, class: &str, name: &str, proto: &str, args: &[Value])
        -> Result<Option<Value>, String>
    {
        let handler = jni.find(class, name, proto).unwrap_or_else(|| panic!("{class}.{name}{proto}")).clone();
        let mut env = jni.env(heap);
        handler(&mut env, args)
    }

    fn file(heap: &mut ManagedHeap, path: &str) -> Value {
        let id = heap.allocate_instance(FILE).unwrap();
        let text = heap.allocate_string(path).unwrap();
        heap.set_instance_field(id, "mStridePath", Value::Object(text)).unwrap();
        Value::Object(id)
    }

    #[test]
    fn sandbox_maps_only_the_app_data_directory() {
        let root: StorageRoot = Arc::new(Mutex::new(Some(PathBuf::from("/tmp/sandbox"))));
        assert_eq!(host_path(&root, "a.b", "/data/data/a.b/files/x"), Some(PathBuf::from("/tmp/sandbox/files/x")));
        assert_eq!(host_path(&root, "a.b", "/data/data/a.b"), Some(PathBuf::from("/tmp/sandbox/")));
        for outside in ["/etc/passwd", "/data/data/a.bc/files", "/data/data/a.b/../x", "/data/data/a.b/files/../../x", "files/x"] {
            assert_eq!(host_path(&root, "a.b", outside), None, "{outside}");
        }
        assert_eq!(host_path(&Arc::new(Mutex::new(None)), "a.b", "/data/data/a.b/x"), None);
    }

    #[test]
    fn files_and_streams_round_trip_through_the_real_disk() {
        let dir = scratch("roundtrip");
        let root: StorageRoot = Arc::new(Mutex::new(Some(dir.clone())));
        let mut jni = JniNativeRegistry::new();
        register_sandbox_fs(&mut jni, root);
        jni.set_app_identity(crate::framework::PackageInfo {
            package_name: "com.example.game".into(), version_code: 1, version_name: "1".into(), min_sdk: 21, target_sdk: 34,
            permissions: vec![], activities: vec![], services: vec![], application_class: None, launcher_activity: None,
        }).unwrap();
        let mut heap = ManagedHeap::default();

        let folder = file(&mut heap, "/data/data/com.example.game/files");
        assert_eq!(call(&jni, &mut heap, FILE, "exists", "()Z", &[folder]).unwrap(), Some(Value::Int(0)));
        assert_eq!(call(&jni, &mut heap, FILE, "mkdirs", "()Z", &[folder]).unwrap(), Some(Value::Int(1)));
        let save = file(&mut heap, "/data/data/com.example.game/files/save.dat");
        let output = Value::Object(heap.allocate_instance(OUT).unwrap());
        call(&jni, &mut heap, OUT, "<init>", "(Ljava/io/File;)V", &[output, save]).unwrap();
        call(&jni, &mut heap, OUT, "write", "(I)V", &[output, Value::Int(0xAB)]).unwrap();
        let chunk = heap.allocate_array("[B", 3).unwrap();
        for (i, b) in [1, 2, 3].into_iter().enumerate() { heap.set_array_element(chunk, i as i32, Value::Int(b)).unwrap(); }
        call(&jni, &mut heap, OUT, "write", "([B)V", &[output, Value::Object(chunk)]).unwrap();
        call(&jni, &mut heap, OUT, "close", "()V", &[output]).unwrap();
        assert_eq!(std::fs::read(dir.join("files/save.dat")).unwrap(), [0xAB, 1, 2, 3]);
        assert_eq!(call(&jni, &mut heap, FILE, "length", "()J", &[save]).unwrap(), Some(Value::Long(4)));

        let input = Value::Object(heap.allocate_instance(IN).unwrap());
        call(&jni, &mut heap, IN, "<init>", "(Ljava/io/File;)V", &[input, save]).unwrap();
        assert_eq!(call(&jni, &mut heap, IN, "read", "()I", &[input]).unwrap(), Some(Value::Int(0xAB)));
        let buffer = heap.allocate_array("[B", 8).unwrap();
        assert_eq!(call(&jni, &mut heap, IN, "read", "([B)I", &[input, Value::Object(buffer)]).unwrap(), Some(Value::Int(3)));
        assert_eq!(call(&jni, &mut heap, IN, "read", "()I", &[input]).unwrap(), Some(Value::Int(-1)));

        let outside = file(&mut heap, "/data/data/com.example.game/files/../../escape");
        assert_eq!(call(&jni, &mut heap, FILE, "exists", "()Z", &[outside]).unwrap(), Some(Value::Int(0)));
        let missing = file(&mut heap, "/data/data/com.example.game/files/none");
        let stream = Value::Object(heap.allocate_instance(IN).unwrap());
        assert!(call(&jni, &mut heap, IN, "<init>", "(Ljava/io/File;)V", &[stream, missing]).unwrap_err().contains("FileNotFoundException"));
        assert_eq!(call(&jni, &mut heap, FILE, "delete", "()Z", &[save]).unwrap(), Some(Value::Int(1)));
        let _ = std::fs::remove_dir_all(dir);
    }
}
