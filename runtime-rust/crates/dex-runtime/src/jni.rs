//! JNI native compatibility bridge and method dispatch boundary.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use crate::types::Value;
use crate::heap::{GcReport, ManagedHeap};
use crate::framework::PackageInfo;
use stride_axml::ManifestMetadata;
use crate::native_symbols::{jni_long_symbol, jni_short_symbol};

static MATH_RANDOM_STATE: AtomicU64 = AtomicU64::new(0);

fn next_java_math_random() -> f64 {
    let mut state = MATH_RANDOM_STATE.load(Ordering::Relaxed);
    loop {
        if state == 0 {
            let seed = SystemTime::now().duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos() as u64)
                .unwrap_or(0x9e37_79b9_7f4a_7c15)
                .max(1);
            state = match MATH_RANDOM_STATE.compare_exchange(
                0, seed, Ordering::Relaxed, Ordering::Relaxed,
            ) {
                Ok(_) => seed,
                Err(actual) => actual,
            };
        }
        let mut next = state;
        next ^= next << 13;
        next ^= next >> 7;
        next ^= next << 17;
        if next == 0 { next = 0x9e37_79b9_7f4a_7c15; }
        if MATH_RANDOM_STATE.compare_exchange(state, next, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            return (next >> 11) as f64 * (1.0 / ((1u64 << 53) as f64));
        }
        state = MATH_RANDOM_STATE.load(Ordering::Relaxed);
    }
}



// Process-relative monotonic clock used for Android uptime APIs. Unlike wall-clock
// time, this source cannot jump when the device clock or time zone is adjusted.
fn monotonic_uptime_millis() -> i64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    ORIGIN.get_or_init(Instant::now).elapsed().as_millis().min(i64::MAX as u128) as i64
}

pub type NativeHandler = Arc<dyn Fn(&mut JniEnv, &[Value]) -> Result<Option<Value>, String> + Send + Sync>;


#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedAndroidUri {
    scheme: Option<String>,
    authority: Option<String>,
    host: Option<String>,
    path: Option<String>,
    query: Option<String>,
    fragment: Option<String>,
    absolute: bool,
    hierarchical: bool,
}

fn parse_android_uri(raw: &str) -> Result<ParsedAndroidUri, String> {
    if raw.as_bytes().contains(&0) || raw.chars().any(|ch| ch.is_control()) {
        return Err("Uri contains a NUL or control character".into());
    }
    let (without_fragment, fragment) = match raw.split_once('#') {
        Some((left, right)) => (left, Some(right.to_owned())),
        None => (raw, None),
    };
    let (before_query, query) = match without_fragment.split_once('?') {
        Some((left, right)) => (left, Some(right.to_owned())),
        None => (without_fragment, None),
    };
    let scheme_end = before_query.find(':').filter(|colon| {
        let boundary = before_query.find('/').unwrap_or(usize::MAX)
            .min(before_query.find('?').unwrap_or(usize::MAX));
        *colon < boundary
    });
    let scheme = scheme_end.map(|end| before_query[..end].to_owned()).filter(|candidate| {
        let mut chars = candidate.chars();
        chars.next().is_some_and(|first| first.is_ascii_alphabetic())
            && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
    });
    let absolute = scheme.is_some();
    let remainder = if let Some(end) = scheme_end.filter(|_| absolute) {
        &before_query[end + 1..]
    } else {
        before_query
    };
    let hierarchical = !absolute || remainder.starts_with('/');
    let (authority, path) = if let Some(after_slashes) = remainder.strip_prefix("//") {
        let authority_end = after_slashes.find('/').unwrap_or(after_slashes.len());
        let authority = after_slashes[..authority_end].to_owned();
        let path = after_slashes[authority_end..].to_owned();
        (Some(authority), Some(path))
    } else if hierarchical {
        (None, Some(remainder.to_owned()))
    } else {
        (None, Some(remainder.to_owned()))
    };
    let host = authority.as_deref().and_then(|authority| {
        let without_user = authority.rsplit('@').next().unwrap_or(authority);
        if without_user.starts_with('[') {
            without_user.find(']').map(|end| without_user[..=end].to_owned())
        } else {
            Some(without_user.split(':').next().unwrap_or("").to_owned())
        }
    }).filter(|host| !host.is_empty());
    Ok(ParsedAndroidUri { scheme, authority, host, path, query, fragment, absolute, hierarchical })
}

fn uri_string_from_object(env: &JniEnv<'_>, uri_id: u32) -> Result<String, String> {
    let class = env.heap.get(uri_id)
        .map_err(|error| format!("Uri object lookup failed: {:?}", error))?
        .class_descriptor().to_owned();
    if class != "Landroid/net/Uri;" && class != "Landroid/net/Uri$StringUri;" {
        return Err(format!("expected android.net.Uri, got {class}"));
    }
    let value = env.get_object_field(uri_id, "mUriString")
        .map_err(|error| format!("Uri string field unavailable: {error}"))?;
    match value {
        Value::Object(string_id) => Ok(env.get_string_utf(string_id)?.to_owned()),
        _ => Err("Uri object has no string representation".into()),
    }
}

fn uri_component(env: &mut JniEnv<'_>, receiver: u32, component: &'static str) -> Result<Option<Value>, String> {
    let raw = uri_string_from_object(env, receiver)?;
    let parsed = parse_android_uri(&raw)?;
    let value = match component {
        "scheme" => parsed.scheme,
        "authority" => parsed.authority,
        "host" => parsed.host,
        "path" => parsed.path,
        "query" => parsed.query,
        "fragment" => parsed.fragment,
        _ => None,
    };
    value.map(|value| env.new_string_utf(&value).map(Value::Object)).transpose()
}


/// Opaque JNI reference handles. Guest-visible tokens are deliberately distinct
/// from managed-heap object IDs, so local/global lifetime rules can be enforced
/// without exposing Rust heap handles as JNI jobject values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuestReferenceKind {
    Local,
    Global,
    WeakGlobal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GuestReference {
    object_id: u32,
    kind: GuestReferenceKind,
}

/// Reference-token registry for the future guest JNIEnv ABI bridge.
/// Tokens are opaque integer handles, never host pointers.
#[derive(Debug, Clone)]
pub struct JniReferenceTable {
    entries: HashMap<u64, GuestReference>,
    local_frames: Vec<Vec<u64>>,
    next_handle: u64,
}

impl Default for JniReferenceTable {
    fn default() -> Self {
        // Keep opaque guest tokens outside the 32-bit managed-object ID range.
        // A token must never be mistaken for a raw heap object handle by bridge code.
        Self { entries: HashMap::new(), local_frames: vec![Vec::new()], next_handle: 1u64 << 32 }
    }
}

impl JniReferenceTable {
    pub fn new() -> Self { Self::default() }

    fn allocate(&mut self, object_id: u32, kind: GuestReferenceKind) -> Result<u64, String> {
        if object_id == 0 { return Ok(0); }
        let handle = self.next_handle;
        let next_handle = self.next_handle.checked_add(1)
            .ok_or_else(|| "JNI opaque reference handle space exhausted".to_owned())?;
        self.entries.try_reserve(1)
            .map_err(|_| "JNI opaque reference table allocation failed".to_owned())?;
        if kind == GuestReferenceKind::Local {
            let frame = self.local_frames.last_mut()
                .ok_or_else(|| "JNI local-reference frame stack is empty".to_owned())?;
            frame.try_reserve(1)
                .map_err(|_| "JNI local-reference frame allocation failed".to_owned())?;
            frame.push(handle);
        }
        self.entries.insert(handle, GuestReference { object_id, kind });
        self.next_handle = next_handle;
        Ok(handle)
    }

    pub fn new_local(&mut self, object_id: u32) -> Result<u64, String> {
        self.allocate(object_id, GuestReferenceKind::Local)
    }

    pub fn new_global(&mut self, object_id: u32) -> Result<u64, String> {
        self.allocate(object_id, GuestReferenceKind::Global)
    }

    pub fn new_weak_global(&mut self, object_id: u32) -> Result<u64, String> {
        self.allocate(object_id, GuestReferenceKind::WeakGlobal)
    }

    pub fn resolve(&self, handle: u64) -> Result<Option<u32>, String> {
        if handle == 0 { return Ok(None); }
        self.entries.get(&handle)
            .map(|entry| if entry.object_id == 0 { None } else { Some(entry.object_id) })
            .ok_or_else(|| format!("JNI opaque reference handle {handle} is invalid"))
    }

    pub fn is_same_object(&self, left: u64, right: u64) -> Result<bool, String> {
        Ok(self.resolve(left)? == self.resolve(right)?)
    }

    pub fn delete_local(&mut self, handle: u64) -> Result<(), String> {
        if handle == 0 { return Ok(()); }
        let entry = self.entries.get(&handle)
            .ok_or_else(|| format!("JNI local reference {handle} is invalid"))?;
        if entry.kind != GuestReferenceKind::Local {
            return Err(format!("JNI reference {handle} is not local"));
        }
        self.entries.remove(&handle);
        if let Some(frame) = self.local_frames.iter_mut().rev().find(|frame| frame.contains(&handle)) {
            frame.retain(|candidate| *candidate != handle);
        }
        Ok(())
    }

    pub fn delete_global(&mut self, handle: u64) -> Result<(), String> {
        self.delete_non_local(handle, GuestReferenceKind::Global)
    }

    pub fn delete_weak_global(&mut self, handle: u64) -> Result<(), String> {
        self.delete_non_local(handle, GuestReferenceKind::WeakGlobal)
    }

    fn delete_non_local(&mut self, handle: u64, expected: GuestReferenceKind) -> Result<(), String> {
        if handle == 0 { return Ok(()); }
        let entry = self.entries.get(&handle)
            .ok_or_else(|| format!("JNI reference {handle} is invalid"))?;
        if entry.kind != expected {
            return Err(format!("JNI reference {handle} has the wrong lifetime kind"));
        }
        self.entries.remove(&handle);
        Ok(())
    }

    pub fn push_local_frame(&mut self, capacity: usize) -> Result<(), String> {
        let mut frame = Vec::new();
        frame.try_reserve(capacity)
            .map_err(|_| "JNI guest local-frame allocation failed".to_owned())?;
        self.local_frames.try_reserve(1)
            .map_err(|_| "JNI guest frame stack allocation failed".to_owned())?;
        self.local_frames.push(frame);
        Ok(())
    }

    pub fn pop_local_frame(&mut self, result: u64) -> Result<u64, String> {
        if self.local_frames.len() <= 1 {
            return Err("JNI guest PopLocalFrame cannot pop the root frame".to_owned());
        }
        let result_object = self.resolve(result)?;
        // Reserve the destination frame and entry slot before dropping the old
        // frame, so allocation failure cannot destroy a valid result reference.
        if result_object.is_some() {
            let parent_index = self.local_frames.len() - 2;
            self.local_frames[parent_index].try_reserve(1)
                .map_err(|_| "JNI parent local-frame allocation failed".to_owned())?;
            self.entries.try_reserve(1)
                .map_err(|_| "JNI result reference allocation failed".to_owned())?;
            self.next_handle.checked_add(1)
                .ok_or_else(|| "JNI opaque reference handle space exhausted".to_owned())?;
        }
        let frame = self.local_frames.pop().expect("frame count checked");
        for handle in frame { self.entries.remove(&handle); }
        match result_object {
            Some(object_id) => self.new_local(object_id),
            None => Ok(0),
        }
    }

    /// Clear weak referents reclaimed by GC while keeping their JNI handles valid.
    /// A cleared weak reference resolves as NULL and can still be deleted normally.
    pub fn prune_collected_weak_refs(&mut self, heap: &ManagedHeap) -> usize {
        let mut cleared = 0;
        for entry in self.entries.values_mut() {
            if entry.kind == GuestReferenceKind::WeakGlobal
                && entry.object_id != 0
                && !heap.contains(entry.object_id)
            {
                entry.object_id = 0;
                cleared += 1;
            }
        }
        cleared
    }

    pub fn strong_roots(&self, heap: &ManagedHeap) -> Vec<u32> {
        self.entries.values().filter_map(|entry| {
            (entry.kind != GuestReferenceKind::WeakGlobal && heap.contains(entry.object_id))
                .then_some(entry.object_id)
        }).collect()
    }

    pub fn local_frame_depth(&self) -> usize { self.local_frames.len() }
    pub fn live_reference_count(&self) -> usize { self.entries.len() }
}


/// Stable slot numbers from the JNI 1.x native interface prefix. These are
/// ABI indices, not callable implementations; a slot is usable only after a
/// real guest callback address has been installed by the runtime.
pub mod jni_abi_slots {
    pub const RESERVED0: usize = 0;
    pub const RESERVED1: usize = 1;
    pub const RESERVED2: usize = 2;
    pub const RESERVED3: usize = 3;
    pub const GET_VERSION: usize = 4;
    pub const DEFINE_CLASS: usize = 5;
    pub const FIND_CLASS: usize = 6;
    pub const FROM_REFLECTED_METHOD: usize = 7;
    pub const FROM_REFLECTED_FIELD: usize = 8;
    pub const TO_REFLECTED_METHOD: usize = 9;
    pub const GET_SUPERCLASS: usize = 10;
    pub const IS_ASSIGNABLE_FROM: usize = 11;
    pub const TO_REFLECTED_FIELD: usize = 12;
    pub const THROW: usize = 13;
    pub const THROW_NEW: usize = 14;
    pub const EXCEPTION_OCCURRED: usize = 15;
    pub const EXCEPTION_DESCRIBE: usize = 16;
    pub const EXCEPTION_CLEAR: usize = 17;
    pub const FATAL_ERROR: usize = 18;
    pub const PUSH_LOCAL_FRAME: usize = 19;
    pub const POP_LOCAL_FRAME: usize = 20;
    pub const NEW_GLOBAL_REF: usize = 21;
    pub const DELETE_GLOBAL_REF: usize = 22;
    pub const DELETE_LOCAL_REF: usize = 23;
    pub const IS_SAME_OBJECT: usize = 24;
    pub const NEW_LOCAL_REF: usize = 25;
    pub const ENSURE_LOCAL_CAPACITY: usize = 26;
}

pub mod java_vm_abi_slots {
    pub const DESTROY_JAVA_VM: usize = 3;
    pub const ATTACH_CURRENT_THREAD: usize = 4;
    pub const DETACH_CURRENT_THREAD: usize = 5;
    pub const GET_ENV: usize = 6;
    pub const ATTACH_CURRENT_THREAD_AS_DAEMON: usize = 7;
}

pub const JNI_NATIVE_INTERFACE_MIN_SLOTS: usize = 27;
pub const JAVA_VM_INVOCATION_INTERFACE_MIN_SLOTS: usize = 8;
pub const JNI_ABI_MAX_SLOTS: usize = 4096;

/// Guest-address function table storage for the JNI C ABI. A JNIEnv* points to
/// an environment cell containing the address of this table; it does not point
/// directly at the first function pointer. The table stores guest code
/// addresses only—never Rust closures or host function pointers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JniAbiFunctionTable {
    entries: Vec<u64>,
}

impl JniAbiFunctionTable {
    pub fn new(slot_count: usize) -> Result<Self, String> {
        if slot_count == 0 || slot_count > JNI_ABI_MAX_SLOTS {
            return Err(format!("invalid JNI ABI function-table size: {slot_count}"));
        }
        let mut entries = Vec::new();
        entries.try_reserve_exact(slot_count)
            .map_err(|_| "JNI ABI function-table allocation failed".to_owned())?;
        entries.resize(slot_count, 0);
        Ok(Self { entries })
    }

    pub fn native_interface() -> Result<Self, String> {
        Self::new(JNI_NATIVE_INTERFACE_MIN_SLOTS)
    }

    pub fn java_vm_invocation_interface() -> Result<Self, String> {
        Self::new(JAVA_VM_INVOCATION_INTERFACE_MIN_SLOTS)
    }

    pub fn slot_count(&self) -> usize { self.entries.len() }

    pub fn install(&mut self, slot: usize, guest_function_address: u64) -> Result<(), String> {
        if slot >= self.entries.len() {
            return Err(format!("JNI ABI slot {slot} is outside the allocated table"));
        }
        if guest_function_address == 0 || guest_function_address & 3 != 0 {
            return Err("JNI ABI callback must be a non-null, 4-byte-aligned guest address".into());
        }
        self.entries[slot] = guest_function_address;
        Ok(())
    }

    pub fn address(&self, slot: usize) -> Option<u64> {
        self.entries.get(slot).copied().filter(|address| *address != 0)
    }

    pub fn require_slots(&self, required: &[usize]) -> Result<(), String> {
        for slot in required {
            match self.entries.get(*slot) {
                Some(address) if *address != 0 => {}
                Some(_) => return Err(format!("required JNI ABI slot {slot} has no callback")),
                None => return Err(format!("required JNI ABI slot {slot} is outside the table")),
            }
        }
        Ok(())
    }

    /// Serialize as the little-endian 64-bit pointer array expected by AArch64.
    /// Zero entries remain visibly unsupported; callers must not advertise
    /// them as implemented callbacks.
    pub fn encode_le(&self) -> Result<Vec<u8>, String> {
        let byte_count = self.entries.len().checked_mul(8)
            .ok_or_else(|| "JNI ABI table byte length overflow".to_owned())?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(byte_count)
            .map_err(|_| "JNI ABI table serialization allocation failed".to_owned())?;
        for address in &self.entries {
            bytes.extend_from_slice(&address.to_le_bytes());
        }
        Ok(bytes)
    }

    /// A C JNIEnv*/JavaVM* is a pointer to a one-word environment cell whose
    /// contents point to the function table.
    pub fn encode_environment_cell(table_guest_address: u64) -> Result<[u8; 8], String> {
        if table_guest_address == 0 || table_guest_address & 7 != 0 {
            return Err("JNI ABI table address must be non-null and 8-byte aligned".into());
        }
        Ok(table_guest_address.to_le_bytes())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NativeMethodKey {
    pub class_descriptor: String,
    pub name: String,
    pub prototype: String,
}

/// JNI native interface environment providing memory and object operations to native code.
pub struct JniEnv<'a> {
    pub heap: &'a mut ManagedHeap,
    pub local_refs: Vec<u32>,
    /// Strong JNI global references, retained independently of local frames.
    pub global_refs: Vec<u32>,
    /// Opaque guest jobject tokens, separate from internal heap object IDs.
    pub guest_references: JniReferenceTable,
    pub local_frames: Vec<usize>,
    /// Android package identity supplied by the app/package bootstrap layer.
    package_name: Option<String>,
    /// Manifest-backed metadata exposed through the guest PackageManager bridge.
    package_info: Option<PackageInfo>,
}

impl<'a> JniEnv<'a> {
    pub fn new(heap: &'a mut ManagedHeap) -> Self {
        Self {
            heap,
            local_refs: Vec::new(),
            global_refs: Vec::new(),
            guest_references: JniReferenceTable::new(),
            local_frames: Vec::new(),
            package_name: None,
            package_info: None,
        }
    }

    /// Create a JNI environment using package identity from parsed AndroidManifest.xml metadata.
    /// Fails closed when the manifest has no package attribute or contains an invalid value.
    pub fn from_manifest(
        heap: &'a mut ManagedHeap,
        manifest: &ManifestMetadata,
    ) -> Result<Self, String> {
        let package_name = manifest.package_name.as_deref()
            .ok_or("Android manifest is missing its package identity")?;
        let package_info = PackageInfo::from_manifest(manifest)?;
        let mut env = Self::new(heap);
        env.set_package_name(package_name)?;
        env.set_package_info(package_info)?;
        Ok(env)
    }

    /// Configure the package identity exposed by Android Context bridges.
    pub fn set_package_name(&mut self, package_name: impl Into<String>) -> Result<(), String> {
        let package_name = package_name.into();
        if package_name.is_empty()
            || package_name.split('.').any(|part| part.is_empty()
                || !part.chars().enumerate().all(|(index, ch)| {
                    if index == 0 { ch == '_' || ch.is_ascii_alphabetic() }
                    else { ch == '_' || ch.is_ascii_alphanumeric() }
                }))
        {
            return Err(format!("invalid Android package name: {package_name}"));
        }
        if self.package_info.as_ref().is_some_and(|info| info.package_name != package_name) {
            return Err("PackageInfo identity does not match the configured JNI package".to_owned());
        }
        self.package_name = Some(package_name);
        Ok(())
    }

    /// Attach trusted, manifest-derived PackageInfo metadata to this app's JNI environment.
    /// Metadata must belong to the already configured package identity.
    pub fn set_package_info(&mut self, package_info: PackageInfo) -> Result<(), String> {
        let package_name = self.package_name.as_deref()
            .ok_or("PackageInfo cannot be attached before app package identity is configured")?;
        if package_info.package_name != package_name {
            return Err("PackageInfo package identity does not match the configured JNI package".to_owned());
        }
        self.package_info = Some(package_info);
        Ok(())
    }

    pub fn push_local_frame(&mut self, _capacity: usize) {
        self.local_frames.push(self.local_refs.len());
    }

    pub fn pop_local_frame(&mut self) {
        if let Some(prev_len) = self.local_frames.pop() {
            self.local_refs.truncate(prev_len);
        }
    }

    /// Push a JNI local-reference frame while reserving capacity up front.
    pub fn try_push_local_frame(&mut self, capacity: usize) -> Result<(), String> {
        self.local_refs.try_reserve(capacity)
            .map_err(|_| "JNI local-reference frame allocation failed".to_owned())?;
        self.local_frames.push(self.local_refs.len());
        Ok(())
    }

    /// Add another local reference to an existing managed object.
    pub fn new_local_ref(&mut self, object_id: u32) -> Result<u32, String> {
        // JNI NewLocalRef(NULL) is defined to return NULL.
        if object_id == 0 {
            return Ok(0);
        }
        if !self.heap.contains(object_id) {
            return Err(format!("JNI NewLocalRef received invalid object handle {object_id}"));
        }
        self.local_refs.try_reserve(1)
            .map_err(|_| "JNI local-reference allocation failed".to_owned())?;
        self.local_refs.push(object_id);
        Ok(object_id)
    }

    /// Delete one matching local-reference entry without freeing the object.
    pub fn delete_local_ref(&mut self, object_id: u32) -> Result<(), String> {
        if object_id == 0 { return Ok(()); }
        let Some(index) = self.local_refs.iter().rposition(|&id| id == object_id) else {
            return Err(format!("JNI DeleteLocalRef received unknown local reference {object_id}"));
        };
        self.local_refs.remove(index);
        Ok(())
    }

    /// Return the handles that must be treated as JNI local GC roots.
    pub fn local_reference_roots(&self) -> Vec<u32> {
        self.local_refs.iter().copied().filter(|&id| id != 0 && self.heap.contains(id)).collect()
    }

    /// Create a strong global reference that survives local-frame pops.
    pub fn new_global_ref(&mut self, object_id: u32) -> Result<u32, String> {
        if object_id == 0 {
            return Ok(0);
        }
        if !self.heap.contains(object_id) {
            return Err(format!("JNI NewGlobalRef received invalid object handle {object_id}"));
        }
        self.global_refs.try_reserve(1)
            .map_err(|_| "JNI global-reference allocation failed".to_owned())?;
        self.global_refs.push(object_id);
        Ok(object_id)
    }

    /// Delete one strong global reference without freeing the managed object.
    pub fn delete_global_ref(&mut self, object_id: u32) -> Result<(), String> {
        if object_id == 0 {
            return Ok(());
        }
        let Some(index) = self.global_refs.iter().rposition(|&id| id == object_id) else {
            return Err(format!("JNI DeleteGlobalRef received unknown global reference {object_id}"));
        };
        self.global_refs.remove(index);
        Ok(())
    }

    /// Snapshot strong global roots for the managed heap collector.
    pub fn global_reference_roots(&self) -> Vec<u32> {
        self.global_refs.iter().copied().filter(|&id| id != 0 && self.heap.contains(id)).collect()
    }

    /// Snapshot both local and global strong JNI roots for a GC cycle.
    pub fn strong_reference_roots(&self) -> Vec<u32> {
        let mut roots = self.local_reference_roots();
        roots.extend(self.global_reference_roots());
        // A managed object may be held by both a local and a global reference.
        // The collector needs the object once, not one root entry per JNI handle.
        roots.sort_unstable();
        roots.dedup();
        roots
    }

    /// Create an opaque guest jobject token for an internal managed object.
    pub fn new_guest_local_ref(&mut self, object_id: u32) -> Result<u64, String> {
        if object_id != 0 && !self.heap.contains(object_id) {
            return Err(format!("JNI guest local reference received invalid object {object_id}"));
        }
        self.guest_references.new_local(object_id)
    }

    pub fn new_guest_global_ref(&mut self, object_id: u32) -> Result<u64, String> {
        if object_id != 0 && !self.heap.contains(object_id) {
            return Err(format!("JNI guest global reference received invalid object {object_id}"));
        }
        self.guest_references.new_global(object_id)
    }

    pub fn new_guest_weak_global_ref(&mut self, object_id: u32) -> Result<u64, String> {
        if object_id != 0 && !self.heap.contains(object_id) {
            return Err(format!("JNI guest weak reference received invalid object {object_id}"));
        }
        self.guest_references.new_weak_global(object_id)
    }

    /// Resolve a guest-visible opaque jobject token to an internal heap handle.
    pub fn resolve_guest_ref(&self, guest_handle: u64) -> Result<Option<u32>, String> {
        let object_id = self.guest_references.resolve(guest_handle)?;
        if let Some(id) = object_id {
            if !self.heap.contains(id) {
                // A cleared weak global behaves exactly like NULL. Strong
                // references to reclaimed objects indicate a broken root/lifetime
                // invariant and must remain an explicit error.
                let is_weak = self.guest_references.entries
                    .get(&guest_handle)
                    .is_some_and(|entry| entry.kind == GuestReferenceKind::WeakGlobal);
                if is_weak {
                    return Ok(None);
                }
                return Err(format!("JNI guest reference {guest_handle} points to a collected object"));
            }
        }
        Ok(object_id)
    }

    pub fn new_guest_local_ref_from_handle(&mut self, guest_handle: u64) -> Result<u64, String> {
        let object_id = self.resolve_guest_ref(guest_handle)?.unwrap_or(0);
        self.new_guest_local_ref(object_id)
    }

    pub fn new_guest_global_ref_from_handle(&mut self, guest_handle: u64) -> Result<u64, String> {
        let object_id = self.resolve_guest_ref(guest_handle)?.unwrap_or(0);
        self.new_guest_global_ref(object_id)
    }

    pub fn new_guest_weak_global_ref_from_handle(&mut self, guest_handle: u64) -> Result<u64, String> {
        let object_id = self.resolve_guest_ref(guest_handle)?.unwrap_or(0);
        self.new_guest_weak_global_ref(object_id)
    }

    pub fn delete_guest_local_ref(&mut self, guest_handle: u64) -> Result<(), String> {
        self.guest_references.delete_local(guest_handle)
    }

    pub fn delete_guest_global_ref(&mut self, guest_handle: u64) -> Result<(), String> {
        self.guest_references.delete_global(guest_handle)
    }

    pub fn delete_guest_weak_global_ref(&mut self, guest_handle: u64) -> Result<(), String> {
        self.guest_references.delete_weak_global(guest_handle)
    }

    pub fn guest_refs_are_same(&self, left: u64, right: u64) -> Result<bool, String> {
        // A stale weak reference behaves as NULL once its referent has been collected,
        // but an unknown opaque token remains an error rather than silently becoming NULL.
        let resolve_live = |handle| -> Result<Option<u32>, String> {
            let object = self.guest_references.resolve(handle)?;
            Ok(object.filter(|id| self.heap.contains(*id)))
        };
        Ok(resolve_live(left)? == resolve_live(right)?)
    }

    /// Snapshot roots from both the legacy internal API and opaque guest handles.
    pub fn all_strong_reference_roots(&self) -> Vec<u32> {
        let mut roots = self.strong_reference_roots();
        roots.extend(self.guest_references.strong_roots(self.heap));
        roots.sort_unstable();
        roots.dedup();
        roots
    }

    /// Run a managed-heap collection with every live JNI strong reference
    /// included automatically. Caller-owned VM/register/stack roots are passed
    /// separately; weak JNI references are cleared after the sweep.
    pub fn collect_garbage(&mut self, additional_roots: &[u32]) -> GcReport {
        let mut roots = additional_roots.to_vec();
        roots.extend(self.all_strong_reference_roots());
        roots.sort_unstable();
        roots.dedup();

        let report = self.heap.collect_garbage(&roots);
        self.guest_references.prune_collected_weak_refs(self.heap);
        report
    }

    /// Pop one guest local frame, preserving its result as a fresh parent-frame handle.
    pub fn pop_guest_local_frame(&mut self, result: u64) -> Result<u64, String> {
        self.guest_references.pop_local_frame(result)
    }

    /// Pop the current frame and optionally preserve one result reference in its parent.
    pub fn pop_local_frame_with_result(&mut self, result: Option<u32>) -> Result<Option<u32>, String> {
        // Validate and reserve before changing either stack so failures are atomic.
        let Some(previous_len) = self.local_frames.last().copied() else {
            return Err("JNI PopLocalFrame called without a pushed local frame".into());
        };
        let preserved = match result {
            Some(0) | None => None,
            Some(object_id) => {
                if !self.heap.contains(object_id) {
                    return Err(format!("JNI PopLocalFrame received invalid result handle {object_id}"));
                }
                self.local_refs.try_reserve(1)
                    .map_err(|_| "JNI result local-reference allocation failed".to_owned())?;
                Some(object_id)
            }
        };
        self.local_frames.pop();
        self.local_refs.truncate(previous_len);
        if let Some(object_id) = preserved {
            self.local_refs.push(object_id);
            Ok(Some(object_id))
        } else {
            Ok(None)
        }
    }

    pub fn new_string_utf(&mut self, text: &str) -> Result<u32, String> {
        self.local_refs.try_reserve(1)
            .map_err(|_| "JNI string local-reference allocation failed".to_owned())?;
        let id = self.heap.allocate_string(text).map_err(|e| format!("{:?}", e))?;
        self.local_refs.push(id);
        Ok(id)
    }

    pub fn get_string_utf(&self, string_id: u32) -> Result<&str, String> {
        self.heap.get_string(string_id).map_err(|e| format!("{:?}", e))
    }

    pub fn array_length(&self, array_id: u32) -> Result<usize, String> {
        self.heap.array_length(array_id).map_err(|e| format!("{:?}", e))
    }

    pub fn new_int_array(&mut self, length: i32) -> Result<u32, String> {
        self.local_refs.try_reserve(1)
            .map_err(|_| "JNI array local-reference allocation failed".to_owned())?;
        let id = self.heap.allocate_array("[I", length).map_err(|e| format!("{:?}", e))?;
        self.local_refs.push(id);
        Ok(id)
    }

    pub fn get_int_array_elements(&self, array_id: u32) -> Result<Vec<i32>, String> {
        let len = self.heap.array_length(array_id).map_err(|e| format!("{:?}", e))?;
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            let val = self.heap.get_array_element(array_id, i as i32).map_err(|e| format!("{:?}", e))?;
            out.push(val.as_int());
        }
        Ok(out)
    }

    pub fn new_byte_array(&mut self, length: i32) -> Result<u32, String> {
        self.local_refs.try_reserve(1)
            .map_err(|_| "JNI array local-reference allocation failed".to_owned())?;
        let id = self.heap.allocate_array("[B", length).map_err(|e| format!("{:?}", e))?;
        self.local_refs.push(id);
        Ok(id)
    }

    pub fn get_byte_array_elements(&self, array_id: u32) -> Result<Vec<u8>, String> {
        self.heap.get_byte_array(array_id).map_err(|e| format!("{:?}", e))
    }

    pub fn set_byte_array_region(&mut self, array_id: u32, start: i32, bytes: &[u8]) -> Result<(), String> {
        for (i, &b) in bytes.iter().enumerate() {
            self.heap.set_array_element(array_id, start + i as i32, Value::Int(b as i8 as i32))
                .map_err(|e| format!("{:?}", e))?;
        }
        Ok(())
    }

    pub fn get_object_field(&self, obj_id: u32, field_name: &str) -> Result<Value, String> {
        self.heap.get_instance_field(obj_id, field_name).map_err(|e| format!("{:?}", e))
    }

    pub fn set_object_field(&mut self, obj_id: u32, field_name: &str, val: Value) -> Result<(), String> {
        self.heap.set_instance_field(obj_id, field_name, val).map_err(|e| format!("{:?}", e))
    }

    /// Materialize the supported Android PackageInfo fields as guest-managed objects.
    /// Every reference is stored in the managed object graph so GC can trace it from
    /// the returned PackageInfo instance.
    fn materialize_package_info(&mut self, info: &PackageInfo) -> Result<u32, String> {
        let package_info_id = self.heap.allocate_instance("Landroid/content/pm/PackageInfo;")
            .map_err(|error| format!("PackageInfo allocation failed: {:?}", error))?;
        let package_name = self.new_string_utf(&info.package_name)?;
        let version_name = self.new_string_utf(&info.version_name)?;
        self.set_object_field(package_info_id, "packageName", Value::Object(package_name))?;
        self.set_object_field(package_info_id, "versionName", Value::Object(version_name))?;
        self.set_object_field(package_info_id, "versionCode", Value::Int(info.version_code as i32))?;
        self.set_object_field(package_info_id, "longVersionCode", Value::Long(info.version_code as i64))?;

        let permissions_len = i32::try_from(info.permissions.len())
            .map_err(|_| "PackageInfo permissions array exceeds guest limits".to_owned())?;
        let permissions_id = self.heap.allocate_array("[Ljava/lang/String;", permissions_len)
            .map_err(|error| format!("PackageInfo permissions allocation failed: {:?}", error))?;
        for (index, permission) in info.permissions.iter().enumerate() {
            let permission_id = self.new_string_utf(permission)?;
            self.heap.set_array_element(permissions_id, index as i32, Value::Object(permission_id))
                .map_err(|error| format!("PackageInfo permission assignment failed: {:?}", error))?;
        }
        self.set_object_field(package_info_id, "requestedPermissions", Value::Object(permissions_id))?;

        let activities_len = i32::try_from(info.activities.len())
            .map_err(|_| "PackageInfo activities array exceeds guest limits".to_owned())?;
        let activities_id = self.heap.allocate_array("[Landroid/content/pm/ActivityInfo;", activities_len)
            .map_err(|error| format!("PackageInfo activities allocation failed: {:?}", error))?;
        for (index, activity) in info.activities.iter().enumerate() {
            let activity_id = self.heap.allocate_instance("Landroid/content/pm/ActivityInfo;")
                .map_err(|error| format!("ActivityInfo allocation failed: {:?}", error))?;
            let name_id = self.new_string_utf(&activity.name)?;
            let owner_id = self.new_string_utf(&info.package_name)?;
            self.set_object_field(activity_id, "name", Value::Object(name_id))?;
            self.set_object_field(activity_id, "packageName", Value::Object(owner_id))?;
            self.set_object_field(activity_id, "exported", Value::Int(if activity.exported { 1 } else { 0 }))?;
            self.set_object_field(activity_id, "screenOrientation", Value::Int(activity.screen_orientation))?;
            self.heap.set_array_element(activities_id, index as i32, Value::Object(activity_id))
                .map_err(|error| format!("ActivityInfo array assignment failed: {:?}", error))?;
        }
        self.set_object_field(package_info_id, "activities", Value::Object(activities_id))?;

        let services_len = i32::try_from(info.services.len())
            .map_err(|_| "PackageInfo services array exceeds guest limits".to_owned())?;
        let services_id = self.heap.allocate_array("[Landroid/content/pm/ServiceInfo;", services_len)
            .map_err(|error| format!("PackageInfo services allocation failed: {:?}", error))?;
        for (index, service) in info.services.iter().enumerate() {
            let service_id = self.heap.allocate_instance("Landroid/content/pm/ServiceInfo;")
                .map_err(|error| format!("ServiceInfo allocation failed: {:?}", error))?;
            let name_id = self.new_string_utf(&service.name)?;
            let owner_id = self.new_string_utf(&info.package_name)?;
            self.set_object_field(service_id, "name", Value::Object(name_id))?;
            self.set_object_field(service_id, "packageName", Value::Object(owner_id))?;
            self.set_object_field(service_id, "exported", Value::Int(if service.exported { 1 } else { 0 }))?;
            let permission_id = match service.permission.as_deref() {
                Some(permission) => Value::Object(self.new_string_utf(permission)?),
                None => Value::Null,
            };
            self.set_object_field(service_id, "permission", permission_id)?;
            self.heap.set_array_element(services_id, index as i32, Value::Object(service_id))
                .map_err(|error| format!("ServiceInfo array assignment failed: {:?}", error))?;
        }
        self.set_object_field(package_info_id, "services", Value::Object(services_id))?;

        let application_id = self.heap.allocate_instance("Landroid/content/pm/ApplicationInfo;")
            .map_err(|error| format!("ApplicationInfo allocation failed: {:?}", error))?;
        let app_package_id = self.new_string_utf(&info.package_name)?;
        self.set_object_field(application_id, "packageName", Value::Object(app_package_id))?;
        self.set_object_field(application_id, "targetSdkVersion", Value::Int(info.target_sdk as i32))?;
        self.set_object_field(application_id, "minSdkVersion", Value::Int(info.min_sdk as i32))?;
        let class_name = match info.application_class.as_deref() {
            Some(name) => Value::Object(self.new_string_utf(name)?),
            None => Value::Null,
        };
        self.set_object_field(application_id, "className", class_name)?;
        self.set_object_field(package_info_id, "applicationInfo", Value::Object(application_id))?;
        Ok(package_info_id)
    }
}

/// JNI native method registry for binding native library symbols to DEX method declarations.
#[derive(Default, Clone)]
pub struct JniNativeRegistry {
    methods: HashMap<NativeMethodKey, NativeHandler>,
    mangled_symbols: HashMap<String, NativeHandler>,
}

impl JniNativeRegistry {
    pub fn new() -> Self {
        let mut reg = Self::default();
        reg.register_builtins();
        reg
    }

    pub fn register<F>(
        &mut self,
        class_descriptor: &str,
        name: &str,
        prototype: &str,
        handler: F,
    )
    where
        F: for<'env, 'heap> Fn(&'env mut JniEnv<'heap>, &[Value]) -> Result<Option<Value>, String>
            + Send
            + Sync
            + 'static,
    {
        self.methods.insert(
            NativeMethodKey {
                class_descriptor: class_descriptor.to_owned(),
                name: name.to_owned(),
                prototype: prototype.to_owned(),
            },
            Arc::new(handler),
        );
    }

    /// Registers a native function under its C-mangled symbol name (e.g., `Java_com_example_App_init`).
    pub fn register_symbol<F>(&mut self, mangled_name: &str, handler: F)
    where
        F: for<'env, 'heap> Fn(&'env mut JniEnv<'heap>, &[Value]) -> Result<Option<Value>, String>
            + Send
            + Sync
            + 'static,
    {
        self.mangled_symbols.insert(mangled_name.to_owned(), Arc::new(handler));
    }

    /// Removes one exact DEX native binding. A missing binding is not an error.
    pub fn unregister(&mut self, class: &str, name: &str, prototype: &str) -> bool {
        self.methods.remove(&NativeMethodKey {
            class_descriptor: class.to_owned(),
            name: name.to_owned(),
            prototype: prototype.to_owned(),
        }).is_some()
    }

    /// Removes a manually registered ELF/JNI symbol binding.
    pub fn unregister_symbol(&mut self, symbol: &str) -> bool {
        self.mangled_symbols.remove(symbol).is_some()
    }

    pub fn exact_binding_count(&self) -> usize { self.methods.len() }
    pub fn symbol_binding_count(&self) -> usize { self.mangled_symbols.len() }

    pub fn find(&self, class: &str, name: &str, prototype: &str) -> Option<&NativeHandler> {
        let key = NativeMethodKey {
            class_descriptor: class.to_owned(),
            name: name.to_owned(),
            prototype: prototype.to_owned(),
        };
        if let Some(handler) = self.methods.get(&key) {
            return Some(handler);
        }

        // JNI specifies long (overload-disambiguating) names before short names.
        // This prevents one overload's short symbol from shadowing another
        // overload's signature-specific export.
        if let Ok(long_name) = jni_long_symbol(class, name, prototype) {
            if let Some(handler) = self.mangled_symbols.get(&long_name) {
                return Some(handler);
            }
        }
        let short_name = jni_short_symbol(class, name).ok()?;
        self.mangled_symbols.get(&short_name)
    }

    /// Resolve a framework bridge by exact method name/prototype when the
    /// framework superclass is absent from the loaded app hierarchy.
    /// Only a unique Android/Java framework match is accepted.
    pub fn find_unique_framework_signature(&self, name: &str, prototype: &str) -> Option<&NativeHandler> {
        let mut matched: Option<&NativeHandler> = None;
        for (key, handler) in &self.methods {
            let framework_owner = key.class_descriptor.starts_with("Landroid/")
                || key.class_descriptor.starts_with("Ljava/")
                || key.class_descriptor.starts_with("Ljavax/")
                || key.class_descriptor.starts_with("Ldalvik/");
            if framework_owner && key.name == name && key.prototype == prototype {
                if matched.is_some() {
                    return None;
                }
                matched = Some(handler);
            }
        }
        matched
    }

    fn register_builtins(&mut self) {
        // Activity.requestWindowFeature(int) is inherited by Unity's launcher
        // Activity classes. Keep the requested feature mask on the guest Activity
        // so this bridge has observable state instead of returning a blind stub.
        self.register(
            "Landroid/app/Activity;",
            "requestWindowFeature",
            "(I)Z",
            |env, args| {
                let activity_id = args.first().and_then(Value::as_object)
                    .filter(|id| *id != 0)
                    .ok_or("Activity.requestWindowFeature receiver is null")?;
                let activity_class = env.heap.get(activity_id)
                    .map_err(|error| format!("Activity.requestWindowFeature receiver lookup failed: {error:?}"))?
                    .class_descriptor();
                if !activity_class.starts_with('L') || !activity_class.ends_with(';') {
                    return Err(format!("Activity.requestWindowFeature received invalid receiver class {activity_class}"));
                }
                let feature_id = args.get(1).map(Value::as_int)
                    .ok_or("Activity.requestWindowFeature featureId is missing")?;
                if !(0..32).contains(&feature_id) {
                    return Ok(Some(Value::Int(0)));
                }
                let current = env.get_object_field(activity_id, "__stride_window_feature_mask")?.as_int();
                let updated = current | (1i32.wrapping_shl(feature_id as u32));
                env.set_object_field(activity_id, "__stride_window_feature_mask", Value::Int(updated))?;
                Ok(Some(Value::Int(1)))
            },
        );

        // java.lang.System.currentTimeMillis()J
        self.register(
            "Ljava/lang/System;",
            "currentTimeMillis",
            "()J",
            |_env, _args| {
                let ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                Ok(Some(Value::Long(ms)))
            },
        );

        // java.lang.System.nanoTime()J
        self.register(
            "Ljava/lang/System;",
            "nanoTime",
            "()J",
            |_env, _args| {
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as i64)
                    .unwrap_or(0);
                Ok(Some(Value::Long(nanos)))
            },
        );

        // java.lang.System.arraycopy(Ljava/lang/Object;ILjava/lang/Object;II)V
        self.register(
            "Ljava/lang/System;",
            "arraycopy",
            "(Ljava/lang/Object;ILjava/lang/Object;II)V",
            |env, args| {
                if args.len() < 5 {
                    return Err("arraycopy requires 5 arguments".into());
                }
                let src_id = args[0].as_object().ok_or("null src array")?;
                let src_pos = args[1].as_int();
                let dst_id = args[2].as_object().ok_or("null dst array")?;
                let dst_pos = args[3].as_int();
                let length = args[4].as_int();

                env.heap.array_copy(src_id, src_pos, dst_id, dst_pos, length)
                    .map_err(|e| format!("{:?}", e))?;
                Ok(None)
            },
        );

        // java.lang.reflect.Array: allocate real managed arrays from a Class mirror.
        self.register(
            "Ljava/lang/reflect/Array;",
            "newInstance",
            "(Ljava/lang/Class;[I)Ljava/lang/Object;",
            |env, args| {
                let class_id = args.first().and_then(Value::as_object)
                    .filter(|id| *id != 0).ok_or("Array.newInstance component Class is null")?;
                let descriptor_id = match env.get_object_field(
                    class_id, "__stride_represented_class_descriptor"
                )? {
                    Value::Object(id) if id != 0 => id,
                    _ => return Err("Array.newInstance received a Class without a represented descriptor".into()),
                };
                let component = env.get_string_utf(descriptor_id)?.to_owned();
                let valid_component = matches!(component.as_str(), "Z" | "B" | "C" | "S" | "I" | "J" | "F" | "D")
                    || (component.starts_with('L') && component.ends_with(';'))
                    || component.starts_with('[');
                if !valid_component {
                    return Err(format!("Array.newInstance received invalid component descriptor {}", component));
                }
                let dimensions_id = args.get(1).and_then(Value::as_object)
                    .filter(|id| *id != 0).ok_or("Array.newInstance dimensions are null")?;
                let dimensions = env.get_int_array_elements(dimensions_id)?;
                if dimensions.is_empty() || dimensions.len() > 255 {
                    return Err("Array.newInstance requires between 1 and 255 dimensions".into());
                }
                let mut level_count = 1usize;
                let mut total_references = 0usize;
                for dimension in &dimensions {
                    let length = usize::try_from(*dimension)
                        .map_err(|_| format!("Array.newInstance received negative dimension {}", dimension))?;
                    level_count = level_count.checked_mul(length)
                        .ok_or("Array.newInstance dimensions overflow")?;
                    total_references = total_references.checked_add(level_count)
                        .ok_or("Array.newInstance allocation size overflow")?;
                    if total_references > 1_000_000 {
                        return Err("Array.newInstance exceeds the managed array allocation limit".into());
                    }
                }

                fn allocate_dimensions(
                    env: &mut JniEnv<'_>,
                    component: &str,
                    dimensions: &[i32],
                    depth: usize,
                ) -> Result<u32, String> {
                    let remaining = dimensions.len() - depth;
                    let descriptor = format!("{}{}", "[".repeat(remaining), component);
                    let array_id = env.heap.allocate_array(&descriptor, dimensions[depth])
                        .map_err(|error| format!("Array.newInstance allocation failed: {error:?}"))?;
                    if depth + 1 < dimensions.len() {
                        for index in 0..dimensions[depth] {
                            let child = allocate_dimensions(env, component, dimensions, depth + 1)?;
                            env.heap.set_array_element(array_id, index, Value::Object(child))
                                .map_err(|error| format!("Array.newInstance child assignment failed: {error:?}"))?;
                        }
                    }
                    Ok(array_id)
                }

                env.local_refs.try_reserve(1)
                    .map_err(|_| "Array.newInstance local-reference allocation failed".to_owned())?;
                let array_id = allocate_dimensions(env, &component, &dimensions, 0)?;
                env.local_refs.push(array_id);
                Ok(Some(Value::Object(array_id)))
            },
        );
        self.register(
            "Ljava/lang/reflect/Array;",
            "getLength",
            "(Ljava/lang/Object;)I",
            |env, args| {
                let array_id = args.first().and_then(Value::as_object)
                    .filter(|id| *id != 0).ok_or("Array.getLength array is null")?;
                let length = env.array_length(array_id)?;
                Ok(Some(Value::Int(i32::try_from(length)
                    .map_err(|_| "Array.getLength result exceeds Java int range")?)))
            },
        );

        // StackTraceElement accessors used by Kotlin's null-parameter diagnostics
        // after Thread.getStackTrace has materialized guest DEX frames.
        self.register("Ljava/lang/StackTraceElement;", "getClassName", "()Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .filter(|id| *id != 0).ok_or("StackTraceElement.getClassName receiver is null")?;
            match env.get_object_field(receiver, "declaringClass")? {
                Value::Object(id) if id != 0 => Ok(Some(Value::Object(id))),
                _ => Err("StackTraceElement has no declaringClass".into()),
            }
        });
        self.register("Ljava/lang/StackTraceElement;", "getMethodName", "()Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .filter(|id| *id != 0).ok_or("StackTraceElement.getMethodName receiver is null")?;
            match env.get_object_field(receiver, "methodName")? {
                Value::Object(id) if id != 0 => Ok(Some(Value::Object(id))),
                _ => Err("StackTraceElement has no methodName".into()),
            }
        });
        self.register("Ljava/lang/StackTraceElement;", "getFileName", "()Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .filter(|id| *id != 0).ok_or("StackTraceElement.getFileName receiver is null")?;
            Ok(Some(env.get_object_field(receiver, "fileName")?))
        });
        self.register("Ljava/lang/StackTraceElement;", "getLineNumber", "()I", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .filter(|id| *id != 0).ok_or("StackTraceElement.getLineNumber receiver is null")?;
            Ok(Some(env.get_object_field(receiver, "lineNumber")?))
        });
        self.register("Ljava/lang/StackTraceElement;", "isNativeMethod", "()Z", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .filter(|id| *id != 0).ok_or("StackTraceElement.isNativeMethod receiver is null")?;
            env.heap.get(receiver).map_err(|error| format!("Invalid StackTraceElement: {:?}", error))?;
            Ok(Some(Value::Int(0)))
        });
        self.register("Ljava/lang/StackTraceElement;", "toString", "()Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .filter(|id| *id != 0).ok_or("StackTraceElement.toString receiver is null")?;
            let class_name = match env.get_object_field(receiver, "declaringClass")? {
                Value::Object(id) if id != 0 => env.get_string_utf(id)?.to_owned(),
                _ => return Err("StackTraceElement has no declaringClass".into()),
            };
            let method_name = match env.get_object_field(receiver, "methodName")? {
                Value::Object(id) if id != 0 => env.get_string_utf(id)?.to_owned(),
                _ => return Err("StackTraceElement has no methodName".into()),
            };
            let file_name = match env.get_object_field(receiver, "fileName")? {
                Value::Object(id) if id != 0 => env.get_string_utf(id)?.to_owned(),
                _ => "Unknown Source".to_owned(),
            };
            let line = env.get_object_field(receiver, "lineNumber")?.as_int();
            let location = if line >= 0 { format!("{}:{}", file_name, line) } else { file_name };
            Ok(Some(Value::Object(env.new_string_utf(&format!("{}.{}({})", class_name, method_name, location))?)))
        });

        // Core java.lang.String operations used by ordinary Activity input handlers.
        self.register("Ljava/lang/String;", "equals", "(Ljava/lang/Object;)Z", |env, args| {
            let Some(receiver) = args.first().and_then(|value| value.as_object()) else {
                return Ok(Some(Value::Int(0)));
            };
            let left = env.get_string_utf(receiver)?.to_owned();
            let right = args.get(1).and_then(|value| value.as_object())
                .and_then(|id| env.get_string_utf(id).ok()).unwrap_or("");
            Ok(Some(Value::Int(if left == right { 1 } else { 0 })))
        });
        self.register("Ljava/lang/String;", "length", "()I", |env, args| {
            let receiver = args.first().and_then(|value| value.as_object()).ok_or("String.length receiver is null")?;
            let text = env.get_string_utf(receiver)?;
            Ok(Some(Value::Int(text.encode_utf16().count() as i32)))
        });
        self.register("Ljava/lang/String;", "isEmpty", "()Z", |env, args| {
            let receiver = args.first().and_then(|value| value.as_object()).ok_or("String.isEmpty receiver is null")?;
            Ok(Some(Value::Int(i32::from(env.get_string_utf(receiver)?.is_empty()))))
        });
        self.register("Ljava/lang/String;", "startsWith", "(Ljava/lang/String;)Z", |env, args| {
            let receiver = args.first().and_then(|value| value.as_object()).ok_or("String.startsWith receiver is null")?;
            let text = env.get_string_utf(receiver)?.to_owned();
            let prefix = args.get(1).and_then(|value| value.as_object())
                .and_then(|id| env.get_string_utf(id).ok()).unwrap_or("");
            Ok(Some(Value::Int(if text.starts_with(prefix) { 1 } else { 0 })))
        });
        self.register("Ljava/lang/String;", "contains", "(Ljava/lang/CharSequence;)Z", |env, args| {
            let receiver = args.first().and_then(|value| value.as_object()).ok_or("String.contains receiver is null")?;
            let text = env.get_string_utf(receiver)?.to_owned();
            let needle = args.get(1).and_then(|value| value.as_object())
                .and_then(|id| env.get_string_utf(id).ok()).unwrap_or("");
            Ok(Some(Value::Int(if text.contains(needle) { 1 } else { 0 })))
        });
        self.register("Ljava/lang/String;", "substring", "(I)Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(|value| value.as_object()).ok_or("String.substring receiver is null")?;
            let text = env.get_string_utf(receiver)?.to_owned();
            let start = args.get(1).map(Value::as_int).unwrap_or(0).max(0) as usize;
            let suffix = text.chars().skip(start).collect::<String>();
            Ok(Some(Value::Object(env.new_string_utf(&suffix)?)))
        });
        self.register("Ljava/lang/String;", "substring", "(II)Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(|value| value.as_object()).ok_or("String.substring receiver is null")?;
            let text = env.get_string_utf(receiver)?.to_owned();
            let chars = text.chars().collect::<Vec<_>>();
            let start = args.get(1).map(Value::as_int).unwrap_or(0).max(0) as usize;
            let end = args.get(2).map(Value::as_int).unwrap_or(chars.len() as i32).max(0) as usize;
            let start = start.min(chars.len());
            let end = end.max(start).min(chars.len());
            let result = chars[start..end].iter().collect::<String>();
            Ok(Some(Value::Object(env.new_string_utf(&result)?)))
        });
        self.register("Ljava/lang/String;", "concat", "(Ljava/lang/String;)Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(|value| value.as_object()).ok_or("String.concat receiver is null")?;
            let left = env.get_string_utf(receiver)?.to_owned();
            let right = args.get(1).and_then(|value| value.as_object())
                .and_then(|id| env.get_string_utf(id).ok()).unwrap_or("").to_owned();
            Ok(Some(Value::Object(env.new_string_utf(&format!("{}{}", left, right))?)))
        });
        self.register("Ljava/lang/String;", "valueOf", "(D)Ljava/lang/String;", |env, args| {
            let value = args.first().map(Value::as_double).unwrap_or(0.0);
            Ok(Some(Value::Object(env.new_string_utf(&value.to_string())?)))
        });
        self.register("Ljava/lang/String;", "valueOf", "(J)Ljava/lang/String;", |env, args| {
            let value = args.first().map(Value::as_long).unwrap_or(0);
            Ok(Some(Value::Object(env.new_string_utf(&value.to_string())?)))
        });
        self.register("Ljava/lang/Double;", "parseDouble", "(Ljava/lang/String;)D", |env, args| {
            let value = args.first().and_then(|value| value.as_object())
                .and_then(|id| env.get_string_utf(id).ok())
                .and_then(|text| text.parse::<f64>().ok()).unwrap_or(0.0);
            Ok(Some(Value::Double(value)))
        });
        self.register("Ljava/lang/Double;", "isNaN", "(D)Z", |_env, args| {
            let value = args.first().map(Value::as_double).unwrap_or(0.0);
            Ok(Some(Value::Int(i32::from(value.is_nan()))))
        });
        self.register("Ljava/lang/Double;", "isInfinite", "(D)Z", |_env, args| {
            let value = args.first().map(Value::as_double).unwrap_or(0.0);
            Ok(Some(Value::Int(i32::from(value.is_infinite()))))
        });

        // Guest Java PackageManager bridge. Only manifest-backed metadata for the
        // currently loaded app is exposed; third-party package enumeration is not implied.
        self.register(
            "Landroid/content/Context;",
            "getPackageManager",
            "()Landroid/content/pm/PackageManager;",
            |env, _args| {
                if env.package_name.is_none() {
                    return Err("Context.getPackageManager called before app package identity was configured".into());
                }
                let manager = env.heap.allocate_instance("Landroid/content/pm/PackageManager;")
                    .map_err(|error| format!("PackageManager allocation failed: {:?}", error))?;
                Ok(Some(Value::Object(manager)))
            },
        );
        let package_info_handler = |env: &mut JniEnv, args: &[Value]| -> Result<Option<Value>, String> {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("PackageManager.getPackageInfo receiver is null")?;
            let receiver_class = env.heap.get(receiver)
                .map_err(|error| format!("PackageManager receiver lookup failed: {:?}", error))?
                .class_descriptor().to_owned();
            if receiver_class != "Landroid/content/pm/PackageManager;" {
                return Err(format!("PackageManager.getPackageInfo received incompatible receiver {receiver_class}"));
            }
            let requested_id = args.get(1).and_then(Value::as_object)
                .ok_or("PackageManager.getPackageInfo packageName is null")?;
            let requested = env.get_string_utf(requested_id)?.to_owned();
            let info = env.package_info.clone()
                .ok_or("PackageManager metadata is unavailable; manifest PackageInfo was not bootstrapped")?;
            if requested != info.package_name {
                return Err(format!("PackageManager.NameNotFoundException: {requested}"));
            }
            let guest_info = env.materialize_package_info(&info)?;
            Ok(Some(Value::Object(guest_info)))
        };
        self.register(
            "Landroid/content/pm/PackageManager;",
            "getPackageInfo",
            "(Ljava/lang/String;I)Landroid/content/pm/PackageInfo;",
            package_info_handler,
        );
        let application_info_handler = |env: &mut JniEnv, args: &[Value]| -> Result<Option<Value>, String> {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("PackageManager.getApplicationInfo receiver is null")?;
            let receiver_class = env.heap.get(receiver)
                .map_err(|error| format!("PackageManager receiver lookup failed: {:?}", error))?
                .class_descriptor().to_owned();
            if receiver_class != "Landroid/content/pm/PackageManager;" {
                return Err(format!("PackageManager.getApplicationInfo received incompatible receiver {receiver_class}"));
            }
            let requested_id = args.get(1).and_then(Value::as_object)
                .ok_or("PackageManager.getApplicationInfo packageName is null")?;
            let requested = env.get_string_utf(requested_id)?.to_owned();
            let info = env.package_info.clone()
                .ok_or("PackageManager metadata is unavailable; manifest PackageInfo was not bootstrapped")?;
            if requested != info.package_name {
                return Err(format!("PackageManager.NameNotFoundException: {requested}"));
            }
            let package_info_id = env.materialize_package_info(&info)?;
            let application_id = env.get_object_field(package_info_id, "applicationInfo")?
                .as_object().ok_or("PackageManager ApplicationInfo materialization returned null")?;
            Ok(Some(Value::Object(application_id)))
        };
        self.register(
            "Landroid/content/pm/PackageManager;",
            "getApplicationInfo",
            "(Ljava/lang/String;I)Landroid/content/pm/ApplicationInfo;",
            application_info_handler,
        );

// Resolve the current app's manifest-declared launcher entry point.
        // A missing launcher is represented by Java null, matching Android's API.
        self.register(
            "Landroid/content/pm/PackageManager;",
            "getLaunchIntentForPackage",
            "(Ljava/lang/String;)Landroid/content/Intent;",
            |env, args| {
                let receiver = args.first().and_then(Value::as_object)
                    .ok_or("PackageManager.getLaunchIntentForPackage receiver is null")?;
                let receiver_class = env.heap.get(receiver)
                    .map_err(|error| format!("PackageManager receiver lookup failed: {:?}", error))?
                    .class_descriptor().to_owned();
                if receiver_class != "Landroid/content/pm/PackageManager;" {
                    return Err(format!("PackageManager.getLaunchIntentForPackage received incompatible receiver {receiver_class}"));
                }
                let requested_id = args.get(1).and_then(Value::as_object)
                    .ok_or("PackageManager.getLaunchIntentForPackage packageName is null")?;
                let requested = env.get_string_utf(requested_id)?.to_owned();
                let info = env.package_info.clone()
                    .ok_or("PackageManager metadata is unavailable; manifest PackageInfo was not bootstrapped")?;
                if requested != info.package_name {
                    return Err(format!("PackageManager.NameNotFoundException: {requested}"));
                }
                let Some(launcher) = info.launcher_activity.as_deref() else {
                    return Ok(Some(Value::Null));
                };

                let intent_id = env.heap.allocate_instance("Landroid/content/Intent;")
                    .map_err(|error| format!("Launch Intent allocation failed: {:?}", error))?;
                let action_id = env.new_string_utf("android.intent.action.MAIN")?;
                let package_id = env.new_string_utf(&info.package_name)?;
                let class_id = env.new_string_utf(launcher)?;
                let category_id = env.new_string_utf("android.intent.category.LAUNCHER")?;
                let categories_id = env.heap.allocate_array("[Ljava/lang/String;", 1)
                    .map_err(|error| format!("Launch Intent categories allocation failed: {:?}", error))?;
                env.heap.set_array_element(categories_id, 0, Value::Object(category_id))
                    .map_err(|error| format!("Launch Intent category assignment failed: {:?}", error))?;

                let component_id = env.heap.allocate_instance("Landroid/content/ComponentName;")
                    .map_err(|error| format!("ComponentName allocation failed: {:?}", error))?;
                env.set_object_field(component_id, "mPackage", Value::Object(package_id))?;
                env.set_object_field(component_id, "mClass", Value::Object(class_id))?;
                env.set_object_field(intent_id, "mAction", Value::Object(action_id))?;
                env.set_object_field(intent_id, "mPackage", Value::Object(package_id))?;
                env.set_object_field(intent_id, "mComponent", Value::Object(component_id))?;
                env.set_object_field(intent_id, "mCategories", Value::Object(categories_id))?;
                env.set_object_field(intent_id, "mFlags", Value::Int(0))?;
                Ok(Some(Value::Object(intent_id)))
            },
        );

        let intent_string_field = |field: &'static str| {
            move |env: &mut JniEnv, args: &[Value]| -> Result<Option<Value>, String> {
                let receiver = args.first().and_then(Value::as_object)
                    .ok_or("Intent accessor receiver is null")?;
                let class = env.heap.get(receiver)
                    .map_err(|error| format!("Intent receiver lookup failed: {:?}", error))?
                    .class_descriptor().to_owned();
                if class != "Landroid/content/Intent;" {
                    return Err(format!("Intent accessor received incompatible receiver {class}"));
                }
                match env.get_object_field(receiver, field) {
                    Ok(Value::Object(id)) => Ok(Some(Value::Object(id))),
                    Ok(Value::Null) => Ok(Some(Value::Null)),
                    Ok(_) => Err(format!("Intent field {field} has an invalid type")),
                    Err(_) => Ok(Some(Value::Null)),
                }
            }
        };
        self.register("Landroid/content/Intent;", "getAction", "()Ljava/lang/String;", intent_string_field("mAction"));
        self.register("Landroid/content/Intent;", "getPackage", "()Ljava/lang/String;", intent_string_field("mPackage"));
        self.register("Landroid/content/Intent;", "getComponent", "()Landroid/content/ComponentName;", intent_string_field("mComponent"));
        self.register("Landroid/content/Intent;", "getFlags", "()I", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("Intent.getFlags receiver is null")?;
            let class = env.heap.get(receiver)
                .map_err(|error| format!("Intent receiver lookup failed: {:?}", error))?
                .class_descriptor().to_owned();
            if class != "Landroid/content/Intent;" {
                return Err(format!("Intent.getFlags received incompatible receiver {class}"));
            }
            Ok(Some(env.get_object_field(receiver, "mFlags").unwrap_or(Value::Int(0))))
        });
        self.register("Landroid/content/Intent;", "hasCategory", "(Ljava/lang/String;)Z", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("Intent.hasCategory receiver is null")?;
            let class = env.heap.get(receiver)
                .map_err(|error| format!("Intent receiver lookup failed: {:?}", error))?
                .class_descriptor().to_owned();
            if class != "Landroid/content/Intent;" {
                return Err(format!("Intent.hasCategory received incompatible receiver {class}"));
            }
            let requested_id = args.get(1).and_then(Value::as_object)
                .ok_or("Intent.hasCategory category is null")?;
            let requested = env.get_string_utf(requested_id)?.to_owned();
            let categories_id = match env.get_object_field(receiver, "mCategories") {
                Ok(Value::Object(id)) => id,
                _ => return Ok(Some(Value::Int(0))),
            };
            let count = env.heap.array_length(categories_id)
                .map_err(|error| format!("Intent categories lookup failed: {:?}", error))?;
            for index in 0..count {
                let item = env.heap.get_array_element(categories_id, index as i32)
                    .map_err(|error| format!("Intent category read failed: {:?}", error))?;
                if let Some(id) = item.as_object() {
                    if env.get_string_utf(id).is_ok_and(|value| value == requested) {
                        return Ok(Some(Value::Int(1)));
                    }
                }
            }
            Ok(Some(Value::Int(0)))
        });
        self.register("Landroid/content/ComponentName;", "getPackageName", "()Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("ComponentName.getPackageName receiver is null")?;
            let class = env.heap.get(receiver)
                .map_err(|error| format!("ComponentName lookup failed: {:?}", error))?
                .class_descriptor().to_owned();
            if class != "Landroid/content/ComponentName;" {
                return Err(format!("ComponentName.getPackageName received incompatible receiver {class}"));
            }
            match env.get_object_field(receiver, "mPackage")? {
                Value::Object(id) => Ok(Some(Value::Object(id))),
                _ => Ok(Some(Value::Null)),
            }
        });
        self.register("Landroid/content/ComponentName;", "getClassName", "()Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("ComponentName.getClassName receiver is null")?;
            let class = env.heap.get(receiver)
                .map_err(|error| format!("ComponentName lookup failed: {:?}", error))?
                .class_descriptor().to_owned();
            if class != "Landroid/content/ComponentName;" {
                return Err(format!("ComponentName.getClassName received incompatible receiver {class}"));
            }
            match env.get_object_field(receiver, "mClass")? {
                Value::Object(id) => Ok(Some(Value::Object(id))),
                _ => Ok(Some(Value::Null)),
            }
        });


        // android.net.Uri is represented by a guest-managed StringUri object.
        self.register("Landroid/net/Uri;", "parse", "(Ljava/lang/String;)Landroid/net/Uri;", |env, args| {
            let input = args.first().and_then(Value::as_object).ok_or("Uri.parse input is null")?;
            let raw = env.get_string_utf(input)?.to_owned();
            let _ = parse_android_uri(&raw)?;
            let uri = env.heap.allocate_instance("Landroid/net/Uri$StringUri;")
                .map_err(|error| format!("Uri allocation failed: {:?}", error))?;
            let string = env.new_string_utf(&raw)?;
            env.set_object_field(uri, "mUriString", Value::Object(string))?;
            Ok(Some(Value::Object(uri)))
        });
        self.register("Landroid/net/Uri;", "toString", "()Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Uri.toString receiver is null")?;
            let raw = uri_string_from_object(env, receiver)?;
            Ok(Some(Value::Object(env.new_string_utf(&raw)?)))
        });
        for (method, component) in [
            ("getScheme", "scheme"), ("getAuthority", "authority"),
            ("getHost", "host"), ("getPath", "path"),
            ("getQuery", "query"), ("getFragment", "fragment"),
        ] {
            self.register("Landroid/net/Uri;", method, "()Ljava/lang/String;", move |env, args| {
                let receiver = args.first().and_then(Value::as_object).ok_or("Uri accessor receiver is null")?;
                uri_component(env, receiver, component)
            });
        }
        self.register("Landroid/net/Uri;", "isAbsolute", "()Z", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Uri.isAbsolute receiver is null")?;
            let raw = uri_string_from_object(env, receiver)?;
            Ok(Some(Value::Int(i32::from(parse_android_uri(&raw)?.absolute))))
        });
        self.register("Landroid/net/Uri;", "isHierarchical", "()Z", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Uri.isHierarchical receiver is null")?;
            let raw = uri_string_from_object(env, receiver)?;
            Ok(Some(Value::Int(i32::from(parse_android_uri(&raw)?.hierarchical))))
        });
        self.register("Landroid/content/Intent;", "setData", "(Landroid/net/Uri;)Landroid/content/Intent;", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.setData receiver is null")?;
            let data = args.get(1).copied().unwrap_or(Value::Null);
            if let Value::Object(uri) = data { let _ = uri_string_from_object(env, uri)?; }
            env.set_object_field(receiver, "mData", data)?;
            env.set_object_field(receiver, "mType", Value::Null)?;
            Ok(Some(Value::Object(receiver)))
        });
        self.register("Landroid/content/Intent;", "getData", "()Landroid/net/Uri;", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.getData receiver is null")?;
            Ok(Some(env.get_object_field(receiver, "mData").unwrap_or(Value::Null)))
        });
        self.register("Landroid/content/Intent;", "getDataString", "()Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.getDataString receiver is null")?;
            match env.get_object_field(receiver, "mData").unwrap_or(Value::Null) {
                Value::Object(uri) => Ok(Some(Value::Object(env.new_string_utf(&uri_string_from_object(env, uri)?)?))),
                _ => Ok(Some(Value::Null)),
            }
        });
        self.register("Landroid/content/Intent;", "getScheme", "()Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.getScheme receiver is null")?;
            match env.get_object_field(receiver, "mData").unwrap_or(Value::Null) {
                Value::Object(uri) => uri_component(env, uri, "scheme"),
                _ => Ok(Some(Value::Null)),
            }
        });
        self.register("Landroid/content/Intent;", "setType", "(Ljava/lang/String;)Landroid/content/Intent;", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.setType receiver is null")?;
            let mime = args.get(1).copied().unwrap_or(Value::Null);
            if let Value::Object(id) = mime { let _ = env.get_string_utf(id)?; }
            env.set_object_field(receiver, "mType", mime)?;
            env.set_object_field(receiver, "mData", Value::Null)?;
            Ok(Some(Value::Object(receiver)))
        });
        self.register("Landroid/content/Intent;", "getType", "()Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.getType receiver is null")?;
            Ok(Some(env.get_object_field(receiver, "mType").unwrap_or(Value::Null)))
        });
        self.register("Landroid/content/Intent;", "setDataAndType", "(Landroid/net/Uri;Ljava/lang/String;)Landroid/content/Intent;", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.setDataAndType receiver is null")?;
            let data = args.get(1).copied().unwrap_or(Value::Null);
            let mime = args.get(2).copied().unwrap_or(Value::Null);
            if let Value::Object(uri) = data { let _ = uri_string_from_object(env, uri)?; }
            if let Value::Object(id) = mime { let _ = env.get_string_utf(id)?; }
            env.set_object_field(receiver, "mData", data)?;
            env.set_object_field(receiver, "mType", mime)?;
            Ok(Some(Value::Object(receiver)))
        });

// Guest-created Intent objects and common mutation methods used by
        // in-app navigation. These update only the managed guest object.
        self.register("Landroid/content/Intent;", "<init>", "()V", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("Intent constructor receiver is null")?;
            let class = env.heap.get(receiver)
                .map_err(|error| format!("Intent constructor lookup failed: {:?}", error))?
                .class_descriptor().to_owned();
            if class != "Landroid/content/Intent;" {
                return Err(format!("Intent constructor received incompatible receiver {class}"));
            }
            env.set_object_field(receiver, "mFlags", Value::Int(0))?;
            Ok(None)
        });
        self.register("Landroid/content/Intent;", "<init>", "(Ljava/lang/String;)V", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("Intent constructor receiver is null")?;
            let class = env.heap.get(receiver)
                .map_err(|error| format!("Intent constructor lookup failed: {:?}", error))?
                .class_descriptor().to_owned();
            if class != "Landroid/content/Intent;" {
                return Err(format!("Intent constructor received incompatible receiver {class}"));
            }
            let action = args.get(1).copied().unwrap_or(Value::Null);
            if let Value::Object(id) = action {
                if !env.heap.contains(id) {
                    return Err("Intent constructor received an invalid action string".into());
                }
            }
            env.set_object_field(receiver, "mAction", action)?;
            env.set_object_field(receiver, "mFlags", Value::Int(0))?;
            Ok(None)
        });
        self.register("Landroid/content/Intent;", "setAction", "(Ljava/lang/String;)Landroid/content/Intent;", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("Intent.setAction receiver is null")?;
            let class = env.heap.get(receiver)
                .map_err(|error| format!("Intent.setAction lookup failed: {:?}", error))?
                .class_descriptor().to_owned();
            if class != "Landroid/content/Intent;" {
                return Err(format!("Intent.setAction received incompatible receiver {class}"));
            }
            let action = args.get(1).copied().unwrap_or(Value::Null);
            if let Value::Object(id) = action {
                if !env.heap.contains(id) { return Err("Intent.setAction received an invalid action string".into()); }
            }
            env.set_object_field(receiver, "mAction", action)?;
            Ok(Some(Value::Object(receiver)))
        });
        self.register("Landroid/content/Intent;", "setPackage", "(Ljava/lang/String;)Landroid/content/Intent;", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("Intent.setPackage receiver is null")?;
            let class = env.heap.get(receiver)
                .map_err(|error| format!("Intent.setPackage lookup failed: {:?}", error))?
                .class_descriptor().to_owned();
            if class != "Landroid/content/Intent;" {
                return Err(format!("Intent.setPackage received incompatible receiver {class}"));
            }
            let package = args.get(1).copied().unwrap_or(Value::Null);
            if let Value::Object(id) = package {
                if !env.heap.contains(id) { return Err("Intent.setPackage received an invalid package string".into()); }
            }
            env.set_object_field(receiver, "mPackage", package)?;
            Ok(Some(Value::Object(receiver)))
        });
        self.register("Landroid/content/Intent;", "addCategory", "(Ljava/lang/String;)Landroid/content/Intent;", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("Intent.addCategory receiver is null")?;
            let class = env.heap.get(receiver)
                .map_err(|error| format!("Intent.addCategory lookup failed: {:?}", error))?
                .class_descriptor().to_owned();
            if class != "Landroid/content/Intent;" {
                return Err(format!("Intent.addCategory received incompatible receiver {class}"));
            }
            let category = args.get(1).and_then(Value::as_object)
                .ok_or("Intent.addCategory category is null")?;
            let category_text = env.get_string_utf(category)?.to_owned();
            let existing = match env.get_object_field(receiver, "mCategories") {
                Ok(Value::Object(id)) => id,
                _ => 0,
            };
            let mut categories = Vec::new();
            if existing != 0 {
                let count = env.heap.array_length(existing)
                    .map_err(|error| format!("Intent category array lookup failed: {:?}", error))?;
                for index in 0..count {
                    categories.push(env.heap.get_array_element(existing, index as i32)
                        .map_err(|error| format!("Intent category read failed: {:?}", error))?);
                }
            }
            let already_present = categories.iter().any(|value| {
                value.as_object().and_then(|id| env.get_string_utf(id).ok())
                    .is_some_and(|value| value == category_text)
            });
            if !already_present {
                categories.push(Value::Object(category));
                let length = i32::try_from(categories.len())
                    .map_err(|_| "Intent category count exceeds guest limits".to_owned())?;
                let array = env.heap.allocate_array("[Ljava/lang/String;", length)
                    .map_err(|error| format!("Intent category array allocation failed: {:?}", error))?;
                for (index, value) in categories.into_iter().enumerate() {
                    env.heap.set_array_element(array, index as i32, value)
                        .map_err(|error| format!("Intent category assignment failed: {:?}", error))?;
                }
                env.set_object_field(receiver, "mCategories", Value::Object(array))?;
            }
            Ok(Some(Value::Object(receiver)))
        });
        self.register("Landroid/content/Intent;", "setClassName", "(Ljava/lang/String;Ljava/lang/String;)Landroid/content/Intent;", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("Intent.setClassName receiver is null")?;
            let class = env.heap.get(receiver)
                .map_err(|error| format!("Intent.setClassName lookup failed: {:?}", error))?
                .class_descriptor().to_owned();
            if class != "Landroid/content/Intent;" {
                return Err(format!("Intent.setClassName received incompatible receiver {class}"));
            }
            let package = args.get(1).and_then(Value::as_object)
                .ok_or("Intent.setClassName packageName is null")?;
            let class_name = args.get(2).and_then(Value::as_object)
                .ok_or("Intent.setClassName className is null")?;
            let package_text = env.get_string_utf(package)?.to_owned();
            let class_text = env.get_string_utf(class_name)?.to_owned();
            if package_text.is_empty() || class_text.is_empty() {
                return Err("Intent.setClassName packageName and className must be non-empty".into());
            }
            let component = env.heap.allocate_instance("Landroid/content/ComponentName;")
                .map_err(|error| format!("Intent ComponentName allocation failed: {:?}", error))?;
            env.set_object_field(component, "mPackage", Value::Object(package))?;
            env.set_object_field(component, "mClass", Value::Object(class_name))?;
            env.set_object_field(receiver, "mPackage", Value::Object(package))?;
            env.set_object_field(receiver, "mComponent", Value::Object(component))?;
            Ok(Some(Value::Object(receiver)))
        });
        self.register("Landroid/content/Intent;", "setFlags", "(I)Landroid/content/Intent;", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("Intent.setFlags receiver is null")?;
            let class = env.heap.get(receiver)
                .map_err(|error| format!("Intent.setFlags lookup failed: {:?}", error))?
                .class_descriptor().to_owned();
            if class != "Landroid/content/Intent;" {
                return Err(format!("Intent.setFlags received incompatible receiver {class}"));
            }
            let flags = args.get(1).map(Value::as_int).unwrap_or(0);
            env.set_object_field(receiver, "mFlags", Value::Int(flags))?;
            Ok(Some(Value::Object(receiver)))
        });
        self.register("Landroid/content/Intent;", "addFlags", "(I)Landroid/content/Intent;", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("Intent.addFlags receiver is null")?;
            let class = env.heap.get(receiver)
                .map_err(|error| format!("Intent.addFlags lookup failed: {:?}", error))?
                .class_descriptor().to_owned();
            if class != "Landroid/content/Intent;" {
                return Err(format!("Intent.addFlags received incompatible receiver {class}"));
            }
            let current = env.get_object_field(receiver, "mFlags").unwrap_or(Value::Int(0)).as_int();
            let flags = args.get(1).map(Value::as_int).unwrap_or(0);
            env.set_object_field(receiver, "mFlags", Value::Int(current | flags))?;
            Ok(Some(Value::Object(receiver)))
        });

        // Intent extras are stored on a guest Bundle object. Dynamic keys are
        // namespaced to avoid collisions with Bundle's own runtime fields.
        self.register("Landroid/content/Intent;", "putExtra", "(Ljava/lang/String;Ljava/lang/String;)Landroid/content/Intent;", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.putExtra receiver is null")?;
            let key_id = args.get(1).and_then(Value::as_object).ok_or("Intent.putExtra key is null")?;
            let key = env.get_string_utf(key_id)?.to_owned();
            let value = args.get(2).copied().unwrap_or(Value::Null);
            if let Value::Object(id) = value {
                if !env.heap.contains(id) { return Err("Intent.putExtra received an invalid String value".into()); }
            }
            let bundle = match env.get_object_field(receiver, "mExtras") {
                Ok(Value::Object(id)) => id,
                _ => {
                    let id = env.heap.allocate_instance("Landroid/os/Bundle;")
                        .map_err(|error| format!("Intent extras Bundle allocation failed: {:?}", error))?;
                    env.set_object_field(receiver, "mExtras", Value::Object(id))?;
                    id
                }
            };
            env.set_object_field(bundle, &format!("mStrideExtra:{key}"), value)?;
            Ok(Some(Value::Object(receiver)))
        });
        self.register("Landroid/content/Intent;", "putExtra", "(Ljava/lang/String;I)Landroid/content/Intent;", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.putExtra receiver is null")?;
            let key_id = args.get(1).and_then(Value::as_object).ok_or("Intent.putExtra key is null")?;
            let key = env.get_string_utf(key_id)?.to_owned();
            let value = Value::Int(args.get(2).map(Value::as_int).unwrap_or(0));
            let bundle = match env.get_object_field(receiver, "mExtras") {
                Ok(Value::Object(id)) => id,
                _ => {
                    let id = env.heap.allocate_instance("Landroid/os/Bundle;")
                        .map_err(|error| format!("Intent extras Bundle allocation failed: {:?}", error))?;
                    env.set_object_field(receiver, "mExtras", Value::Object(id))?;
                    id
                }
            };
            env.set_object_field(bundle, &format!("mStrideExtra:{key}"), value)?;
            Ok(Some(Value::Object(receiver)))
        });
        self.register("Landroid/content/Intent;", "putExtra", "(Ljava/lang/String;J)Landroid/content/Intent;", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.putExtra receiver is null")?;
            let key_id = args.get(1).and_then(Value::as_object).ok_or("Intent.putExtra key is null")?;
            let key = env.get_string_utf(key_id)?.to_owned();
            let value = Value::Long(args.get(2).map(Value::as_long).unwrap_or(0));
            let bundle = match env.get_object_field(receiver, "mExtras") {
                Ok(Value::Object(id)) => id,
                _ => {
                    let id = env.heap.allocate_instance("Landroid/os/Bundle;")
                        .map_err(|error| format!("Intent extras Bundle allocation failed: {:?}", error))?;
                    env.set_object_field(receiver, "mExtras", Value::Object(id))?;
                    id
                }
            };
            env.set_object_field(bundle, &format!("mStrideExtra:{key}"), value)?;
            Ok(Some(Value::Object(receiver)))
        });
        self.register("Landroid/content/Intent;", "putExtra", "(Ljava/lang/String;Z)Landroid/content/Intent;", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.putExtra receiver is null")?;
            let key_id = args.get(1).and_then(Value::as_object).ok_or("Intent.putExtra key is null")?;
            let key = env.get_string_utf(key_id)?.to_owned();
            let value = Value::Int(i32::from(args.get(2).map(Value::as_int).unwrap_or(0) != 0));
            let bundle = match env.get_object_field(receiver, "mExtras") {
                Ok(Value::Object(id)) => id,
                _ => {
                    let id = env.heap.allocate_instance("Landroid/os/Bundle;")
                        .map_err(|error| format!("Intent extras Bundle allocation failed: {:?}", error))?;
                    env.set_object_field(receiver, "mExtras", Value::Object(id))?;
                    id
                }
            };
            env.set_object_field(bundle, &format!("mStrideExtra:{key}"), value)?;
            Ok(Some(Value::Object(receiver)))
        });
        self.register("Landroid/content/Intent;", "getExtras", "()Landroid/os/Bundle;", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.getExtras receiver is null")?;
            match env.get_object_field(receiver, "mExtras") {
                Ok(Value::Object(id)) => Ok(Some(Value::Object(id))),
                _ => Ok(Some(Value::Null)),
            }
        });
        self.register("Landroid/content/Intent;", "getStringExtra", "(Ljava/lang/String;)Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.getStringExtra receiver is null")?;
            let key_id = args.get(1).and_then(Value::as_object).ok_or("Intent.getStringExtra key is null")?;
            let key = env.get_string_utf(key_id)?.to_owned();
            let bundle = match env.get_object_field(receiver, "mExtras") {
                Ok(Value::Object(id)) => id,
                _ => return Ok(Some(Value::Null)),
            };
            match env.get_object_field(bundle, &format!("mStrideExtra:{key}")) {
                Ok(Value::Object(id)) => Ok(Some(Value::Object(id))),
                Ok(Value::Null) | Err(_) => Ok(Some(Value::Null)),
                Ok(_) => Ok(Some(Value::Null)),
            }
        });
        self.register("Landroid/content/Intent;", "getIntExtra", "(Ljava/lang/String;I)I", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.getIntExtra receiver is null")?;
            let key_id = args.get(1).and_then(Value::as_object).ok_or("Intent.getIntExtra key is null")?;
            let key = env.get_string_utf(key_id)?.to_owned();
            let default = args.get(2).map(Value::as_int).unwrap_or(0);
            let bundle = match env.get_object_field(receiver, "mExtras") {
                Ok(Value::Object(id)) => id,
                _ => return Ok(Some(Value::Int(default))),
            };
            let field = format!("mStrideExtra:{key}");
            let present = env.heap.has_instance_field(bundle, &field)
                .map_err(|error| format!("Intent extra lookup failed: {:?}", error))?;
            if !present { return Ok(Some(Value::Int(default))); }
            Ok(Some(match env.get_object_field(bundle, &field) {
                Ok(Value::Int(value)) => Value::Int(value),
                _ => Value::Int(default),
            }))
        });
        self.register("Landroid/content/Intent;", "getLongExtra", "(Ljava/lang/String;J)J", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.getLongExtra receiver is null")?;
            let key_id = args.get(1).and_then(Value::as_object).ok_or("Intent.getLongExtra key is null")?;
            let key = env.get_string_utf(key_id)?.to_owned();
            let default = args.get(2).map(Value::as_long).unwrap_or(0);
            let bundle = match env.get_object_field(receiver, "mExtras") {
                Ok(Value::Object(id)) => id,
                _ => return Ok(Some(Value::Long(default))),
            };
            let field = format!("mStrideExtra:{key}");
            let present = env.heap.has_instance_field(bundle, &field)
                .map_err(|error| format!("Intent extra lookup failed: {:?}", error))?;
            if !present { return Ok(Some(Value::Long(default))); }
            Ok(Some(match env.get_object_field(bundle, &field) {
                Ok(Value::Long(value)) => Value::Long(value),
                _ => Value::Long(default),
            }))
        });
        self.register("Landroid/content/Intent;", "getBooleanExtra", "(Ljava/lang/String;Z)Z", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.getBooleanExtra receiver is null")?;
            let key_id = args.get(1).and_then(Value::as_object).ok_or("Intent.getBooleanExtra key is null")?;
            let key = env.get_string_utf(key_id)?.to_owned();
            let default = args.get(2).map(Value::as_int).unwrap_or(0);
            let bundle = match env.get_object_field(receiver, "mExtras") {
                Ok(Value::Object(id)) => id,
                _ => return Ok(Some(Value::Int(i32::from(default != 0)))),
            };
            let field = format!("mStrideExtra:{key}");
            let present = env.heap.has_instance_field(bundle, &field)
                .map_err(|error| format!("Intent extra lookup failed: {:?}", error))?;
            if !present { return Ok(Some(Value::Int(i32::from(default != 0)))); }
            Ok(Some(match env.get_object_field(bundle, &field) {
                Ok(Value::Int(value)) => Value::Int(i32::from(value != 0)),
                _ => Value::Int(i32::from(default != 0)),
            }))
        });
        self.register("Landroid/content/Intent;", "hasExtra", "(Ljava/lang/String;)Z", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.hasExtra receiver is null")?;
            let key_id = args.get(1).and_then(Value::as_object).ok_or("Intent.hasExtra key is null")?;
            let key = env.get_string_utf(key_id)?.to_owned();
            let bundle = match env.get_object_field(receiver, "mExtras") {
                Ok(Value::Object(id)) => id,
                _ => return Ok(Some(Value::Int(0))),
            };
            let present = env.heap.has_instance_field(bundle, &format!("mStrideExtra:{key}"))
                .map_err(|error| format!("Intent extra presence check failed: {:?}", error))?;
            Ok(Some(Value::Int(i32::from(present))))
        });
        self.register("Landroid/os/Bundle;", "getString", "(Ljava/lang/String;)Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Bundle.getString receiver is null")?;
            let key_id = args.get(1).and_then(Value::as_object).ok_or("Bundle.getString key is null")?;
            let key = env.get_string_utf(key_id)?.to_owned();
            match env.get_object_field(receiver, &format!("mStrideExtra:{key}")) {
                Ok(Value::Object(id)) => Ok(Some(Value::Object(id))),
                _ => Ok(Some(Value::Null)),
            }
        });
        self.register("Landroid/os/Bundle;", "getInt", "(Ljava/lang/String;)I", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Bundle.getInt receiver is null")?;
            let key_id = args.get(1).and_then(Value::as_object).ok_or("Bundle.getInt key is null")?;
            let key = env.get_string_utf(key_id)?.to_owned();
            Ok(Some(match env.get_object_field(receiver, &format!("mStrideExtra:{key}")) {
                Ok(Value::Int(value)) => Value::Int(value),
                _ => Value::Int(0),
            }))
        });
        self.register("Landroid/os/Bundle;", "getLong", "(Ljava/lang/String;)J", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Bundle.getLong receiver is null")?;
            let key_id = args.get(1).and_then(Value::as_object).ok_or("Bundle.getLong key is null")?;
            let key = env.get_string_utf(key_id)?.to_owned();
            Ok(Some(match env.get_object_field(receiver, &format!("mStrideExtra:{key}")) {
                Ok(Value::Long(value)) => Value::Long(value),
                _ => Value::Long(0),
            }))
        });
        self.register("Landroid/os/Bundle;", "getBoolean", "(Ljava/lang/String;)Z", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Bundle.getBoolean receiver is null")?;
            let key_id = args.get(1).and_then(Value::as_object).ok_or("Bundle.getBoolean key is null")?;
            let key = env.get_string_utf(key_id)?.to_owned();
            Ok(Some(match env.get_object_field(receiver, &format!("mStrideExtra:{key}")) {
                Ok(Value::Int(value)) => Value::Int(i32::from(value != 0)),
                _ => Value::Int(0),
            }))
        });

        self.register("Landroid/os/Bundle;", "containsKey", "(Ljava/lang/String;)Z", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Bundle.containsKey receiver is null")?;
            let key_id = args.get(1).and_then(Value::as_object).ok_or("Bundle.containsKey key is null")?;
            let key = env.get_string_utf(key_id)?.to_owned();
            let present = env.heap.has_instance_field(receiver, &format!("mStrideExtra:{key}"))
                .map_err(|error| format!("Bundle key lookup failed: {:?}", error))?;
            Ok(Some(Value::Int(i32::from(present))))
        });
        self.register("Landroid/os/Bundle;", "remove", "(Ljava/lang/String;)V", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Bundle.remove receiver is null")?;
            let key_id = args.get(1).and_then(Value::as_object).ok_or("Bundle.remove key is null")?;
            let key = env.get_string_utf(key_id)?.to_owned();
            env.heap.remove_instance_field(receiver, &format!("mStrideExtra:{key}"))
                .map_err(|error| format!("Bundle key removal failed: {:?}", error))?;
            Ok(None)
        });
        self.register("Landroid/os/Bundle;", "clear", "()V", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Bundle.clear receiver is null")?;
            let keys = env.heap.instance_field_names(receiver)
                .map_err(|error| format!("Bundle field enumeration failed: {:?}", error))?
                .into_iter().filter(|name| name.starts_with("mStrideExtra:")).collect::<Vec<_>>();
            for key in keys {
                env.heap.remove_instance_field(receiver, &key)
                    .map_err(|error| format!("Bundle clear failed: {:?}", error))?;
            }
            Ok(None)
        });
        self.register("Landroid/os/Bundle;", "size", "()I", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Bundle.size receiver is null")?;
            let count = env.heap.instance_field_names(receiver)
                .map_err(|error| format!("Bundle size lookup failed: {:?}", error))?
                .iter().filter(|name| name.starts_with("mStrideExtra:")).count();
            Ok(Some(Value::Int(i32::try_from(count).unwrap_or(i32::MAX))))
        });
        self.register("Landroid/os/Bundle;", "isEmpty", "()Z", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Bundle.isEmpty receiver is null")?;
            let empty = !env.heap.instance_field_names(receiver)
                .map_err(|error| format!("Bundle emptiness lookup failed: {:?}", error))?
                .iter().any(|name| name.starts_with("mStrideExtra:"));
            Ok(Some(Value::Int(i32::from(empty))))
        });
        self.register("Landroid/os/Bundle;", "getString", "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Bundle.getString receiver is null")?;
            let key_id = args.get(1).and_then(Value::as_object).ok_or("Bundle.getString key is null")?;
            let key = env.get_string_utf(key_id)?.to_owned();
            let default = args.get(2).copied().unwrap_or(Value::Null);
            let field = format!("mStrideExtra:{key}");
            if !env.heap.has_instance_field(receiver, &field).map_err(|error| format!("Bundle lookup failed: {:?}", error))? {
                return Ok(Some(default));
            }
            Ok(Some(match env.get_object_field(receiver, &field) {
                Ok(value @ Value::Object(_)) => value,
                _ => default,
            }))
        });
        self.register("Landroid/os/Bundle;", "getInt", "(Ljava/lang/String;I)I", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Bundle.getInt receiver is null")?;
            let key_id = args.get(1).and_then(Value::as_object).ok_or("Bundle.getInt key is null")?;
            let key = env.get_string_utf(key_id)?.to_owned();
            let default = args.get(2).map(Value::as_int).unwrap_or(0);
            let field = format!("mStrideExtra:{key}");
            if !env.heap.has_instance_field(receiver, &field).map_err(|error| format!("Bundle lookup failed: {:?}", error))? {
                return Ok(Some(Value::Int(default)));
            }
            Ok(Some(match env.get_object_field(receiver, &field) {
                Ok(Value::Int(value)) => Value::Int(value),
                _ => Value::Int(default),
            }))
        });
        self.register("Landroid/content/Intent;", "removeExtra", "(Ljava/lang/String;)Landroid/content/Intent;", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.removeExtra receiver is null")?;
            let key_id = args.get(1).and_then(Value::as_object).ok_or("Intent.removeExtra key is null")?;
            let key = env.get_string_utf(key_id)?.to_owned();
            if let Ok(Value::Object(bundle)) = env.get_object_field(receiver, "mExtras") {
                env.heap.remove_instance_field(bundle, &format!("mStrideExtra:{key}"))
                    .map_err(|error| format!("Intent extra removal failed: {:?}", error))?;
            }
            Ok(Some(Value::Object(receiver)))
        });
        self.register("Landroid/content/Intent;", "replaceExtras", "(Landroid/os/Bundle;)Landroid/content/Intent;", |env, args| {
            let receiver = args.first().and_then(Value::as_object).ok_or("Intent.replaceExtras receiver is null")?;
            let bundle = args.get(1).copied().unwrap_or(Value::Null);
            if let Value::Object(id) = bundle {
                let class = env.heap.get(id).map_err(|error| format!("Intent Bundle lookup failed: {:?}", error))?.class_descriptor().to_owned();
                if class != "Landroid/os/Bundle;" { return Err(format!("Intent.replaceExtras expected Bundle, got {class}")); }
            }
            env.set_object_field(receiver, "mExtras", bundle)?;
            Ok(Some(Value::Object(receiver)))
        });



                        // Context app-private directory paths. These are Android-style guest
        // paths only; a persistent filesystem backend is a separate capability.
        let context_directory_handler = |directory: &'static str| {
            move |env: &mut JniEnv, _args: &[Value]| -> Result<Option<Value>, String> {
                let package_name = env.package_name.clone()
                    .ok_or("Context directory query called before app package identity was configured")?;
                let path = format!("/data/data/{package_name}/{directory}");
                let path_id = env.new_string_utf(&path)?;
                let file_id = env.heap.allocate_instance("Ljava/io/File;")
                    .map_err(|error| format!("File allocation failed: {:?}", error))?;
                env.set_object_field(file_id, "mStridePath", Value::Object(path_id))?;
                Ok(Some(Value::Object(file_id)))
            }
        };
        self.register(
            "Landroid/content/Context;",
            "getFilesDir",
            "()Ljava/io/File;",
            context_directory_handler("files"),
        );
        self.register(
            "Landroid/content/Context;",
            "getCacheDir",
            "()Ljava/io/File;",
            context_directory_handler("cache"),
        );
        self.register(
            "Landroid/content/Context;",
            "getNoBackupFilesDir",
            "()Ljava/io/File;",
            context_directory_handler("no_backup"),
        );
        self.register(
            "Landroid/content/Context;",
            "getCodeCacheDir",
            "()Ljava/io/File;",
            context_directory_handler("code_cache"),
        );
        // java.io.File constructors must initialize Stride's guest path field.
        // DEX new-instance zero-initializes objects, so without these handlers
        // File.getPath()/getAbsolutePath() receive an uninitialized path.
        self.register("Ljava/io/File;", "<init>", "(Ljava/lang/String;)V", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .filter(|id| *id != 0)
                .ok_or("File(String) receiver is null")?;
            let path_id = args.get(1).and_then(Value::as_object)
                .filter(|id| *id != 0)
                .ok_or("File(String) path is null")?;
            let path = env.get_string_utf(path_id)?.to_owned();
            let path_id = env.new_string_utf(&path)?;
            env.set_object_field(receiver, "mStridePath", Value::Object(path_id))?;
            Ok(None)
        });
        self.register("Ljava/io/File;", "<init>", "(Ljava/lang/String;Ljava/lang/String;)V", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .filter(|id| *id != 0)
                .ok_or("File(String,String) receiver is null")?;
            let parent = match args.get(1) {
                Some(Value::Object(id)) if *id != 0 => Some(env.get_string_utf(*id)?.to_owned()),
                Some(Value::Null) | None => None,
                _ => return Err("File(String,String) parent is not a String".into()),
            };
            let child_id = args.get(2).and_then(Value::as_object)
                .filter(|id| *id != 0)
                .ok_or("File(String,String) child is null")?;
            let child = env.get_string_utf(child_id)?.to_owned();
            let path = if child.starts_with('/') {
                child
            } else if let Some(parent) = parent.filter(|value| !value.is_empty()) {
                format!("{}/{}", parent.trim_end_matches('/'), child.trim_start_matches('/'))
            } else {
                child
            };
            let path_id = env.new_string_utf(&path)?;
            env.set_object_field(receiver, "mStridePath", Value::Object(path_id))?;
            Ok(None)
        });
        self.register("Ljava/io/File;", "<init>", "(Ljava/io/File;Ljava/lang/String;)V", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .filter(|id| *id != 0)
                .ok_or("File(File,String) receiver is null")?;
            let parent = match args.get(1) {
                Some(Value::Object(id)) if *id != 0 => {
                    let parent_path = env.get_object_field(*id, "mStridePath")?
                        .as_object().filter(|path_id| *path_id != 0)
                        .ok_or("File(File,String) parent has no Stride path")?;
                    Some(env.get_string_utf(parent_path)?.to_owned())
                }
                Some(Value::Null) | None => None,
                _ => return Err("File(File,String) parent is not a File".into()),
            };
            let child_id = args.get(2).and_then(Value::as_object)
                .filter(|id| *id != 0)
                .ok_or("File(File,String) child is null")?;
            let child = env.get_string_utf(child_id)?.to_owned();
            let path = if child.starts_with('/') {
                child
            } else if let Some(parent) = parent.filter(|value| !value.is_empty()) {
                format!("{}/{}", parent.trim_end_matches('/'), child.trim_start_matches('/'))
            } else {
                child
            };
            let path_id = env.new_string_utf(&path)?;
            env.set_object_field(receiver, "mStridePath", Value::Object(path_id))?;
            Ok(None)
        });

        let file_path_handler = |env: &mut JniEnv, args: &[Value]| -> Result<Option<Value>, String> {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("File path query receiver is null")?;
            let path_id = env.get_object_field(receiver, "mStridePath")?
                .as_object().ok_or("File path object has no Stride path")?;
            let path = env.get_string_utf(path_id)?.to_owned();
            Ok(Some(Value::Object(env.new_string_utf(&path)?)))
        };
        self.register("Ljava/io/File;", "getPath", "()Ljava/lang/String;", file_path_handler);
        self.register("Ljava/io/File;", "getAbsolutePath", "()Ljava/lang/String;", file_path_handler);
        self.register("Ljava/io/File;", "toString", "()Ljava/lang/String;", file_path_handler);
        self.register("Ljava/io/File;", "getAbsoluteFile", "()Ljava/io/File;", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("File.getAbsoluteFile receiver is null")?;
            let path_id = env.get_object_field(receiver, "mStridePath")?
                .as_object().ok_or("File object has no Stride path")?;
            let path = env.get_string_utf(path_id)?.to_owned();
            let copy = env.heap.allocate_instance("Ljava/io/File;")
                .map_err(|error| format!("File allocation failed: {:?}", error))?;
            let copy_path = env.new_string_utf(&path)?;
            env.set_object_field(copy, "mStridePath", Value::Object(copy_path))?;
            Ok(Some(Value::Object(copy)))
        });
        self.register("Ljava/io/File;", "getName", "()Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("File.getName receiver is null")?;
            let path_id = env.get_object_field(receiver, "mStridePath")?
                .as_object().ok_or("File object has no Stride path")?;
            let path = env.get_string_utf(path_id)?.trim_end_matches('/').to_owned();
            let name = path.rsplit('/').next().unwrap_or("");
            Ok(Some(Value::Object(env.new_string_utf(name)?)))
        });
        self.register("Ljava/io/File;", "getParent", "()Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("File.getParent receiver is null")?;
            let path_id = env.get_object_field(receiver, "mStridePath")?
                .as_object().ok_or("File object has no Stride path")?;
            let path = env.get_string_utf(path_id)?.trim_end_matches('/').to_owned();
            let parent = path.rsplit_once('/').map(|(parent, _)| parent.to_owned());
            match parent {
                Some(parent) if !parent.is_empty() => Ok(Some(Value::Object(env.new_string_utf(&parent)?))),
                Some(_) => Ok(Some(Value::Object(env.new_string_utf("/")?))),
                None => Ok(Some(Value::Null)),
            }
        });
        self.register("Ljava/io/File;", "isAbsolute", "()Z", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("File.isAbsolute receiver is null")?;
            let path_id = env.get_object_field(receiver, "mStridePath")?
                .as_object().ok_or("File object has no Stride path")?;
            let path = env.get_string_utf(path_id)?;
            Ok(Some(Value::Int(if path.starts_with('/') { 1 } else { 0 })))
        });

        // Android Context package identity. The bootstrap layer must set the
        // package name for each app; never silently return a placeholder package.
        self.register(
            "Landroid/content/Context;",
            "getPackageName",
            "()Ljava/lang/String;",
            |env, _args| {
                let package_name = env.package_name.clone()
                    .ok_or("Context.getPackageName called before app package identity was configured")?;
                Ok(Some(Value::Object(env.new_string_utf(&package_name)?)))
            },
        );
        self.register(
            "Landroid/content/Context;",
            "getOpPackageName",
            "()Ljava/lang/String;",
            |env, _args| {
                let package_name = env.package_name.clone()
                    .ok_or("Context.getOpPackageName called before app package identity was configured")?;
                Ok(Some(Value::Object(env.new_string_utf(&package_name)?)))
            },
        );

        // android.os.SystemClock.uptimeMillis()J. Android uptime is monotonic;
        // wall-clock epoch time belongs to System.currentTimeMillis instead.
        self.register(
            "Landroid/os/SystemClock;",
            "uptimeMillis",
            "()J",
            |_env, _args| Ok(Some(Value::Long(monotonic_uptime_millis()))),
        );

        // android.util.Log logging bridges
        let log_fn = |_env: &mut JniEnv, _args: &[Value]| Ok(Some(Value::Int(1)));
        self.register("Landroid/util/Log;", "i", "(Ljava/lang/String;Ljava/lang/String;)I", log_fn);
        self.register("Landroid/util/Log;", "d", "(Ljava/lang/String;Ljava/lang/String;)I", log_fn);
        self.register("Landroid/util/Log;", "e", "(Ljava/lang/String;Ljava/lang/String;)I", log_fn);
        self.register("Landroid/util/Log;", "w", "(Ljava/lang/String;Ljava/lang/String;)I", log_fn);
        self.register("Landroid/util/Log;", "v", "(Ljava/lang/String;Ljava/lang/String;)I", log_fn);
        self.register("Landroid/util/Log;", "i", "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/Throwable;)I", log_fn);
        self.register("Landroid/util/Log;", "d", "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/Throwable;)I", log_fn);
        self.register("Landroid/util/Log;", "e", "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/Throwable;)I", log_fn);
        self.register("Landroid/util/Log;", "w", "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/Throwable;)I", log_fn);
        self.register("Landroid/util/Log;", "v", "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/Throwable;)I", log_fn);

        // java.lang.StringBuilder bridges used by ordinary DEX-generated input handlers.
        // Keep builder contents on the guest object so constructor/append/toString calls
        // participate in the same managed heap as the app's other objects.
        self.register("Ljava/lang/StringBuilder;", "<init>", "()V", |env, args| {
            let receiver = args.first().and_then(|value| value.as_object())
                .ok_or("StringBuilder constructor receiver is null")?;
            let empty = env.new_string_utf("")?;
            env.set_object_field(receiver, "mStrideBuilderValue", Value::Object(empty))?;
            Ok(None)
        });
        self.register("Ljava/lang/StringBuilder;", "<init>", "(Ljava/lang/String;)V", |env, args| {
            let receiver = args.first().and_then(|value| value.as_object())
                .ok_or("StringBuilder constructor receiver is null")?;
            let initial = args.get(1).and_then(|value| value.as_object())
                .map(|id| env.get_string_utf(id).map(str::to_owned))
                .transpose()?.unwrap_or_default();
            let value = env.new_string_utf(&initial)?;
            env.set_object_field(receiver, "mStrideBuilderValue", Value::Object(value))?;
            Ok(None)
        });
        self.register("Ljava/lang/StringBuilder;", "append", "(Ljava/lang/String;)Ljava/lang/StringBuilder;", |env, args| {
            let receiver = args.first().and_then(|value| value.as_object())
                .ok_or("StringBuilder.append receiver is null")?;
            let current = env.get_object_field(receiver, "mStrideBuilderValue")
                .ok().and_then(|value| value.as_object())
                .and_then(|id| env.get_string_utf(id).ok()).unwrap_or("").to_owned();
            let suffix = args.get(1).and_then(|value| value.as_object())
                .map(|id| env.get_string_utf(id).map(str::to_owned))
                .transpose()?.unwrap_or_else(|| "null".to_owned());
            let updated = env.new_string_utf(&format!("{current}{suffix}"))?;
            env.set_object_field(receiver, "mStrideBuilderValue", Value::Object(updated))?;
            Ok(Some(Value::Object(receiver)))
        });
        self.register("Ljava/lang/StringBuilder;", "append", "(I)Ljava/lang/StringBuilder;", |env, args| {
            let receiver = args.first().and_then(|value| value.as_object())
                .ok_or("StringBuilder.append receiver is null")?;
            let current = env.get_object_field(receiver, "mStrideBuilderValue")
                .ok().and_then(|value| value.as_object())
                .and_then(|id| env.get_string_utf(id).ok()).unwrap_or("").to_owned();
            let suffix = match args.get(1) {
                Some(Value::Int(value)) => value.to_string(),
                _ => return Err("StringBuilder.append(int) requires an integer argument".to_owned()),
            };
            let updated = env.new_string_utf(&format!("{current}{suffix}"))?;
            env.set_object_field(receiver, "mStrideBuilderValue", Value::Object(updated))?;
            Ok(Some(Value::Object(receiver)))
        });

        // java.util.Random's specified 48-bit linear-congruential generator.
        self.register("Ljava/util/Random;", "<init>", "()V", |env, args| {
            let receiver = args.first().and_then(|value| value.as_object())
                .ok_or("Random constructor receiver is null")?;
            let seed = (monotonic_uptime_millis() as u64).wrapping_mul(1_000_000)
                ^ u64::from(receiver);
            let scrambled = (seed ^ 0x5DEECE66D) & ((1u64 << 48) - 1);
            env.set_object_field(receiver, "__stride_random_seed", Value::Long(scrambled as i64))?;
            Ok(None)
        });
        self.register("Ljava/util/Random;", "<init>", "(J)V", |env, args| {
            let receiver = args.first().and_then(|value| value.as_object())
                .ok_or("Random constructor receiver is null")?;
            let seed = match args.get(1) {
                Some(Value::Long(value)) => *value as u64,
                _ => return Err("Random(long) requires a long seed".to_owned()),
            };
            let scrambled = (seed ^ 0x5DEECE66D) & ((1u64 << 48) - 1);
            env.set_object_field(receiver, "__stride_random_seed", Value::Long(scrambled as i64))?;
            Ok(None)
        });
        self.register("Ljava/util/Random;", "nextInt", "()I", |env, args| {
            let receiver = args.first().and_then(|value| value.as_object())
                .ok_or("Random.nextInt receiver is null")?;
            let stored = env.get_object_field(receiver, "__stride_random_seed")?;
            let seed = match stored {
                Value::Long(value) => value as u64,
                _ => return Err("Random instance has not been initialized".to_owned()),
            };
            let next = (seed.wrapping_mul(0x5DEECE66D).wrapping_add(0xB)) & ((1u64 << 48) - 1);
            env.set_object_field(receiver, "__stride_random_seed", Value::Long(next as i64))?;
            Ok(Some(Value::Int((next >> 16) as u32 as i32)))
        });
        self.register("Ljava/util/Random;", "nextInt", "(I)I", |env, args| {
            let receiver = args.first().and_then(|value| value.as_object())
                .ok_or("Random.nextInt(bound) receiver is null")?;
            let bound = match args.get(1) {
                Some(Value::Int(value)) if *value > 0 => *value,
                Some(Value::Int(_)) => return Err("Random.nextInt(bound) requires a positive bound".to_owned()),
                _ => return Err("Random.nextInt(bound) requires an integer bound".to_owned()),
            };
            let stored = env.get_object_field(receiver, "__stride_random_seed")?;
            let mut seed = match stored {
                Value::Long(value) => value as u64,
                _ => return Err("Random instance has not been initialized".to_owned()),
            };
            let result = if (bound & -bound) == bound {
                seed = (seed.wrapping_mul(0x5DEECE66D).wrapping_add(0xB)) & ((1u64 << 48) - 1);
                ((bound as i64 * (seed >> 17) as i64) >> 31) as i32
            } else {
                loop {
                    seed = (seed.wrapping_mul(0x5DEECE66D).wrapping_add(0xB)) & ((1u64 << 48) - 1);
                    let bits = (seed >> 17) as i32;
                    let value = bits % bound;
                    if bits.wrapping_sub(value).wrapping_add(bound - 1) >= 0 { break value; }
                }
            };
            env.set_object_field(receiver, "__stride_random_seed", Value::Long(seed as i64))?;
            Ok(Some(Value::Int(result)))
        });
        self.register("Ljava/lang/StringBuilder;", "toString", "()Ljava/lang/String;", |env, args| {
            let receiver = args.first().and_then(|value| value.as_object())
                .ok_or("StringBuilder.toString receiver is null")?;
            let value = env.get_object_field(receiver, "mStrideBuilderValue")
                .ok().and_then(|value| value.as_object())
                .and_then(|id| env.get_string_utf(id).ok()).unwrap_or("").to_owned();
            Ok(Some(Value::Object(env.new_string_utf(&value)?)))
        });

        // Boxing and formatting are required by the calculator's equals/result path.
        self.register("Ljava/lang/Double;", "valueOf", "(D)Ljava/lang/Double;", |env, args| {
            let value = args.first().map(Value::as_double).unwrap_or(0.0);
            let boxed = env.heap.allocate_instance("Ljava/lang/Double;")
                .map_err(|error| format!("Double.valueOf allocation failed: {:?}", error))?;
            env.set_object_field(boxed, "value", Value::Double(value))?;
            Ok(Some(Value::Object(boxed)))
        });
        self.register("Ljava/lang/String;", "format", "(Ljava/util/Locale;Ljava/lang/String;[Ljava/lang/Object;)Ljava/lang/String;", |env, args| {
            let format_id = args.get(1).and_then(|value| value.as_object())
                .ok_or("String.format format argument is null")?;
            let format_text = env.get_string_utf(format_id)?.to_owned();
            let array_id = args.get(2).and_then(|value| value.as_object())
                .ok_or("String.format argument array is null")?;
            let count = env.array_length(array_id)?;
            let mut values = Vec::with_capacity(count);
            for index in 0..count {
                let item = env.heap.get_array_element(array_id, index as i32)
                    .map_err(|error| format!("String.format argument read failed: {:?}", error))?;
                let object_id = item.as_object().ok_or("String.format received a null boxed argument")?;
                let class_name = env.heap.get(object_id)
                    .map_err(|error| format!("String.format boxed argument lookup failed: {:?}", error))?
                    .class_descriptor().to_owned();
                let number = if class_name == "Ljava/lang/Double;" {
                    env.get_object_field(object_id, "value")?.as_double()
                } else {
                    return Err(format!("String.format does not support boxed argument type {class_name}"));
                };
                values.push(number);
            }
            let mut rendered = format_text.clone();
            for number in values {
                let Some(start) = rendered.find("%.") else { break };
                let tail = &rendered[start + 2..];
                let digits = tail.chars().take_while(|ch| ch.is_ascii_digit()).collect::<String>();
                let precision = digits.parse::<usize>().unwrap_or(6).clamp(1, 17);
                let conversion_at = start + 2 + digits.len();
                let Some(conversion) = rendered[conversion_at..].chars().next() else { break };
                let formatted = match conversion {
                    'g' | 'G' => {
                        if number == 0.0 { format!("{:.*}", precision.saturating_sub(1), number) }
                        else if number.is_finite() {
                            let exponent = number.abs().log10().floor() as i32;
                            if exponent < -4 || exponent >= precision as i32 {
                                let raw = format!("{:.*e}", precision - 1, number);
                                if let Some((mantissa, exp)) = raw.split_once('e') {
                                    let exp_value = exp.parse::<i32>().unwrap_or(0);
                                    format!("{mantissa}e{}{magnitude:02}", if exp_value >= 0 { "+" } else { "-" }, magnitude = exp_value.abs())
                                } else { raw }
                            } else {
                                let decimals = (precision as i32 - 1 - exponent).max(0) as usize;
                                format!("{:.*}", decimals, number)
                            }
                        } else { number.to_string() }
                    }
                    'f' | 'F' => format!("{:.*}", precision, number),
                    _ => return Err(format!("String.format conversion %{conversion} is unsupported")),
                };
                let end = conversion_at + conversion.len_utf8();
                rendered.replace_range(start..end, &formatted);
            }
            Ok(Some(Value::Object(env.new_string_utf(&rendered)?)))
        });

        // android.view.MotionEvent accessors. The host queues pointer coordinates
        // on the managed MotionEvent object; guest DEX must read those exact values
        // through the Android API rather than receiving default zero values.
        self.register("Landroid/view/MotionEvent;", "getAction", "()I", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("MotionEvent.getAction receiver is null")?;
            let action = env.get_object_field(receiver, "action")
                .map(|value| value.as_int()).unwrap_or(0);
            Ok(Some(Value::Int(action)))
        });
        self.register("Landroid/view/MotionEvent;", "getActionMasked", "()I", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("MotionEvent.getActionMasked receiver is null")?;
            let action = env.get_object_field(receiver, "action")
                .map(|value| value.as_int()).unwrap_or(0);
            Ok(Some(Value::Int(action & 0xff)))
        });
        self.register("Landroid/view/MotionEvent;", "getX", "()F", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("MotionEvent.getX receiver is null")?;
            let x = env.get_object_field(receiver, "x")
                .map(|value| value.as_float()).unwrap_or(0.0);
            Ok(Some(Value::Float(x)))
        });
        self.register("Landroid/view/MotionEvent;", "getY", "()F", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("MotionEvent.getY receiver is null")?;
            let y = env.get_object_field(receiver, "y")
                .map(|value| value.as_float()).unwrap_or(0.0);
            Ok(Some(Value::Float(y)))
        });
        self.register("Landroid/view/MotionEvent;", "getX", "(I)F", |env, args| {
            if args.get(1).map(Value::as_int).unwrap_or(0) != 0 {
                return Err("MotionEvent.getX only has one pointer in the current input bridge".into());
            }
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("MotionEvent.getX receiver is null")?;
            let x = env.get_object_field(receiver, "x")
                .map(|value| value.as_float()).unwrap_or(0.0);
            Ok(Some(Value::Float(x)))
        });
        self.register("Landroid/view/MotionEvent;", "getY", "(I)F", |env, args| {
            if args.get(1).map(Value::as_int).unwrap_or(0) != 0 {
                return Err("MotionEvent.getY only has one pointer in the current input bridge".into());
            }
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("MotionEvent.getY receiver is null")?;
            let y = env.get_object_field(receiver, "y")
                .map(|value| value.as_float()).unwrap_or(0.0);
            Ok(Some(Value::Float(y)))
        });
        self.register("Landroid/view/MotionEvent;", "getRawX", "()F", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("MotionEvent.getRawX receiver is null")?;
            let x = env.get_object_field(receiver, "rawX")
                .or_else(|_| env.get_object_field(receiver, "x"))
                .map(|value| value.as_float()).unwrap_or(0.0);
            Ok(Some(Value::Float(x)))
        });
        self.register("Landroid/view/MotionEvent;", "getRawY", "()F", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("MotionEvent.getRawY receiver is null")?;
            let y = env.get_object_field(receiver, "rawY")
                .or_else(|_| env.get_object_field(receiver, "y"))
                .map(|value| value.as_float()).unwrap_or(0.0);
            Ok(Some(Value::Float(y)))
        });
        self.register("Landroid/view/MotionEvent;", "getPressure", "()F", |env, args| {
            let receiver = args.first().and_then(Value::as_object)
                .ok_or("MotionEvent.getPressure receiver is null")?;
            let pressure = env.get_object_field(receiver, "pressure")
                .map(|value| value.as_float()).unwrap_or(1.0);
            Ok(Some(Value::Float(pressure)))
        });
        self.register("Landroid/view/MotionEvent;", "getPointerCount", "()I", |_env, _args| {
            Ok(Some(Value::Int(1)))
        });
        self.register("Landroid/view/MotionEvent;", "getPointerId", "(I)I", |_env, args| {
            let index = args.get(1).map(Value::as_int).unwrap_or(0);
            Ok(Some(Value::Int(if index == 0 { 0 } else { -1 })))
        });

        // java.lang.Integer boxing/unboxing and bit-count helpers used by
        // 2048's traversal lists and tile-value text layout.
        self.register("Ljava/lang/Integer;", "valueOf", "(I)Ljava/lang/Integer;", |env, args| {
            let value = args.first().map(Value::as_int).unwrap_or(0);
            let boxed = env.heap.allocate_instance("Ljava/lang/Integer;")
                .map_err(|error| format!("Integer.valueOf allocation failed: {:?}", error))?;
            env.set_object_field(boxed, "value", Value::Int(value))?;
            Ok(Some(Value::Object(boxed)))
        });
        self.register("Ljava/lang/Integer;", "intValue", "()I", |env, args| {
            let boxed = args.first().and_then(Value::as_object)
                .filter(|id| *id != 0).ok_or("Integer.intValue receiver is null")?;
            Ok(Some(env.get_object_field(boxed, "value")?))
        });
        self.register("Ljava/lang/Integer;", "numberOfLeadingZeros", "(I)I", |_env, args| {
            let value = args.first().map(Value::as_int).unwrap_or(0) as u32;
            Ok(Some(Value::Int(value.leading_zeros() as i32)))
        });
        self.register("Ljava/lang/Objects;", "requireNonNull",
            "(Ljava/lang/Object;)Ljava/lang/Object;", |_env, args| {
                match args.first().copied() {
                    Some(Value::Object(id)) if id != 0 => Ok(Some(Value::Object(id))),
                    Some(Value::Null) | Some(Value::Object(0)) | None =>
                        Err("NullPointerException: required object was null".into()),
                    Some(other) => Ok(Some(other)),
                }
            });
        self.register("Ljava/lang/Objects;", "requireNonNull",
            "(Ljava/lang/Object;Ljava/lang/String;)Ljava/lang/Object;", |env, args| {
                match args.first().copied() {
                    Some(Value::Object(id)) if id != 0 => Ok(Some(Value::Object(id))),
                    Some(Value::Null) | Some(Value::Object(0)) | None => {
                        let message = args.get(1).and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .and_then(|id| env.get_string_utf(id).ok().map(str::to_owned))
                            .unwrap_or_else(|| "required object was null".to_owned());
                        Err(format!("NullPointerException: {message}"))
                    }
                    Some(other) => Ok(Some(other)),
                }
            });

        // java.lang.Math standard operations
        self.register("Ljava/lang/Math;", "abs", "(I)I", |_env, args| {
            let v = args.first().map(|v| v.as_int()).unwrap_or(0);
            Ok(Some(Value::Int(v.abs())))
        });
        self.register("Ljava/lang/Math;", "abs", "(J)J", |_env, args| {
            let v = args.first().map(|v| v.as_long()).unwrap_or(0);
            Ok(Some(Value::Long(v.abs())))
        });
        self.register("Ljava/lang/Math;", "abs", "(D)D", |_env, args| {
            let value = args.first().map(Value::as_double).unwrap_or(0.0);
            Ok(Some(Value::Double(value.abs())))
        });
        self.register("Ljava/lang/Math;", "rint", "(D)D", |_env, args| {
            let value = args.first().map(Value::as_double).unwrap_or(0.0);
            Ok(Some(Value::Double(value.round_ties_even())))
        });
        self.register("Ljava/lang/Math;", "min", "(II)I", |_env, args| {
            let a = args.get(0).map(|v| v.as_int()).unwrap_or(0);
            let b = args.get(1).map(|v| v.as_int()).unwrap_or(0);
            Ok(Some(Value::Int(a.min(b))))
        });
        self.register("Ljava/lang/Math;", "max", "(II)I", |_env, args| {
            let a = args.get(0).map(|v| v.as_int()).unwrap_or(0);
            let b = args.get(1).map(|v| v.as_int()).unwrap_or(0);
            Ok(Some(Value::Int(a.max(b))))
        });
        self.register("Ljava/lang/Math;", "sqrt", "(D)D", |_env, args| {
            let d = args.first().map(|v| v.as_double()).unwrap_or(0.0);
            Ok(Some(Value::Double(d.sqrt())))
        });
        self.register("Ljava/lang/Math;", "random", "()D", |_env, _args| {
            Ok(Some(Value::Double(next_java_math_random())))
        });
        self.register("Ljava/lang/Math;", "pow", "(DD)D", |_env, args| {
            let base = args.get(0).map(Value::as_double).unwrap_or(0.0);
            let exponent = args.get(1).map(Value::as_double).unwrap_or(0.0);
            Ok(Some(Value::Double(base.powf(exponent))))
        });
        self.register("Ljava/lang/Math;", "floor", "(D)D", |_env, args| {
            let value = args.first().map(Value::as_double).unwrap_or(0.0);
            Ok(Some(Value::Double(value.floor())))
        });
        self.register("Ljava/lang/Math;", "ceil", "(D)D", |_env, args| {
            let value = args.first().map(Value::as_double).unwrap_or(0.0);
            Ok(Some(Value::Double(value.ceil())))
        });
        self.register("Ljava/lang/Math;", "round", "(F)I", |_env, args| {
            let value = args.first().map(Value::as_float).unwrap_or(0.0);
            Ok(Some(Value::Int(if value.is_nan() { 0 } else { (value + 0.5).floor() as i32 })))
        });
        self.register("Ljava/lang/Math;", "round", "(D)J", |_env, args| {
            let value = args.first().map(Value::as_double).unwrap_or(0.0);
            Ok(Some(Value::Long(if value.is_nan() { 0 } else { (value + 0.5).floor() as i64 })))
        });
        self.register("Ljava/lang/Math;", "abs", "(F)F", |_env, args| {
            let value = args.first().map(Value::as_float).unwrap_or(0.0);
            Ok(Some(Value::Float(value.abs())))
        });
        self.register("Ljava/lang/Math;", "min", "(FF)F", |_env, args| {
            let a = args.get(0).map(Value::as_float).unwrap_or(0.0);
            let b = args.get(1).map(Value::as_float).unwrap_or(0.0);
            Ok(Some(Value::Float(if a.is_nan() || b.is_nan() { f32::NAN } else { a.min(b) })))
        });
        self.register("Ljava/lang/Math;", "max", "(FF)F", |_env, args| {
            let a = args.get(0).map(Value::as_float).unwrap_or(0.0);
            let b = args.get(1).map(Value::as_float).unwrap_or(0.0);
            Ok(Some(Value::Float(if a.is_nan() || b.is_nan() { f32::NAN } else { a.max(b) })))
        });
        self.register("Ljava/lang/Math;", "min", "(DD)D", |_env, args| {
            let a = args.get(0).map(Value::as_double).unwrap_or(0.0);
            let b = args.get(1).map(Value::as_double).unwrap_or(0.0);
            Ok(Some(Value::Double(if a.is_nan() || b.is_nan() { f64::NAN } else { a.min(b) })))
        });
        self.register("Ljava/lang/Math;", "max", "(DD)D", |_env, args| {
            let a = args.get(0).map(Value::as_double).unwrap_or(0.0);
            let b = args.get(1).map(Value::as_double).unwrap_or(0.0);
            Ok(Some(Value::Double(if a.is_nan() || b.is_nan() { f64::NAN } else { a.max(b) })))
        });
        self.register("Ljava/lang/Math;", "min", "(JJ)J", |_env, args| {
            let a = args.get(0).map(Value::as_long).unwrap_or(0);
            let b = args.get(1).map(Value::as_long).unwrap_or(0);
            Ok(Some(Value::Long(a.min(b))))
        });
        self.register("Ljava/lang/Math;", "max", "(JJ)J", |_env, args| {
            let a = args.get(0).map(Value::as_long).unwrap_or(0);
            let b = args.get(1).map(Value::as_long).unwrap_or(0);
            Ok(Some(Value::Long(a.max(b))))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_boxing_bit_count_and_objects_require_non_null_work_for_2048() {
        let registry = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let value_of = registry.find("Ljava/lang/Integer;", "valueOf", "(I)Ljava/lang/Integer;").unwrap().clone();
        let boxed = value_of(&mut env, &[Value::Int(2048)]).unwrap().unwrap().as_object().unwrap();
        let int_value = registry.find("Ljava/lang/Integer;", "intValue", "()I").unwrap().clone();
        assert_eq!(int_value(&mut env, &[Value::Object(boxed)]).unwrap(), Some(Value::Int(2048)));
        let leading = registry.find("Ljava/lang/Integer;", "numberOfLeadingZeros", "(I)I").unwrap().clone();
        assert_eq!(leading(&mut env, &[Value::Int(1)]).unwrap(), Some(Value::Int(31)));
        assert_eq!(leading(&mut env, &[Value::Int(0)]).unwrap(), Some(Value::Int(32)));
        let require = registry.find("Ljava/lang/Objects;", "requireNonNull", "(Ljava/lang/Object;)Ljava/lang/Object;").unwrap().clone();
        assert_eq!(require(&mut env, &[Value::Object(boxed)]).unwrap(), Some(Value::Object(boxed)));
        assert!(require(&mut env, &[Value::Null]).is_err());
    }

    #[test]
    fn math_intrinsics_cover_game_random_layout_and_animation_operations() {
        let registry = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let random = registry.find("Ljava/lang/Math;", "random", "()D").unwrap().clone();
        let sample = random(&mut env, &[]).unwrap().unwrap().as_double();
        assert!((0.0..1.0).contains(&sample));
        let pow = registry.find("Ljava/lang/Math;", "pow", "(DD)D").unwrap().clone();
        assert_eq!(pow(&mut env, &[Value::Double(2.0), Value::Double(10.0)]).unwrap(), Some(Value::Double(1024.0)));
        let floor = registry.find("Ljava/lang/Math;", "floor", "(D)D").unwrap().clone();
        assert_eq!(floor(&mut env, &[Value::Double(7.9)]).unwrap(), Some(Value::Double(7.0)));
        let max_float = registry.find("Ljava/lang/Math;", "max", "(FF)F").unwrap().clone();
        assert_eq!(max_float(&mut env, &[Value::Float(2.5), Value::Float(4.0)]).unwrap(), Some(Value::Float(4.0)));
        let max_long = registry.find("Ljava/lang/Math;", "max", "(JJ)J").unwrap().clone();
        assert_eq!(max_long(&mut env, &[Value::Long(9), Value::Long(12)]).unwrap(), Some(Value::Long(12)));
    }

    #[test]
    fn string_builder_append_int_and_java_random_constructor_are_registered() {
        let registry = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);

        let builder = env.heap.allocate_instance("Ljava/lang/StringBuilder;").unwrap();
        let constructor = registry.find("Ljava/lang/StringBuilder;", "<init>", "()V").unwrap().clone();
        constructor(&mut env, &[Value::Object(builder)]).unwrap();
        let append = registry.find("Ljava/lang/StringBuilder;", "append", "(I)Ljava/lang/StringBuilder;").unwrap().clone();
        assert_eq!(append(&mut env, &[Value::Object(builder), Value::Int(42)]).unwrap(), Some(Value::Object(builder)));
        let to_string = registry.find("Ljava/lang/StringBuilder;", "toString", "()Ljava/lang/String;").unwrap().clone();
        let rendered = to_string(&mut env, &[Value::Object(builder)]).unwrap().and_then(|value| value.as_object()).unwrap();
        assert_eq!(env.get_string_utf(rendered).unwrap(), "42");

        let random = env.heap.allocate_instance("Ljava/util/Random;").unwrap();
        let random_constructor = registry.find("Ljava/util/Random;", "<init>", "()V").unwrap().clone();
        random_constructor(&mut env, &[Value::Object(random)]).unwrap();
        let next_int = registry.find("Ljava/util/Random;", "nextInt", "(I)I").unwrap().clone();
        let result = next_int(&mut env, &[Value::Object(random), Value::Int(17)]).unwrap();
        assert!(matches!(result, Some(Value::Int(value)) if (0..17).contains(&value)));
    }

    #[test]
    fn java_file_constructors_initialize_guest_path_for_path_queries() {
        let registry = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);

        let parent = env.heap.allocate_instance("Ljava/io/File;").unwrap();
        let parent_path = env.new_string_utf("/data/user/0/example").unwrap();
        env.set_object_field(parent, "mStridePath", Value::Object(parent_path)).unwrap();

        let child = env.new_string_utf("cache/data.bin").unwrap();
        let file = env.heap.allocate_instance("Ljava/io/File;").unwrap();
        let constructor = registry.find(
            "Ljava/io/File;", "<init>", "(Ljava/io/File;Ljava/lang/String;)V"
        ).unwrap().clone();
        constructor(&mut env, &[Value::Object(file), Value::Object(parent), Value::Object(child)]).unwrap();

        let get_path = registry.find("Ljava/io/File;", "getPath", "()Ljava/lang/String;").unwrap().clone();
        let path_id = get_path(&mut env, &[Value::Object(file)]).unwrap()
            .and_then(|value| value.as_object()).unwrap();
        assert_eq!(env.get_string_utf(path_id).unwrap(), "/data/user/0/example/cache/data.bin");

        let string_path = env.new_string_utf("/data/user/0/example/files").unwrap();
        let second = env.heap.allocate_instance("Ljava/io/File;").unwrap();
        let string_constructor = registry.find(
            "Ljava/io/File;", "<init>", "(Ljava/lang/String;)V"
        ).unwrap().clone();
        string_constructor(&mut env, &[Value::Object(second), Value::Object(string_path)]).unwrap();
        let second_path = get_path(&mut env, &[Value::Object(second)]).unwrap()
            .and_then(|value| value.as_object()).unwrap();
        assert_eq!(env.get_string_utf(second_path).unwrap(), "/data/user/0/example/files");
    }

    #[test]
    fn jni_registry_prefers_overloaded_long_symbol_before_short_symbol() {
        let mut registry = JniNativeRegistry::new();
        registry.register_symbol("Java_com_example_Native_run", |_env, _args| {
            Ok(Some(Value::Int(1)))
        });
        registry.register_symbol("Java_com_example_Native_run__I", |_env, _args| {
            Ok(Some(Value::Int(2)))
        });

        let long = registry.find("Lcom/example/Native;", "run", "(I)V").unwrap().clone();
        let short = registry.find("Lcom/example/Native;", "run", "()V").unwrap().clone();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        assert_eq!(long(&mut env, &[]).unwrap(), Some(Value::Int(2)));
        assert_eq!(short(&mut env, &[]).unwrap(), Some(Value::Int(1)));
    }

    #[test]
    fn jni_registry_unregisters_exact_bindings_without_touching_overloads() {
        let mut registry = JniNativeRegistry::new();
        let builtin_count = registry.exact_binding_count();
        registry.register("Lcom/example/Native;", "run", "()V", |_env, _args| Ok(None));
        registry.register("Lcom/example/Native;", "run", "(I)V", |_env, _args| Ok(None));
        assert_eq!(registry.exact_binding_count(), builtin_count + 2);
        assert!(registry.unregister("Lcom/example/Native;", "run", "(I)V"));
        assert!(registry.find("Lcom/example/Native;", "run", "()V").is_some());
        assert!(registry.find("Lcom/example/Native;", "run", "(I)V").is_none());
        assert_eq!(registry.exact_binding_count(), builtin_count + 1);
    }

    #[test]
    fn jni_native_registry_invokes_registered_handler() {
        let mut reg = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);

        let handler = reg.find("Ljava/lang/System;", "currentTimeMillis", "()J").unwrap();
        let res = handler(&mut env, &[]).unwrap();
        assert!(matches!(res, Some(Value::Long(ts)) if ts > 0));

        let math_handler = reg.find("Ljava/lang/Math;", "abs", "(I)I").unwrap();
        let math_res = math_handler(&mut env, &[Value::Int(-42)]).unwrap();
        assert_eq!(math_res, Some(Value::Int(42)));
    }

    #[test]
    fn jni_environment_bootstraps_context_identity_from_parsed_manifest() {
        let manifest = ManifestMetadata {
            package_name: Some("com.stride.manifestfixture".to_owned()),
            version_name: None,
            version_code: None,
            min_sdk: Some(23),
            target_sdk: Some(35),
            permissions: Vec::new(),
            application_name: None,
            components: Vec::new(),
            launcher_activity: None,
            screen_orientation: None,
        };
        let registry = JniNativeRegistry::new();
        let get_package_name = registry.find(
            "Landroid/content/Context;",
            "getPackageName",
            "()Ljava/lang/String;",
        ).unwrap().clone();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::from_manifest(&mut heap, &manifest).unwrap();
        let package = match get_package_name(&mut env, &[]).unwrap() {
            Some(Value::Object(id)) => env.get_string_utf(id).unwrap().to_owned(),
            other => panic!("unexpected package name result: {:?}", other),
        };
        assert_eq!(package, "com.stride.manifestfixture");

        let missing_package = ManifestMetadata {
            package_name: None,
            version_name: None,
            version_code: None,
            min_sdk: None,
            target_sdk: None,
            permissions: Vec::new(),
            application_name: None,
            components: Vec::new(),
            launcher_activity: None,
            screen_orientation: None,
        };
        assert!(matches!(
            JniEnv::from_manifest(&mut heap, &missing_package),
            Err(error) if error.contains("missing its package identity")
        ));
    }

    #[test]
    fn context_package_identity_returns_configured_package_and_rejects_missing_identity() {
        let registry = JniNativeRegistry::new();
        let get_package_name = registry.find(
            "Landroid/content/Context;",
            "getPackageName",
            "()Ljava/lang/String;",
        ).unwrap().clone();
        let get_op_package_name = registry.find(
            "Landroid/content/Context;",
            "getOpPackageName",
            "()Ljava/lang/String;",
        ).unwrap().clone();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);

        assert!(get_package_name(&mut env, &[]).unwrap_err().contains("before app package identity"));

        env.set_package_name("com.stride.fixture").unwrap();
        let package = match get_package_name(&mut env, &[]).unwrap() {
            Some(Value::Object(id)) => env.get_string_utf(id).unwrap().to_owned(),
            other => panic!("unexpected package name result: {:?}", other),
        };
        let op_package = match get_op_package_name(&mut env, &[]).unwrap() {
            Some(Value::Object(id)) => env.get_string_utf(id).unwrap().to_owned(),
            other => panic!("unexpected op package name result: {:?}", other),
        };
        assert_eq!(package, "com.stride.fixture");
        assert_eq!(op_package, package);
        assert!(env.set_package_name("com..invalid").is_err());
    }

    #[test]
    fn guest_package_manager_returns_manifest_backed_current_app_package_info() {
        let manifest = ManifestMetadata {
            package_name: Some("com.stride.guestpm".to_owned()),
            version_name: Some("4.2.1".to_owned()),
            version_code: Some(421),
            min_sdk: Some(23),
            target_sdk: Some(35),
            permissions: vec!["android.permission.INTERNET".to_owned()],
            application_name: Some("com.stride.guestpm.App".to_owned()),
            components: vec![
                stride_axml::ManifestComponent {
                    kind: "activity".to_owned(),
                    name: "com.stride.guestpm.MainActivity".to_owned(),
                    exported: Some(true),
                    has_launcher_intent: true,
                    screen_orientation: Some(1),
                },
                stride_axml::ManifestComponent {
                    kind: "service".to_owned(),
                    name: "com.stride.guestpm.SyncService".to_owned(),
                    exported: Some(false),
                    has_launcher_intent: false,
                    screen_orientation: None,
                },
            ],
            launcher_activity: Some("com.stride.guestpm.MainActivity".to_owned()),
            screen_orientation: None,
        };
        let registry = JniNativeRegistry::new();
        let get_package_manager = registry.find(
            "Landroid/content/Context;",
            "getPackageManager",
            "()Landroid/content/pm/PackageManager;",
        ).unwrap().clone();
        let get_package_info = registry.find(
            "Landroid/content/pm/PackageManager;",
            "getPackageInfo",
            "(Ljava/lang/String;I)Landroid/content/pm/PackageInfo;",
        ).unwrap().clone();

        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::from_manifest(&mut heap, &manifest).unwrap();
        let manager_id = match get_package_manager(&mut env, &[]).unwrap() {
            Some(Value::Object(id)) => id,
            other => panic!("unexpected PackageManager result: {:?}", other),
        };
        let requested_name = env.new_string_utf("com.stride.guestpm").unwrap();
        let package_info_id = match get_package_info(
            &mut env,
            &[Value::Object(manager_id), Value::Object(requested_name), Value::Int(0)],
        ).unwrap() {
            Some(Value::Object(id)) => id,
            other => panic!("unexpected PackageInfo result: {:?}", other),
        };

        assert_eq!(
            env.heap.get(package_info_id).unwrap().class_descriptor(),
            "Landroid/content/pm/PackageInfo;"
        );
        let package_name_id = env.get_object_field(package_info_id, "packageName").unwrap().as_object().unwrap();
        assert_eq!(env.get_string_utf(package_name_id).unwrap(), "com.stride.guestpm");
        assert_eq!(env.get_object_field(package_info_id, "versionCode").unwrap(), Value::Int(421));
        assert_eq!(env.get_object_field(package_info_id, "longVersionCode").unwrap(), Value::Long(421));

        let permissions_id = env.get_object_field(package_info_id, "requestedPermissions").unwrap().as_object().unwrap();
        let permission_id = env.heap.get_array_element(permissions_id, 0).unwrap().as_object().unwrap();
        assert_eq!(env.get_string_utf(permission_id).unwrap(), "android.permission.INTERNET");

        let activities_id = env.get_object_field(package_info_id, "activities").unwrap().as_object().unwrap();
        let activity_id = env.heap.get_array_element(activities_id, 0).unwrap().as_object().unwrap();
        assert_eq!(env.get_object_field(activity_id, "exported").unwrap(), Value::Int(1));
        assert_eq!(env.get_object_field(activity_id, "screenOrientation").unwrap(), Value::Int(1));

        let services_id = env.get_object_field(package_info_id, "services").unwrap().as_object().unwrap();
        let service_id = env.heap.get_array_element(services_id, 0).unwrap().as_object().unwrap();
        assert_eq!(env.get_object_field(service_id, "exported").unwrap(), Value::Int(0));

        let application_id = env.get_object_field(package_info_id, "applicationInfo").unwrap().as_object().unwrap();
        assert_eq!(env.get_object_field(application_id, "targetSdkVersion").unwrap(), Value::Int(35));
        let app_class_id = env.get_object_field(application_id, "className").unwrap().as_object().unwrap();
        assert_eq!(env.get_string_utf(app_class_id).unwrap(), "com.stride.guestpm.App");

        let unknown_name = env.new_string_utf("com.other.app").unwrap();
        assert!(get_package_info(
            &mut env,
            &[Value::Object(manager_id), Value::Object(unknown_name), Value::Int(0)],
        ).unwrap_err().contains("NameNotFoundException"));
    }

    #[test]
    fn guest_package_manager_get_application_info_returns_manifest_backed_metadata() {
        let manifest = ManifestMetadata {
            package_name: Some("com.stride.applicationinfo".to_owned()),
            version_name: Some("1.0".to_owned()),
            version_code: Some(10),
            min_sdk: Some(24),
            target_sdk: Some(34),
            permissions: Vec::new(),
            application_name: Some("com.stride.applicationinfo.CustomApp".to_owned()),
            components: Vec::new(),
            launcher_activity: None,
            screen_orientation: None,
        };
        let registry = JniNativeRegistry::new();
        let get_package_manager = registry.find(
            "Landroid/content/Context;",
            "getPackageManager",
            "()Landroid/content/pm/PackageManager;",
        ).unwrap().clone();
        let get_application_info = registry.find(
            "Landroid/content/pm/PackageManager;",
            "getApplicationInfo",
            "(Ljava/lang/String;I)Landroid/content/pm/ApplicationInfo;",
        ).unwrap().clone();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::from_manifest(&mut heap, &manifest).unwrap();
        let manager_id = match get_package_manager(&mut env, &[]).unwrap() {
            Some(Value::Object(id)) => id,
            other => panic!("unexpected PackageManager result: {:?}", other),
        };
        let requested_name = env.new_string_utf("com.stride.applicationinfo").unwrap();
        let application_id = match get_application_info(
            &mut env,
            &[Value::Object(manager_id), Value::Object(requested_name), Value::Int(0)],
        ).unwrap() {
            Some(Value::Object(id)) => id,
            other => panic!("unexpected ApplicationInfo result: {:?}", other),
        };
        assert_eq!(
            env.heap.get(application_id).unwrap().class_descriptor(),
            "Landroid/content/pm/ApplicationInfo;"
        );
        assert_eq!(env.get_object_field(application_id, "minSdkVersion").unwrap(), Value::Int(24));
        assert_eq!(env.get_object_field(application_id, "targetSdkVersion").unwrap(), Value::Int(34));
        let app_class_id = env.get_object_field(application_id, "className").unwrap().as_object().unwrap();
        assert_eq!(env.get_string_utf(app_class_id).unwrap(), "com.stride.applicationinfo.CustomApp");
    }

    #[test]
    fn guest_package_manager_rejects_missing_metadata_and_null_arguments() {
        let registry = JniNativeRegistry::new();
        let get_package_manager = registry.find(
            "Landroid/content/Context;",
            "getPackageManager",
            "()Landroid/content/pm/PackageManager;",
        ).unwrap().clone();
        let get_package_info = registry.find(
            "Landroid/content/pm/PackageManager;",
            "getPackageInfo",
            "(Ljava/lang/String;I)Landroid/content/pm/PackageInfo;",
        ).unwrap().clone();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        env.set_package_name("com.stride.empty").unwrap();
        let manager_id = match get_package_manager(&mut env, &[]).unwrap() {
            Some(Value::Object(id)) => id,
            other => panic!("unexpected PackageManager result: {:?}", other),
        };
        assert!(get_package_info(
            &mut env,
            &[Value::Object(manager_id), Value::Null, Value::Int(0)],
        ).unwrap_err().contains("packageName is null"));
        let requested_name = env.new_string_utf("com.stride.empty").unwrap();
        assert!(get_package_info(
            &mut env,
            &[Value::Object(manager_id), Value::Object(requested_name), Value::Int(0)],
        ).unwrap_err().contains("metadata is unavailable"));
    }

    #[test]
    fn package_manager_builds_guest_launcher_intent_from_manifest() {
        let manifest = ManifestMetadata {
            package_name: Some("com.stride.launcher".to_owned()),
            version_name: Some("1.0".to_owned()),
            version_code: Some(1),
            min_sdk: Some(23),
            target_sdk: Some(35),
            permissions: Vec::new(),
            application_name: None,
            components: vec![stride_axml::ManifestComponent {
                kind: "activity".to_owned(),
                name: "com.stride.launcher.HomeActivity".to_owned(),
                exported: Some(true),
                has_launcher_intent: true,
                screen_orientation: None,
            }],
            launcher_activity: Some("com.stride.launcher.HomeActivity".to_owned()),
            screen_orientation: None,
        };
        let registry = JniNativeRegistry::new();
        let get_manager = registry.find(
            "Landroid/content/Context;", "getPackageManager",
            "()Landroid/content/pm/PackageManager;",
        ).unwrap().clone();
        let get_launch = registry.find(
            "Landroid/content/pm/PackageManager;", "getLaunchIntentForPackage",
            "(Ljava/lang/String;)Landroid/content/Intent;",
        ).unwrap().clone();
        let get_action = registry.find(
            "Landroid/content/Intent;", "getAction", "()Ljava/lang/String;",
        ).unwrap().clone();
        let get_package = registry.find(
            "Landroid/content/Intent;", "getPackage", "()Ljava/lang/String;",
        ).unwrap().clone();
        let get_component = registry.find(
            "Landroid/content/Intent;", "getComponent", "()Landroid/content/ComponentName;",
        ).unwrap().clone();
        let has_category = registry.find(
            "Landroid/content/Intent;", "hasCategory", "(Ljava/lang/String;)Z",
        ).unwrap().clone();
        let component_package = registry.find(
            "Landroid/content/ComponentName;", "getPackageName", "()Ljava/lang/String;",
        ).unwrap().clone();
        let component_class = registry.find(
            "Landroid/content/ComponentName;", "getClassName", "()Ljava/lang/String;",
        ).unwrap().clone();

        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::from_manifest(&mut heap, &manifest).unwrap();
        let manager = get_manager(&mut env, &[]).unwrap().unwrap().as_object().unwrap();
        let requested = env.new_string_utf("com.stride.launcher").unwrap();
        let intent = get_launch(&mut env, &[Value::Object(manager), Value::Object(requested)])
            .unwrap().unwrap().as_object().unwrap();
        let read_string = |env: &JniEnv, value: Value| {
            env.get_string_utf(value.as_object().unwrap()).unwrap().to_owned()
        };

        let action_value = get_action(&mut env, &[Value::Object(intent)]).unwrap().unwrap();
        let package_value = get_package(&mut env, &[Value::Object(intent)]).unwrap().unwrap();
        assert_eq!(read_string(&env, action_value), "android.intent.action.MAIN");
        assert_eq!(read_string(&env, package_value), "com.stride.launcher");
        let launcher_category = env.new_string_utf("android.intent.category.LAUNCHER").unwrap();
        assert_eq!(has_category(&mut env, &[Value::Object(intent), Value::Object(launcher_category)]).unwrap(), Some(Value::Int(1)));
        let component = get_component(&mut env, &[Value::Object(intent)]).unwrap().unwrap().as_object().unwrap();
        let component_package_value = component_package(&mut env, &[Value::Object(component)]).unwrap().unwrap();
        let component_class_value = component_class(&mut env, &[Value::Object(component)]).unwrap().unwrap();
        assert_eq!(read_string(&env, component_package_value), "com.stride.launcher");
        assert_eq!(read_string(&env, component_class_value), "com.stride.launcher.HomeActivity");
    }

    #[test]
    fn package_manager_returns_null_without_launcher_and_rejects_other_packages() {
        let manifest = ManifestMetadata {
            package_name: Some("com.stride.no_launcher".to_owned()),
            version_name: None,
            version_code: None,
            min_sdk: Some(21),
            target_sdk: Some(35),
            permissions: Vec::new(),
            application_name: None,
            components: Vec::new(),
            launcher_activity: None,
            screen_orientation: None,
        };
        let registry = JniNativeRegistry::new();
        let get_manager = registry.find(
            "Landroid/content/Context;", "getPackageManager",
            "()Landroid/content/pm/PackageManager;",
        ).unwrap().clone();
        let get_launch = registry.find(
            "Landroid/content/pm/PackageManager;", "getLaunchIntentForPackage",
            "(Ljava/lang/String;)Landroid/content/Intent;",
        ).unwrap().clone();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::from_manifest(&mut heap, &manifest).unwrap();
        let manager = get_manager(&mut env, &[]).unwrap().unwrap().as_object().unwrap();
        let requested = env.new_string_utf("com.stride.no_launcher").unwrap();
        assert_eq!(get_launch(&mut env, &[Value::Object(manager), Value::Object(requested)]).unwrap(), Some(Value::Null));
        let unknown = env.new_string_utf("com.other.app").unwrap();
        assert!(get_launch(&mut env, &[Value::Object(manager), Value::Object(unknown)]).unwrap_err().contains("NameNotFoundException"));
        assert!(get_launch(&mut env, &[Value::Object(manager), Value::Null]).unwrap_err().contains("packageName is null"));
    }


    #[test]
    fn android_uri_parse_exposes_components_and_intent_data_type_semantics() {
        let registry = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let parse = registry.find("Landroid/net/Uri;", "parse", "(Ljava/lang/String;)Landroid/net/Uri;").unwrap().clone();
        let get_host = registry.find("Landroid/net/Uri;", "getHost", "()Ljava/lang/String;").unwrap().clone();
        let get_path = registry.find("Landroid/net/Uri;", "getPath", "()Ljava/lang/String;").unwrap().clone();
        let get_query = registry.find("Landroid/net/Uri;", "getQuery", "()Ljava/lang/String;").unwrap().clone();
        let intent = env.heap.allocate_instance("Landroid/content/Intent;").unwrap();
        let set_data = registry.find("Landroid/content/Intent;", "setData", "(Landroid/net/Uri;)Landroid/content/Intent;").unwrap().clone();
        let get_data_string = registry.find("Landroid/content/Intent;", "getDataString", "()Ljava/lang/String;").unwrap().clone();
        let set_type = registry.find("Landroid/content/Intent;", "setType", "(Ljava/lang/String;)Landroid/content/Intent;").unwrap().clone();
        let get_type = registry.find("Landroid/content/Intent;", "getType", "()Ljava/lang/String;").unwrap().clone();
        let raw = env.new_string_utf("https://example.com:8443/games/list?sort=recent#top").unwrap();
        let uri = parse(&mut env, &[Value::Object(raw)]).unwrap().unwrap().as_object().unwrap();
        let host = get_host(&mut env, &[Value::Object(uri)]).unwrap().unwrap().as_object().unwrap();
        let path = get_path(&mut env, &[Value::Object(uri)]).unwrap().unwrap().as_object().unwrap();
        let query = get_query(&mut env, &[Value::Object(uri)]).unwrap().unwrap().as_object().unwrap();
        assert_eq!(env.get_string_utf(host).unwrap(), "example.com");
        assert_eq!(env.get_string_utf(path).unwrap(), "/games/list");
        assert_eq!(env.get_string_utf(query).unwrap(), "sort=recent");
        set_data(&mut env, &[Value::Object(intent), Value::Object(uri)]).unwrap();
        let data_string = get_data_string(&mut env, &[Value::Object(intent)]).unwrap().unwrap().as_object().unwrap();
        assert_eq!(env.get_string_utf(data_string).unwrap(), "https://example.com:8443/games/list?sort=recent#top");
        let mime = env.new_string_utf("text/plain").unwrap();
        set_type(&mut env, &[Value::Object(intent), Value::Object(mime)]).unwrap();
        assert_eq!(env.get_object_field(intent, "mData").unwrap(), Value::Null);
        assert_eq!(get_type(&mut env, &[Value::Object(intent)]).unwrap(), Some(Value::Object(mime)));
    }

    #[test]
    fn android_uri_parser_rejects_control_characters_and_handles_opaque_uris() {
        assert!(parse_android_uri("https://example.com/\ninvalid").is_err());
        let mail = parse_android_uri("mailto:hello@example.com").unwrap();
        assert_eq!(mail.scheme.as_deref(), Some("mailto"));
        assert!(mail.absolute);
        assert!(!mail.hierarchical);
        assert_eq!(mail.host, None);
        let content = parse_android_uri("content://com.example.provider/items/4").unwrap();
        assert_eq!(content.authority.as_deref(), Some("com.example.provider"));
        assert_eq!(content.path.as_deref(), Some("/items/4"));
    }

    #[test]
    fn guest_intent_constructors_and_mutators_preserve_component_categories_and_flags() {
        let registry = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let intent = env.heap.allocate_instance("Landroid/content/Intent;").unwrap();
        let constructor = registry.find("Landroid/content/Intent;", "<init>", "(Ljava/lang/String;)V").unwrap().clone();
        let set_package = registry.find("Landroid/content/Intent;", "setPackage", "(Ljava/lang/String;)Landroid/content/Intent;").unwrap().clone();
        let set_class = registry.find("Landroid/content/Intent;", "setClassName", "(Ljava/lang/String;Ljava/lang/String;)Landroid/content/Intent;").unwrap().clone();
        let add_category = registry.find("Landroid/content/Intent;", "addCategory", "(Ljava/lang/String;)Landroid/content/Intent;").unwrap().clone();
        let has_category = registry.find("Landroid/content/Intent;", "hasCategory", "(Ljava/lang/String;)Z").unwrap().clone();
        let add_flags = registry.find("Landroid/content/Intent;", "addFlags", "(I)Landroid/content/Intent;").unwrap().clone();
        let get_flags = registry.find("Landroid/content/Intent;", "getFlags", "()I").unwrap().clone();

        let action = env.new_string_utf("com.stride.OPEN").unwrap();
        constructor(&mut env, &[Value::Object(intent), Value::Object(action)]).unwrap();
        let package = env.new_string_utf("com.stride.fixture").unwrap();
        let class_name = env.new_string_utf("com.stride.fixture.DetailActivity").unwrap();
        assert_eq!(set_package(&mut env, &[Value::Object(intent), Value::Object(package)]).unwrap(), Some(Value::Object(intent)));
        assert_eq!(set_class(&mut env, &[Value::Object(intent), Value::Object(package), Value::Object(class_name)]).unwrap(), Some(Value::Object(intent)));

        let category = env.new_string_utf("com.stride.category.DETAIL").unwrap();
        add_category(&mut env, &[Value::Object(intent), Value::Object(category)]).unwrap();
        add_category(&mut env, &[Value::Object(intent), Value::Object(category)]).unwrap();
        assert_eq!(has_category(&mut env, &[Value::Object(intent), Value::Object(category)]).unwrap(), Some(Value::Int(1)));
        let categories_id = env.get_object_field(intent, "mCategories").unwrap().as_object().unwrap();
        assert_eq!(env.heap.array_length(categories_id).unwrap(), 1);

        add_flags(&mut env, &[Value::Object(intent), Value::Int(0x10)]).unwrap();
        add_flags(&mut env, &[Value::Object(intent), Value::Int(0x20)]).unwrap();
        assert_eq!(get_flags(&mut env, &[Value::Object(intent)]).unwrap(), Some(Value::Int(0x30)));
        let component = env.get_object_field(intent, "mComponent").unwrap().as_object().unwrap();
        let component_package = env.get_object_field(component, "mPackage").unwrap().as_object().unwrap();
        let component_class = env.get_object_field(component, "mClass").unwrap().as_object().unwrap();
        assert_eq!(env.get_string_utf(component_package).unwrap(), "com.stride.fixture");
        assert_eq!(env.get_string_utf(component_class).unwrap(), "com.stride.fixture.DetailActivity");
    }


    #[test]
    fn bundle_remove_clear_size_contains_and_typed_defaults_are_consistent() {
        let registry = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let bundle = env.heap.allocate_instance("Landroid/os/Bundle;").unwrap();
        let key = env.new_string_utf("score").unwrap();
        let title_key = env.new_string_utf("title").unwrap();
        let title = env.new_string_utf("Stride").unwrap();
        let put_int = registry.find("Landroid/content/Intent;", "putExtra", "(Ljava/lang/String;I)Landroid/content/Intent;").unwrap().clone();
        let contains = registry.find("Landroid/os/Bundle;", "containsKey", "(Ljava/lang/String;)Z").unwrap().clone();
        let remove = registry.find("Landroid/os/Bundle;", "remove", "(Ljava/lang/String;)V").unwrap().clone();
        let clear = registry.find("Landroid/os/Bundle;", "clear", "()V").unwrap().clone();
        let size = registry.find("Landroid/os/Bundle;", "size", "()I").unwrap().clone();
        let empty = registry.find("Landroid/os/Bundle;", "isEmpty", "()Z").unwrap().clone();
        let get_int = registry.find("Landroid/os/Bundle;", "getInt", "(Ljava/lang/String;I)I").unwrap().clone();
        let intent = env.heap.allocate_instance("Landroid/content/Intent;").unwrap();
        env.set_object_field(intent, "mExtras", Value::Object(bundle)).unwrap();
        put_int(&mut env, &[Value::Object(intent), Value::Object(key), Value::Int(99)]).unwrap();
        env.set_object_field(bundle, "mStrideExtra:title", Value::Object(title)).unwrap();
        assert_eq!(size(&mut env, &[Value::Object(bundle)]).unwrap(), Some(Value::Int(2)));
        assert_eq!(empty(&mut env, &[Value::Object(bundle)]).unwrap(), Some(Value::Int(0)));
        assert_eq!(contains(&mut env, &[Value::Object(bundle), Value::Object(key)]).unwrap(), Some(Value::Int(1)));
        assert_eq!(get_int(&mut env, &[Value::Object(bundle), Value::Object(key), Value::Int(-7)]).unwrap(), Some(Value::Int(99)));
        remove(&mut env, &[Value::Object(bundle), Value::Object(key)]).unwrap();
        assert_eq!(contains(&mut env, &[Value::Object(bundle), Value::Object(key)]).unwrap(), Some(Value::Int(0)));
        assert_eq!(get_int(&mut env, &[Value::Object(bundle), Value::Object(key), Value::Int(-7)]).unwrap(), Some(Value::Int(-7)));
        clear(&mut env, &[Value::Object(bundle)]).unwrap();
        assert_eq!(size(&mut env, &[Value::Object(bundle)]).unwrap(), Some(Value::Int(0)));
        assert_eq!(empty(&mut env, &[Value::Object(bundle)]).unwrap(), Some(Value::Int(1)));
    }

    #[test]
    fn intent_extras_round_trip_typed_values_and_bundle_access() {
        let registry = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let intent = env.heap.allocate_instance("Landroid/content/Intent;").unwrap();
        let key_text = env.new_string_utf("screen").unwrap();
        let title_key = env.new_string_utf("title").unwrap();
        let bool_key = env.new_string_utf("enabled").unwrap();
        let title = env.new_string_utf("Settings").unwrap();
        let put_string = registry.find("Landroid/content/Intent;", "putExtra", "(Ljava/lang/String;Ljava/lang/String;)Landroid/content/Intent;").unwrap().clone();
        let put_int = registry.find("Landroid/content/Intent;", "putExtra", "(Ljava/lang/String;I)Landroid/content/Intent;").unwrap().clone();
        let put_bool = registry.find("Landroid/content/Intent;", "putExtra", "(Ljava/lang/String;Z)Landroid/content/Intent;").unwrap().clone();
        let get_string = registry.find("Landroid/content/Intent;", "getStringExtra", "(Ljava/lang/String;)Ljava/lang/String;").unwrap().clone();
        let get_int = registry.find("Landroid/content/Intent;", "getIntExtra", "(Ljava/lang/String;I)I").unwrap().clone();
        let get_bool = registry.find("Landroid/content/Intent;", "getBooleanExtra", "(Ljava/lang/String;Z)Z").unwrap().clone();
        let has_extra = registry.find("Landroid/content/Intent;", "hasExtra", "(Ljava/lang/String;)Z").unwrap().clone();
        let get_extras = registry.find("Landroid/content/Intent;", "getExtras", "()Landroid/os/Bundle;").unwrap().clone();
        let bundle_get_int = registry.find("Landroid/os/Bundle;", "getInt", "(Ljava/lang/String;)I").unwrap().clone();

        put_string(&mut env, &[Value::Object(intent), Value::Object(title_key), Value::Object(title)]).unwrap();
        put_int(&mut env, &[Value::Object(intent), Value::Object(key_text), Value::Int(3)]).unwrap();
        put_bool(&mut env, &[Value::Object(intent), Value::Object(bool_key), Value::Int(1)]).unwrap();
        let stored_title = get_string(&mut env, &[Value::Object(intent), Value::Object(title_key)]).unwrap().unwrap();
        assert_eq!(env.get_string_utf(stored_title.as_object().unwrap()).unwrap(), "Settings");
        assert_eq!(get_int(&mut env, &[Value::Object(intent), Value::Object(key_text), Value::Int(-1)]).unwrap(), Some(Value::Int(3)));
        assert_eq!(get_bool(&mut env, &[Value::Object(intent), Value::Object(bool_key), Value::Int(0)]).unwrap(), Some(Value::Int(1)));
        assert_eq!(has_extra(&mut env, &[Value::Object(intent), Value::Object(title_key)]).unwrap(), Some(Value::Int(1)));

        let bundle = get_extras(&mut env, &[Value::Object(intent)]).unwrap().unwrap().as_object().unwrap();
        assert_eq!(bundle_get_int(&mut env, &[Value::Object(bundle), Value::Object(key_text)]).unwrap(), Some(Value::Int(3)));
        let missing = env.new_string_utf("missing").unwrap();
        assert_eq!(get_int(&mut env, &[Value::Object(intent), Value::Object(missing), Value::Int(77)]).unwrap(), Some(Value::Int(77)));
        assert_eq!(has_extra(&mut env, &[Value::Object(intent), Value::Object(missing)]).unwrap(), Some(Value::Int(0)));
    }

    #[test]
    fn context_files_and_cache_directories_return_guest_file_paths() {
        let registry = JniNativeRegistry::new();
        let files_dir = registry.find(
            "Landroid/content/Context;",
            "getFilesDir",
            "()Ljava/io/File;",
        ).unwrap().clone();
        let cache_dir = registry.find(
            "Landroid/content/Context;",
            "getCacheDir",
            "()Ljava/io/File;",
        ).unwrap().clone();
        let get_path = registry.find(
            "Ljava/io/File;",
            "getPath",
            "()Ljava/lang/String;",
        ).unwrap().clone();
        let get_absolute_path = registry.find(
            "Ljava/io/File;",
            "getAbsolutePath",
            "()Ljava/lang/String;",
        ).unwrap().clone();

        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        assert!(files_dir(&mut env, &[]).unwrap_err().contains("before app package identity"));
        env.set_package_name("com.stride.storage").unwrap();

        let files_id = match files_dir(&mut env, &[]).unwrap() {
            Some(Value::Object(id)) => id,
            other => panic!("unexpected files directory result: {:?}", other),
        };
        let cache_id = match cache_dir(&mut env, &[]).unwrap() {
            Some(Value::Object(id)) => id,
            other => panic!("unexpected cache directory result: {:?}", other),
        };
        let read_path = |env: &mut JniEnv, handler: &NativeHandler, file_id| {
            match handler(env, &[Value::Object(file_id)]).unwrap() {
                Some(Value::Object(id)) => env.get_string_utf(id).unwrap().to_owned(),
                other => panic!("unexpected File path result: {:?}", other),
            }
        };
        assert_eq!(read_path(&mut env, &get_path, files_id), "/data/data/com.stride.storage/files");
        assert_eq!(read_path(&mut env, &get_absolute_path, files_id), "/data/data/com.stride.storage/files");
        assert_eq!(read_path(&mut env, &get_path, cache_id), "/data/data/com.stride.storage/cache");
    }

    #[test]
    fn context_additional_directories_and_file_metadata_methods_are_consistent() {
        let registry = JniNativeRegistry::new();
        let get_no_backup = registry.find(
            "Landroid/content/Context;", "getNoBackupFilesDir", "()Ljava/io/File;",
        ).unwrap().clone();
        let get_code_cache = registry.find(
            "Landroid/content/Context;", "getCodeCacheDir", "()Ljava/io/File;",
        ).unwrap().clone();
        let get_name = registry.find("Ljava/io/File;", "getName", "()Ljava/lang/String;").unwrap().clone();
        let get_parent = registry.find("Ljava/io/File;", "getParent", "()Ljava/lang/String;").unwrap().clone();
        let is_absolute = registry.find("Ljava/io/File;", "isAbsolute", "()Z").unwrap().clone();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        env.set_package_name("com.stride.paths").unwrap();

        let no_backup_id = match get_no_backup(&mut env, &[]).unwrap() {
            Some(Value::Object(id)) => id,
            other => panic!("unexpected no-backup directory: {:?}", other),
        };
        let code_cache_id = match get_code_cache(&mut env, &[]).unwrap() {
            Some(Value::Object(id)) => id,
            other => panic!("unexpected code-cache directory: {:?}", other),
        };
        let path_for = |env: &JniEnv, file_id| {
            let path_id = env.get_object_field(file_id, "mStridePath").unwrap().as_object().unwrap();
            env.get_string_utf(path_id).unwrap().to_owned()
        };
        assert_eq!(path_for(&env, no_backup_id), "/data/data/com.stride.paths/no_backup");
        assert_eq!(path_for(&env, code_cache_id), "/data/data/com.stride.paths/code_cache");
        let name_id = match get_name(&mut env, &[Value::Object(no_backup_id)]).unwrap() {
            Some(Value::Object(id)) => id,
            other => panic!("unexpected File.getName result: {:?}", other),
        };
        assert_eq!(env.get_string_utf(name_id).unwrap(), "no_backup");
        let parent_id = match get_parent(&mut env, &[Value::Object(no_backup_id)]).unwrap() {
            Some(Value::Object(id)) => id,
            other => panic!("unexpected File.getParent result: {:?}", other),
        };
        assert_eq!(env.get_string_utf(parent_id).unwrap(), "/data/data/com.stride.paths");
        assert_eq!(is_absolute(&mut env, &[Value::Object(code_cache_id)]).unwrap(), Some(Value::Int(1)));
    }

    #[test]
    fn system_clock_uptime_is_monotonic_and_not_wall_clock_epoch_time() {
        let registry = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let uptime = registry.find("Landroid/os/SystemClock;", "uptimeMillis", "()J").unwrap().clone();
        let wall_clock = registry.find("Ljava/lang/System;", "currentTimeMillis", "()J").unwrap().clone();

        let first = match uptime(&mut env, &[]).unwrap() {
            Some(Value::Long(value)) => value,
            other => panic!("unexpected uptime result: {:?}", other),
        };
        let wall = match wall_clock(&mut env, &[]).unwrap() {
            Some(Value::Long(value)) => value,
            other => panic!("unexpected wall-clock result: {:?}", other),
        };
        let second = match uptime(&mut env, &[]).unwrap() {
            Some(Value::Long(value)) => value,
            other => panic!("unexpected uptime result: {:?}", other),
        };

        assert!(first >= 0);
        assert!(second >= first);
        assert!(second < wall);
    }

    #[test]
    fn framework_signature_fallback_requires_unique_exact_match() {
        let mut reg = JniNativeRegistry::new();
        reg.register("Landroid/app/Activity;", "getWindow", "()Landroid/view/Window;",
            |_env, _args| Ok(None));
        assert!(reg.find_unique_framework_signature("getWindow", "()Landroid/view/Window;").is_some());
        assert!(reg.find_unique_framework_signature("getWindow", "()V").is_none());

        reg.register("Landroid/view/View;", "getWindow", "()Landroid/view/Window;",
            |_env, _args| Ok(None));
        assert!(reg.find_unique_framework_signature("getWindow", "()Landroid/view/Window;").is_none());
    }

    #[test]
    fn motion_event_accessors_return_host_queued_action_and_coordinates() {
        let registry = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let event = env.heap.allocate_instance("Landroid/view/MotionEvent;").unwrap();
        env.set_object_field(event, "action", Value::Int(0x105)).unwrap();
        env.set_object_field(event, "x", Value::Float(435.75)).unwrap();
        env.set_object_field(event, "y", Value::Float(1287.5)).unwrap();
        env.set_object_field(event, "pressure", Value::Float(0.75)).unwrap();

        let action = registry.find("Landroid/view/MotionEvent;", "getAction", "()I").unwrap().clone();
        let masked = registry.find("Landroid/view/MotionEvent;", "getActionMasked", "()I").unwrap().clone();
        let x = registry.find("Landroid/view/MotionEvent;", "getX", "()F").unwrap().clone();
        let y = registry.find("Landroid/view/MotionEvent;", "getY", "()F").unwrap().clone();
        let indexed_y = registry.find("Landroid/view/MotionEvent;", "getY", "(I)F").unwrap().clone();
        let pressure = registry.find("Landroid/view/MotionEvent;", "getPressure", "()F").unwrap().clone();

        assert_eq!(action(&mut env, &[Value::Object(event)]).unwrap(), Some(Value::Int(0x105)));
        assert_eq!(masked(&mut env, &[Value::Object(event)]).unwrap(), Some(Value::Int(5)));
        assert_eq!(x(&mut env, &[Value::Object(event)]).unwrap(), Some(Value::Float(435.75)));
        assert_eq!(y(&mut env, &[Value::Object(event)]).unwrap(), Some(Value::Float(1287.5)));
        assert_eq!(indexed_y(&mut env, &[Value::Object(event), Value::Int(0)]).unwrap(), Some(Value::Float(1287.5)));
        assert_eq!(pressure(&mut env, &[Value::Object(event)]).unwrap(), Some(Value::Float(0.75)));
    }

    #[test]
    fn jni_local_frame_management() {
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);

        env.push_local_frame(16);
        let s = env.new_string_utf("temporary").unwrap();
        assert_eq!(env.local_refs.len(), 1);
        assert_eq!(env.get_string_utf(s).unwrap(), "temporary");

        env.pop_local_frame();
        assert_eq!(env.local_refs.len(), 0);
    }
    #[test]
    fn local_reference_delete_and_gc_roots_are_scoped_correctly() {
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let first = env.new_string_utf("first").unwrap();
        let second = env.new_string_utf("second").unwrap();
        assert_eq!(env.local_reference_roots(), vec![first, second]);
        env.delete_local_ref(first).unwrap();
        assert_eq!(env.local_reference_roots(), vec![second]);
        assert!(env.delete_local_ref(first).is_err());
        let roots = env.local_reference_roots();
        let report = env.heap.collect_garbage(&roots);
        assert_eq!(report.objects_after, 1);
        assert!(env.heap.contains(second));
        assert!(!env.heap.contains(first));
    }

    #[test]
    fn pop_local_frame_preserves_only_the_requested_result_reference() {
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let outer = env.new_string_utf("outer").unwrap();
        env.try_push_local_frame(4).unwrap();
        let temporary = env.new_string_utf("temporary").unwrap();
        let result = env.new_string_utf("result").unwrap();
        assert_eq!(env.pop_local_frame_with_result(Some(result)).unwrap(), Some(result));
        assert_eq!(env.local_refs, vec![outer, result]);
        assert!(env.heap.contains(temporary));
        assert_eq!(env.get_string_utf(result).unwrap(), "result");
    }

    #[test]
    fn local_frame_operations_reject_invalid_state_and_handles() {
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        assert!(env.pop_local_frame_with_result(None).is_err());
        assert!(env.new_local_ref(999).is_err());
        env.try_push_local_frame(1).unwrap();
        assert!(env.pop_local_frame_with_result(Some(999)).is_err());
        // A failed pop must leave both frame and references unchanged.
        assert_eq!(env.local_frames.len(), 1);
        assert!(env.pop_local_frame_with_result(None).is_ok());
        assert!(env.local_frames.is_empty());
    }

    #[test]
    fn null_local_reference_matches_jni_null_semantics() {
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        assert_eq!(env.new_local_ref(0).unwrap(), 0);
        assert!(env.local_refs.is_empty());
        assert!(env.delete_local_ref(0).is_ok());
    }

    #[test]
    fn global_references_survive_local_frame_pop_and_are_gc_roots() {
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let global = env.new_string_utf("global").unwrap();
        env.new_global_ref(global).unwrap();
        env.try_push_local_frame(2).unwrap();
        let temporary = env.new_string_utf("temporary").unwrap();
        env.pop_local_frame_with_result(None).unwrap();
        assert_eq!(env.local_refs, vec![global]);
        assert_eq!(env.global_reference_roots(), vec![global]);
        assert_eq!(env.strong_reference_roots(), vec![global]);
        env.delete_local_ref(global).unwrap();
        assert_eq!(env.strong_reference_roots(), vec![global]);
        env.delete_global_ref(global).unwrap();
        assert!(env.strong_reference_roots().is_empty());
        assert!(env.heap.contains(temporary));
    }

    #[test]
    fn guest_reference_tokens_enforce_local_global_and_weak_lifetimes() {
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let object = env.new_string_utf("guest-object").unwrap();
        let local = env.new_guest_local_ref(object).unwrap();
        let global = env.new_guest_global_ref(object).unwrap();
        let weak = env.new_guest_weak_global_ref(object).unwrap();
        assert_ne!(local, object as u64);
        assert_eq!(env.resolve_guest_ref(local).unwrap(), Some(object));
        assert!(env.guest_references.is_same_object(local, global).unwrap());
        env.guest_references.delete_local(local).unwrap();
        assert!(env.resolve_guest_ref(local).is_err());
        assert_eq!(env.guest_references.strong_roots(env.heap), vec![object]);
        env.guest_references.delete_global(global).unwrap();
        assert!(env.guest_references.strong_roots(env.heap).is_empty());
        assert_eq!(env.guest_references.resolve(weak).unwrap(), Some(object));
    }

    #[test]
    fn guest_reference_clone_delete_and_same_object_follow_jni_rules() {
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let object = env.new_string_utf("same").unwrap();
        let first = env.new_guest_local_ref(object).unwrap();
        let second = env.new_guest_local_ref_from_handle(first).unwrap();
        assert_ne!(first, second);
        assert!(env.guest_refs_are_same(first, second).unwrap());
        let global = env.new_guest_global_ref_from_handle(first).unwrap();
        env.delete_guest_local_ref(first).unwrap();
        assert_eq!(env.resolve_guest_ref(second).unwrap(), Some(object));
        assert_eq!(env.resolve_guest_ref(global).unwrap(), Some(object));
        env.delete_guest_global_ref(global).unwrap();
        env.delete_guest_local_ref(second).unwrap();
        assert!(env.guest_refs_are_same(0, 0).unwrap());
        assert!(env.new_guest_local_ref_from_handle(0).unwrap() == 0);
    }

    #[test]
    fn guest_local_frame_pop_reissues_result_in_parent_frame() {
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let outer_object = env.new_string_utf("outer").unwrap();
        let inner_object = env.new_string_utf("inner").unwrap();
        let outer = env.new_guest_local_ref(outer_object).unwrap();
        env.guest_references.push_local_frame(3).unwrap();
        let inner = env.new_guest_local_ref(inner_object).unwrap();
        let preserved = env.pop_guest_local_frame(inner).unwrap();
        assert_eq!(env.resolve_guest_ref(outer).unwrap(), Some(outer_object));
        assert_eq!(env.resolve_guest_ref(inner), Err(format!("JNI opaque reference handle {inner} is invalid")));
        assert_eq!(env.resolve_guest_ref(preserved).unwrap(), Some(inner_object));
        assert_eq!(env.guest_references.local_frame_depth(), 1);
    }

    #[test]
    fn guest_weak_references_do_not_become_strong_gc_roots() {
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let object = env.new_string_utf("weak").unwrap();
        let weak = env.new_guest_weak_global_ref(object).unwrap();
        assert!(env.guest_references.strong_roots(env.heap).is_empty());
        let report = env.heap.collect_garbage(&[]);
        assert_eq!(report.objects_after, 0);
        assert_eq!(env.guest_references.prune_collected_weak_refs(env.heap), 1);
        assert_eq!(env.guest_references.resolve(weak).unwrap(), None);
        env.guest_references.delete_weak_global(weak).unwrap();
    }

    #[test]
    fn stale_weak_reference_promotes_to_null_but_stale_strong_reference_errors() {
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let weak_object = env.heap.allocate_string("weak-only").unwrap();
        let strong_object = env.heap.allocate_string("strong-unrooted").unwrap();
        let weak = env.new_guest_weak_global_ref(weak_object).unwrap();
        let strong = env.new_guest_local_ref(strong_object).unwrap();

        // Exercise a collector call that bypasses JniEnv's post-GC weak pruning.
        env.heap.collect_garbage(&[]);

        assert_eq!(env.resolve_guest_ref(weak).unwrap(), None);
        assert_eq!(env.new_guest_local_ref_from_handle(weak).unwrap(), 0);
        assert!(env.guest_refs_are_same(weak, 0).unwrap());
        assert!(env.resolve_guest_ref(strong).is_err());
        env.delete_guest_weak_global_ref(weak).unwrap();
    }

    #[test]
    fn jni_aware_collection_keeps_all_strong_roots_and_clears_weak_refs() {
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);

        let local_root = env.new_string_utf("local-root").unwrap();
        let global_root = env.heap.allocate_string("global-root").unwrap();
        env.new_global_ref(global_root).unwrap();
        let guest_local_root = env.heap.allocate_string("guest-local-root").unwrap();
        env.new_guest_local_ref(guest_local_root).unwrap();
        let guest_global_root = env.heap.allocate_string("guest-global-root").unwrap();
        env.new_guest_global_ref(guest_global_root).unwrap();
        let weak_only = env.heap.allocate_string("weak-only").unwrap();
        let weak = env.new_guest_weak_global_ref(weak_only).unwrap();
        let caller_root = env.heap.allocate_string("caller-root").unwrap();

        let report = env.collect_garbage(&[caller_root]);

        assert_eq!(report.objects_before, 6);
        assert_eq!(report.objects_after, 5);
        assert!(env.heap.contains(local_root));
        assert!(env.heap.contains(global_root));
        assert!(env.heap.contains(guest_local_root));
        assert!(env.heap.contains(guest_global_root));
        assert!(env.heap.contains(caller_root));
        assert!(!env.heap.contains(weak_only));
        assert_eq!(env.resolve_guest_ref(weak).unwrap(), None);
        assert_eq!(env.guest_references.prune_collected_weak_refs(env.heap), 0);
        env.delete_guest_weak_global_ref(weak).unwrap();
        assert!(env.guest_references.resolve(weak).is_err());
    }

    #[test]
    fn strong_jni_root_snapshot_is_sorted_and_deduplicated() {
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let object = env.new_string_utf("shared-root").unwrap();
        env.new_global_ref(object).unwrap();
        env.new_guest_global_ref(object).unwrap();

        assert_eq!(env.all_strong_reference_roots(), vec![object]);
    }

    #[test]
    fn calculator_string_and_double_core_bridges_execute() {
        let mut registry = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let left = env.new_string_utf("12").unwrap();
        let right = env.new_string_utf("3").unwrap();

        let equals = registry.find(
            "Ljava/lang/String;", "equals", "(Ljava/lang/Object;)Z",
        ).unwrap();
        assert_eq!(equals(&mut env, &[Value::Object(left), Value::Object(left)]).unwrap(), Some(Value::Int(1)));

        let concat = registry.find(
            "Ljava/lang/String;", "concat", "(Ljava/lang/String;)Ljava/lang/String;",
        ).unwrap();
        let combined = concat(&mut env, &[Value::Object(left), Value::Object(right)]).unwrap()
            .and_then(|value| value.as_object()).unwrap();
        assert_eq!(env.get_string_utf(combined).unwrap(), "123");

        let substring = registry.find(
            "Ljava/lang/String;", "substring", "(II)Ljava/lang/String;",
        ).unwrap();
        let middle = substring(&mut env, &[Value::Object(combined), Value::Int(1), Value::Int(2)])
            .unwrap().and_then(|value| value.as_object()).unwrap();
        assert_eq!(env.get_string_utf(middle).unwrap(), "2");

        let parse = registry.find(
            "Ljava/lang/Double;", "parseDouble", "(Ljava/lang/String;)D",
        ).unwrap();
        assert_eq!(parse(&mut env, &[Value::Object(combined)]).unwrap(), Some(Value::Double(123.0)));

        let stringify = registry.find(
            "Ljava/lang/String;", "valueOf", "(D)Ljava/lang/String;",
        ).unwrap();
        let rendered = stringify(&mut env, &[Value::Double(2.5)]).unwrap()
            .and_then(|value| value.as_object()).unwrap();
        assert_eq!(env.get_string_utf(rendered).unwrap(), "2.5");

        let value_of_long = registry.find(
            "Ljava/lang/String;", "valueOf", "(J)Ljava/lang/String;",
        ).unwrap();
        let integer_text = value_of_long(&mut env, &[Value::Long(-42)]).unwrap()
            .and_then(|value| value.as_object()).unwrap();
        assert_eq!(env.get_string_utf(integer_text).unwrap(), "-42");

        let abs_double = registry.find("Ljava/lang/Math;", "abs", "(D)D").unwrap();
        assert_eq!(abs_double(&mut env, &[Value::Double(-4.5)]).unwrap(), Some(Value::Double(4.5)));
        let rint = registry.find("Ljava/lang/Math;", "rint", "(D)D").unwrap();
        assert_eq!(rint(&mut env, &[Value::Double(2.5)]).unwrap(), Some(Value::Double(2.0)));
        let is_nan = registry.find("Ljava/lang/Double;", "isNaN", "(D)Z").unwrap();
        assert_eq!(is_nan(&mut env, &[Value::Double(f64::NAN)]).unwrap(), Some(Value::Int(1)));
        let is_infinite = registry.find("Ljava/lang/Double;", "isInfinite", "(D)Z").unwrap();
        assert_eq!(is_infinite(&mut env, &[Value::Double(f64::INFINITY)]).unwrap(), Some(Value::Int(1)));
        let is_empty = registry.find("Ljava/lang/String;", "isEmpty", "()Z").unwrap();
        let empty = env.new_string_utf("").unwrap();
        assert_eq!(is_empty(&mut env, &[Value::Object(empty)]).unwrap(), Some(Value::Int(1)));
    }

    #[test]
    fn calculator_string_builder_and_result_formatting_bridges_work_end_to_end() {
        let registry = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);

        let builder = env.heap.allocate_instance("Ljava/lang/StringBuilder;").unwrap();
        let initial = env.new_string_utf("12").unwrap();
        let constructor = registry.find("Ljava/lang/StringBuilder;", "<init>", "(Ljava/lang/String;)V").unwrap().clone();
        constructor(&mut env, &[Value::Object(builder), Value::Object(initial)]).unwrap();
        let suffix = env.new_string_utf("3").unwrap();
        let append = registry.find("Ljava/lang/StringBuilder;", "append", "(Ljava/lang/String;)Ljava/lang/StringBuilder;").unwrap().clone();
        assert_eq!(append(&mut env, &[Value::Object(builder), Value::Object(suffix)]).unwrap(), Some(Value::Object(builder)));
        let to_string = registry.find("Ljava/lang/StringBuilder;", "toString", "()Ljava/lang/String;").unwrap().clone();
        let result = to_string(&mut env, &[Value::Object(builder)]).unwrap().and_then(|value| value.as_object()).unwrap();
        assert_eq!(env.get_string_utf(result).unwrap(), "123");

        let boxed = registry.find("Ljava/lang/Double;", "valueOf", "(D)Ljava/lang/Double;").unwrap().clone();
        let boxed_value = boxed(&mut env, &[Value::Double(12.5)]).unwrap().and_then(|value| value.as_object()).unwrap();
        let args = env.heap.allocate_array("[Ljava/lang/Object;", 1).unwrap();
        env.heap.set_array_element(args, 0, Value::Object(boxed_value)).unwrap();
        let format = env.new_string_utf("%.8g").unwrap();
        let format_call = registry.find("Ljava/lang/String;", "format", "(Ljava/util/Locale;Ljava/lang/String;[Ljava/lang/Object;)Ljava/lang/String;").unwrap().clone();
        let rendered = format_call(&mut env, &[Value::Null, Value::Object(format), Value::Object(args)])
            .unwrap().and_then(|value| value.as_object()).unwrap();
        assert_eq!(env.get_string_utf(rendered).unwrap(), "12.500000");
    }

    #[test]
    fn reflect_array_new_instance_builds_multidimensional_managed_arrays() {
        let registry = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let component = env.heap.allocate_instance("Ljava/lang/Class;").unwrap();
        let descriptor = env.new_string_utf("I").unwrap();
        env.set_object_field(
            component, "__stride_represented_class_descriptor", Value::Object(descriptor)
        ).unwrap();
        let dimensions = env.new_int_array(2).unwrap();
        env.heap.set_array_element(dimensions, 0, Value::Int(2)).unwrap();
        env.heap.set_array_element(dimensions, 1, Value::Int(3)).unwrap();
        let new_instance = registry.find(
            "Ljava/lang/reflect/Array;",
            "newInstance",
            "(Ljava/lang/Class;[I)Ljava/lang/Object;",
        ).unwrap().clone();
        let outer = new_instance(
            &mut env, &[Value::Object(component), Value::Object(dimensions)]
        ).unwrap().and_then(|value| value.as_object()).unwrap();
        assert_eq!(env.heap.get(outer).unwrap().class_descriptor(), "[[I");
        assert_eq!(env.array_length(outer).unwrap(), 2);
        let inner = env.heap.get_array_element(outer, 0).unwrap().as_object().unwrap();
        assert_eq!(env.heap.get(inner).unwrap().class_descriptor(), "[I");
        assert_eq!(env.array_length(inner).unwrap(), 3);
    }

    #[test]
    fn reflect_array_new_instance_rejects_negative_dimensions() {
        let registry = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let component = env.heap.allocate_instance("Ljava/lang/Class;").unwrap();
        let descriptor = env.new_string_utf("Ljava/lang/String;").unwrap();
        env.set_object_field(
            component, "__stride_represented_class_descriptor", Value::Object(descriptor)
        ).unwrap();
        let dimensions = env.new_int_array(1).unwrap();
        env.heap.set_array_element(dimensions, 0, Value::Int(-1)).unwrap();
        let new_instance = registry.find(
            "Ljava/lang/reflect/Array;",
            "newInstance",
            "(Ljava/lang/Class;[I)Ljava/lang/Object;",
        ).unwrap().clone();
        assert!(new_instance(
            &mut env, &[Value::Object(component), Value::Object(dimensions)]
        ).is_err());
    }


    #[test]
    fn stack_trace_element_accessors_read_guest_frame_fields() {
        let registry = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let frame = env.heap.allocate_instance("Ljava/lang/StackTraceElement;").unwrap();
        let class_name = env.new_string_utf("example.MainActivity").unwrap();
        let method_name = env.new_string_utf("onCreate").unwrap();
        env.set_object_field(frame, "declaringClass", Value::Object(class_name)).unwrap();
        env.set_object_field(frame, "methodName", Value::Object(method_name)).unwrap();
        env.set_object_field(frame, "fileName", Value::Null).unwrap();
        env.set_object_field(frame, "lineNumber", Value::Int(-1)).unwrap();

        let get_class = registry.find(
            "Ljava/lang/StackTraceElement;", "getClassName", "()Ljava/lang/String;"
        ).unwrap().clone();
        let get_method = registry.find(
            "Ljava/lang/StackTraceElement;", "getMethodName", "()Ljava/lang/String;"
        ).unwrap().clone();
        let get_line = registry.find(
            "Ljava/lang/StackTraceElement;", "getLineNumber", "()I"
        ).unwrap().clone();
        assert_eq!(get_class(&mut env, &[Value::Object(frame)]).unwrap(), Some(Value::Object(class_name)));
        assert_eq!(get_method(&mut env, &[Value::Object(frame)]).unwrap(), Some(Value::Object(method_name)));
        assert_eq!(get_line(&mut env, &[Value::Object(frame)]).unwrap(), Some(Value::Int(-1)));
    }


    #[test]
    fn activity_request_window_feature_resolves_and_tracks_guest_state() {
        let registry = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let activity = env.heap.allocate_instance("Lcom/unity3d/player/UnityPlayerActivity;").unwrap();

        let request = registry.find_unique_framework_signature(
            "requestWindowFeature", "(I)Z",
        ).unwrap().clone();
        assert_eq!(
            request(&mut env, &[Value::Object(activity), Value::Int(1)]).unwrap(),
            Some(Value::Int(1)),
        );
        assert_eq!(
            env.get_object_field(activity, "__stride_window_feature_mask").unwrap(),
            Value::Int(1 << 1),
        );
        assert_eq!(
            request(&mut env, &[Value::Object(activity), Value::Int(8)]).unwrap(),
            Some(Value::Int(1)),
        );
        assert_eq!(
            env.get_object_field(activity, "__stride_window_feature_mask").unwrap(),
            Value::Int((1 << 1) | (1 << 8)),
        );
    }


}
