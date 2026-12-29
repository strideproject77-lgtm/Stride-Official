//! Comprehensive ART-compatible Dalvik virtual machine interpreter.
//!
//! Supports DEX versions 035-041, comprehensive integer, wide, floating point,
//! and object opcodes, arrays, switches, exceptions, field storage, and method invokes.

use std::collections::HashMap;
use std::sync::Arc;
use crate::types::{
    Value, RegisterFile, int_to_long, int_to_float, int_to_double, long_to_int,
    long_to_float, long_to_double, float_to_int, float_to_long, float_to_double,
    double_to_int, double_to_long, double_to_float, int_to_byte, int_to_char,
    int_to_short, cmp_long, cmpl_float, cmpg_float, cmpl_double, cmpg_double,
};
use crate::heap::ManagedHeap;
use crate::hierarchy::ClassHierarchy;
use crate::exceptions::{TryBlock, ThrownException, RuntimeStackTrace};
use crate::sync::MonitorTable;
use crate::jni::JniNativeRegistry;
use stride_dex_inspector::classes::{BootstrapValue, ClassInventory, FieldReference, MethodReference, ResolvedCallSite, ResolvedMethodHandle};
use crate::diagnostics::{DiagnosticSeverity, RuntimeDiagnostics};

/// Lightweight bridge for AppCompatActivity-based games whose actual UI is
/// supplied by Stride's Activity/View/Canvas host. It deliberately bypasses
/// AppCompat's decor/fragment/lifecycle delegate machinery, while preserving
/// the app-owned lifecycle callbacks and routing content installation and
/// resource access to the real Android compatibility bridges.
/// `STRIDE_TRACE_CALLS` is read once; an environment lookup per native call is far too slow.
/// Small multiplicative hasher (FxHash-style) for the interpreter's integer-keyed caches, where
/// SipHash dominated the per-call cost. Keys are never attacker-controlled hash-flooding input.
#[derive(Default, Clone, Copy)]
pub struct FastHasher(u64);

impl std::hash::Hasher for FastHasher {
    fn finish(&self) -> u64 { self.0 }
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(word));
        }
    }
    fn write_u8(&mut self, value: u8) { self.write_u64(value as u64); }
    fn write_u16(&mut self, value: u16) { self.write_u64(value as u64); }
    fn write_u32(&mut self, value: u32) { self.write_u64(value as u64); }
    fn write_usize(&mut self, value: usize) { self.write_u64(value as u64); }
    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

pub type FastBuild = std::hash::BuildHasherDefault<FastHasher>;

fn reflected_framework_static_field(
    descriptor: &str,
    field_name: &str,
) -> Option<(String, String, u32, bool)> {
    let value = crate::framework_core::framework_static(descriptor, field_name)?;
    let field_type = match value {
        Value::Int(_) => "I",
        Value::Long(_) => "J",
        Value::Float(_) => "F",
        Value::Double(_) => "D",
        Value::Object(_) | Value::Null => "Ljava/lang/Object;",
    };
    Some((descriptor.to_owned(), field_type.to_owned(), 0x0019, true))
}

fn trace_calls_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("STRIDE_TRACE_CALLS").is_some())
}

fn should_force_registered_framework_bridge(class: &str, name: &str, prototype: &str) -> bool {
    (class == "Landroidx/core/content/res/ResourcesCompat;"
        && name == "getDrawable"
        && matches!(
            prototype,
            "(Landroid/content/res/Resources;ILandroid/content/res/Resources$Theme;)Landroid/graphics/drawable/Drawable;"
                | "(Landroid/content/res/Resources;I)Landroid/graphics/drawable/Drawable;"
        ))
        || (class == "Lcom/google/android/gms/auth/api/signin/GoogleSignIn;"
            && name == "getLastSignedInAccount"
            && prototype == "(Landroid/content/Context;)Lcom/google/android/gms/auth/api/signin/GoogleSignInAccount;")
}

fn is_obfuscated_fragment_activity(hierarchy: &ClassHierarchy, owner: &str) -> bool {
    // R8 can rename FragmentActivity itself (for example androidx.fragment.app.j).
    // Restrict this fallback to the fragment package and prove the inheritance
    // chain reaches ComponentActivity; ordinary Fragment subclasses must not match.
    if !owner.starts_with("Landroidx/fragment/app/")
        || owner == "Landroidx/fragment/app/FragmentActivity;"
        || owner == "Landroidx/fragment/app/Fragment;"
    {
        return false;
    }

    let mut current = owner;
    for _ in 0..24 {
        let Some(superclass) = hierarchy.get_class(current)
            .and_then(|class| class.superclass_descriptor.as_deref())
            .or_else(|| crate::framework_core::framework_superclass(current))
        else {
            return false;
        };
        if superclass == "Landroidx/activity/ComponentActivity;"
            || superclass == "Landroidx/core/app/ComponentActivity;"
        {
            return true;
        }
        if superclass == "Ljava/lang/Object;" {
            return false;
        }
        current = superclass;
    }
    false
}

fn dispatch_appcompat_activity_shim(
    heap: &mut ManagedHeap,
    jni: &JniNativeRegistry,
    hierarchy: &ClassHierarchy,
    owner: &str,
    name: &str,
    prototype: &str,
    args: &[Value],
) -> Result<Option<Option<Value>>, String> {
    let support_v7_owner = owner.starts_with("Landroid/support/v7/app/");
    let compat_owner = support_v7_owner || is_obfuscated_fragment_activity(hierarchy, owner) || matches!(
        owner,
        "Landroidx/appcompat/app/AppCompatActivity;"
            | "Landroidx/fragment/app/FragmentActivity;"
            | "Landroidx/activity/ComponentActivity;"
            | "Landroidx/core/app/ComponentActivity;"
    );
    if !compat_owner { return Ok(None); }

    let no_op = match (owner, name, prototype) {
        ("Landroidx/appcompat/app/AppCompatActivity;", "<init>", "()V") => true,
        (_, "onCreate", "(Landroid/os/Bundle;)V") => true,
        (_, "onStart", "()V") => true,
        (_, "onResume", "()V") => true,
        (_, "onPause", "()V") => true,
        (_, "onStop", "()V") => true,
        (_, "onDestroy", "()V") => true,
        (_, "onSaveInstanceState", "(Landroid/os/Bundle;)V") => true,
        (_, "onPostCreate", "(Landroid/os/Bundle;)V") => true,
        (_, "onPostResume", "()V") => true,
        _ => false,
    };
    let no_op = no_op || (support_v7_owner && name == "a" && prototype == "(Landroid/os/Bundle;)V");
    if no_op { return Ok(Some(None)); }
    if name == "onKeyDown" && prototype == "(ILandroid/view/KeyEvent;)Z" {
        return Ok(Some(Some(Value::Int(0))));
    }

    let bridge = match (name, prototype) {
        ("getResources", "()Landroid/content/res/Resources;") =>
            Some(("Landroid/content/Context;", name, prototype)),
        ("setContentView", "(Landroid/view/View;)V")
        | ("setContentView", "(Landroid/view/View;Landroid/view/ViewGroup$LayoutParams;)V") =>
            Some(("Landroid/app/Activity;", name, prototype)),
        ("findViewById", "(I)Landroid/view/View;") =>
            Some(("Landroid/app/Activity;", name, prototype)),
        _ => None,
    };
    let Some((bridge_class, bridge_name, bridge_proto)) = bridge else {
        return Ok(None);
    };
    let handler = jni.find(bridge_class, bridge_name, bridge_proto).cloned()
        .ok_or_else(|| format!(
            "AppCompatActivity compatibility bridge missing: {}->{}{}",
            bridge_class, bridge_name, bridge_proto
        ))?;
    let result = handler(&mut jni.env(heap), args)?;
    Ok(Some(result))
}

/// The registered handler for a framework or native method: the exact class,
/// then inherited classes, then a framework signature with only one owner.
fn resolve_framework_handler(
    jni: &JniNativeRegistry,
    hierarchy: &ClassHierarchy,
    class: &str,
    name: &str,
    prototype: &str,
) -> Option<crate::jni::NativeHandler> {
    if let Some(handler) = jni.find(class, name, prototype) {
        return Some(handler.clone());
    }
    // DEX method_ids can name an app subclass even when the method is implemented
    // by a framework ancestor, which no application DEX contains.
    let mut owner = class;
    for _ in 0..32 {
        let Some(superclass) = hierarchy.get_class(owner)
            .and_then(|class| class.superclass_descriptor.as_deref())
            .or_else(|| crate::framework_core::framework_superclass(owner))
        else { break };
        if let Some(handler) = jni.find(superclass, name, prototype) {
            return Some(handler.clone());
        }
        owner = superclass;
    }
    jni.find_unique_framework_signature(name, prototype).cloned()
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExecutionStopReason {
    ReturnedVoid,
    ReturnedValue(Value),
    StepLimitExceeded,
    UncaughtException(ThrownException),
}

#[derive(Debug, Clone, PartialEq)]
pub struct InterpreterReport {
    pub stop_reason: ExecutionStopReason,
    pub steps_executed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodCode {
    pub class_descriptor: String,
    pub name: String,
    pub prototype: String,
    pub code_units: Vec<u16>,
    pub registers_size: usize,
    pub ins_size: usize,
    pub try_blocks: Vec<TryBlock>,
}


/// Validate the DEX invoke opcode against a linked declaration when one is available.
/// Framework methods without a materialized RuntimeClass remain eligible for JNI bridges.
fn validate_invoke_kind(
    hierarchy: &ClassHierarchy,
    opcode: u8,
    target_class: &str,
    target_name: &str,
    target_prototype: &str,
) -> Result<(), String> {
    let Some(class) = hierarchy.get_class(target_class) else {
        return Ok(());
    };
    let key = (target_name.to_owned(), target_prototype.to_owned());
    let Some(method) = class.methods.get(&key) else {
        return Ok(());
    };

    let is_static = method.access_flags & 0x0008 != 0;
    let is_private = method.access_flags & 0x0002 != 0;
    let is_abstract = method.access_flags & 0x0400 != 0;
    let is_constructor = target_name == "<init>";
    let invalid = match opcode {
        0x71 | 0x77 => !is_static,
        0x70 | 0x76 => is_static || !method.is_direct || !(is_private || is_constructor),
        // Real-world DEX (javac/d8, Kotlin coroutines) calls interface default
        // methods with invoke-virtual. Only an ABSTRACT interface declaration
        // has no default body to dispatch to; everything else is valid.
        0x6e | 0x74 => is_static || is_private || method.is_direct
            || (class.is_interface() && is_abstract),
        0x72 | 0x78 => is_static || is_private || method.is_direct || !class.is_interface(),
        0x6f | 0x75 => is_static || is_private || method.is_direct,
        _ => false,
    };

    if invalid {
        let kind = match opcode {
            0x71 | 0x77 => "invoke-static",
            0x70 | 0x76 => "invoke-direct",
            0x6e | 0x74 => "invoke-virtual",
            0x72 | 0x78 => "invoke-interface",
            0x6f | 0x75 => "invoke-super",
            _ => "unknown invoke",
        };
        return Err(format!(
            "{} is incompatible with linked declaration {}->{}{} (access_flags=0x{:04x}, direct={})",
            kind, target_class, target_name, target_prototype, method.access_flags, method.is_direct
        ));
    }
    Ok(())
}

/// DEX→native bridge: invoked when a method has no app code and no framework
/// handler, before declaring the invoke unresolved. The implementation runs
/// the method inside the shared native process (registered natives or
/// JNI-mangled exports) and marshals arguments both ways. `Ok(None)` means
/// "no native target exists" so resolution continues to its fallbacks.
pub trait GuestNativeBridge {
    fn invoke(
        &mut self,
        class: &str,
        name: &str,
        prototype: &str,
        is_static: bool,
        arguments: &[Value],
        heap: &mut ManagedHeap,
    ) -> Result<Option<Value>, String>;
}

pub struct ArtVm<'a> {
    pub heap: &'a mut ManagedHeap,
    pub hierarchy: &'a mut ClassHierarchy,
    pub monitors: &'a mut MonitorTable,
    pub jni: &'a mut JniNativeRegistry,
    pub methods: &'a HashMap<u32, MethodCode>,
    pub static_fields: HashMap<(String, String), Value>,
    shared_static_fields: Option<&'a mut HashMap<(String, String), Value>>,
    /// Optional DEX→native bridge for app-declared native methods that live
    /// in guest .so images (Unity's NativeLoader and UnityPlayer natives).
    pub native_bridge: Option<&'a mut dyn GuestNativeBridge>,
    pub strings: &'a [String],
    pub diagnostics: Option<&'a RuntimeDiagnostics>,
    pub method_references: Option<&'a [MethodReference]>,
    pub method_lookup: Option<&'a HashMap<(String, String, String), u32>>,
    pub type_descriptors: Option<&'a [String]>,
    pub field_references: Option<&'a [FieldReference]>,
    /// DEX proto_ids table in index order (invoke-polymorphic proto indexes, const-method-type).
    pub proto_references: Option<&'a [String]>,
    /// DEX 038+ resolved method_handle table for const-method-handle.
    pub method_handle_table: Option<&'a [ResolvedMethodHandle]>,
    /// DEX 038+ resolved call_site table for invoke-custom.
    pub call_site_table: Option<&'a [ResolvedCallSite]>,
    dex_inventories: Option<&'a [Arc<ClassInventory>]>,
    method_dex_indices: Option<&'a HashMap<u32, usize>>,
    /// Method references already resolved to runtime IDs, keyed by the owning
    /// DEX table address and method index, so repeated calls do not allocate.
    resolved_methods: HashMap<(usize, u16), Option<u32>, FastBuild>,
    /// Invoke sites (DEX table, method index, opcode) whose opcode/declaration agreement was
    /// already proven against a linked class, so hot calls skip re-validation and its allocations.
    validated_invokes: std::collections::HashSet<(usize, u16, u8), FastBuild>,
    /// Virtual/interface dispatch results per call site and receiver class. Only successful
    /// resolutions are stored; a miss always runs the full hierarchy walk.
    virtual_dispatch: HashMap<(usize, u16), HashMap<String, u32, FastBuild>, FastBuild>,
    /// Stable managed java.lang.Class mirrors keyed by the represented DEX descriptor.
    class_mirrors: HashMap<String, u32>,
    /// Prototype argument kinds parsed once per distinct prototype string, so
    /// the hot invoke path stops re-scanning descriptor text on every call.
    argument_kinds: HashMap<String, Arc<Vec<ArgKind>>, FastBuild>,
}

/// One interpreter "argument kind": how a decoded invoke parameter reads its
/// register slot(s), independent of the descriptor string it came from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ArgKind {
    /// 32-bit primitive (boolean/byte/char/short/int).
    Int,
    /// 64-bit long occupying a register pair.
    Long,
    /// 32-bit float.
    Float,
    /// 64-bit double occupying a register pair.
    Double,
    /// Reference or array (object handles, including arrays of primitives).
    Ref,
}

/// Interpreter dispatch caches that survive one VM instance.
///
/// `AndroidRuntime` creates a fresh `ArtVm` for every guest callback on its
/// frame pump (touch events, lifecycle calls, runnables). All cache keys are
/// stable across those instances — the DEX method-reference table pointer,
/// method indexes, opcodes and receiver class descriptors — so carrying the
/// caches between events avoids re-resolving the same call sites for every
/// frame. Values are runtime method IDs from the shared method-code map, so
/// they are equally stable.
///
/// The caches deliberately live in a plain struct instead of shared mutable
/// state: exactly one VM runs at a time per runtime, and the runtime moves
/// the struct in and out of each VM around the callback.
#[derive(Default)]
pub struct DispatchCaches {
    /// Method references already resolved to runtime IDs.
    pub resolved_methods: HashMap<(usize, u16), Option<u32>, FastBuild>,
    /// Invoke sites already proven against their linked declarations.
    pub validated_invokes: std::collections::HashSet<(usize, u16, u8), FastBuild>,
    /// Virtual/interface dispatch decisions per call site and receiver class.
    pub virtual_dispatch: HashMap<(usize, u16), HashMap<String, u32, FastBuild>, FastBuild>,
    /// Stable java.lang.Class mirrors keyed by represented DEX descriptor.
    pub class_mirrors: HashMap<String, u32>,
    /// Parsed invoke argument kinds per prototype string.
    pub argument_kinds: HashMap<String, Arc<Vec<ArgKind>>, FastBuild>,
}

impl ArtVm<'_> {
    /// Moves all dispatch caches out of this VM. Safe to call after the last
    /// execute_method on the instance; the returned value feeds the next VM.
    pub fn take_dispatch_caches(&mut self) -> DispatchCaches {
        DispatchCaches {
            resolved_methods: std::mem::take(&mut self.resolved_methods),
            validated_invokes: std::mem::take(&mut self.validated_invokes),
            virtual_dispatch: std::mem::take(&mut self.virtual_dispatch),
            class_mirrors: std::mem::take(&mut self.class_mirrors),
            argument_kinds: std::mem::take(&mut self.argument_kinds),
        }
    }

    /// Adopts caches produced by a previous VM instance over the same DEX
    /// inventories and method-code map. Existing entries are kept; incoming
    /// entries never overwrite live state.
    pub fn restore_dispatch_caches(&mut self, caches: DispatchCaches) {
        let DispatchCaches { resolved_methods, validated_invokes, virtual_dispatch, class_mirrors, argument_kinds } = caches;
        for (key, value) in resolved_methods {
            self.resolved_methods.entry(key).or_insert(value);
        }
        self.validated_invokes.extend(validated_invokes);
        for (site, per_class) in virtual_dispatch {
            self.virtual_dispatch.entry(site).or_default().extend(per_class);
        }
        for (descriptor, mirror) in class_mirrors {
            // Drop mirrors whose objects the collector reclaimed.
            if self.class_mirrors.get(&descriptor).is_none() && self.heap.contains(mirror) {
                self.class_mirrors.insert(descriptor, mirror);
            }
        }
        for (prototype, kinds) in argument_kinds {
            self.argument_kinds.entry(prototype).or_insert(kinds);
        }
    }
}

fn allocate_reflective_array(
    heap: &mut ManagedHeap,
    component_descriptor: &str,
    dimensions: &[i32],
    depth: usize,
) -> Result<u32, String> {
    let remaining_dimensions = dimensions.len().checked_sub(depth)
        .filter(|count| *count > 0)
        .ok_or("Invalid reflective array dimension depth")?;
    let descriptor = format!("{}{}", "[".repeat(remaining_dimensions), component_descriptor);
    let length = *dimensions.get(depth).ok_or("Missing reflective array dimension")?;
    let array = heap.allocate_array(&descriptor, length)
        .map_err(|error| format!("Reflective array allocation failed for {}: {:?}", descriptor, error))?;

    if depth + 1 < dimensions.len() {
        for index in 0..length {
            let child = allocate_reflective_array(heap, component_descriptor, dimensions, depth + 1)?;
            heap.set_array_element(array, index, Value::Object(child))
                .map_err(|error| format!("Reflective nested array initialization failed: {:?}", error))?;
        }
    }
    Ok(array)
}

/// Splits a method prototype into its parameter descriptors, e.g.
/// `(ILjava/lang/String;)V` -> `["I", "Ljava/lang/String;"]`.
fn parse_parameter_descriptors(prototype: &str) -> Result<Vec<String>, String> {
    let params = prototype.strip_prefix('(')
        .and_then(|tail| tail.split_once(')').map(|(params, _)| params))
        .ok_or_else(|| format!("Malformed method prototype: {}", prototype))?;
    let mut descriptors = Vec::new();
    let mut cursor = 0usize;
    while cursor < params.len() {
        let start = cursor;
        while params.as_bytes().get(cursor) == Some(&b'[') { cursor += 1; }
        let kind = *params.as_bytes().get(cursor).ok_or("Truncated parameter descriptor")?;
        cursor += 1;
        if kind == b'L' {
            let end = params.get(cursor..).and_then(|s| s.find(';'))
                .ok_or("Unterminated object parameter descriptor")?;
            cursor += end + 1;
        } else if !matches!(kind, b'Z' | b'B' | b'C' | b'S' | b'I' | b'F' | b'J' | b'D') {
            return Err(format!("Unsupported parameter descriptor at byte {}", start));
        }
        descriptors.push(params[start..cursor].to_owned());
    }
    Ok(descriptors)
}

/// Returns the return descriptor of a method prototype, e.g. `(I)V` -> `V`.
fn parse_return_descriptor(prototype: &str) -> Result<String, String> {
    let (_, returns) = prototype.strip_prefix('(')
        .and_then(|tail| tail.split_once(')'))
        .ok_or_else(|| format!("Malformed method prototype: {}", prototype))?;
    if returns.is_empty() {
        return Err(format!("Prototype has no return descriptor: {}", prototype));
    }
    Ok(returns.to_owned())
}

/// Converts a DEX type descriptor to the binary-name form returned by
/// `java.lang.Class.getName()`: `Lgame/Car;` -> `game.Car`, `I` -> `int`,
/// arrays keep the JVM spelling, e.g. `[I` and `[Ljava.lang.String;`.
fn class_descriptor_to_java_name(descriptor: &str) -> String {
    let array_depth = descriptor.chars().take_while(|c| *c == '[').count();
    let component = &descriptor[array_depth..];
    let primitive = match component {
        "Z" => Some("boolean"), "B" => Some("byte"), "C" => Some("char"),
        "S" => Some("short"), "I" => Some("int"), "J" => Some("long"),
        "F" => Some("float"), "D" => Some("double"), "V" => Some("void"),
        _ => None,
    };
    if let Some(name) = primitive {
        return format!("{}{}", "[".repeat(array_depth), name);
    }
    let object_name = component.strip_prefix('L')
        .and_then(|inner| inner.strip_suffix(';'))
        .map(|inner| inner.replace('/', "."))
        .unwrap_or_else(|| component.to_owned());
    if array_depth == 0 {
        return object_name;
    }
    // Java's Class.getName() spells object arrays with the L...; form, e.g.
    // `[Ljava.lang.String;`, while primitive arrays are `[I`.
    format!("[L{};", object_name)
}

/// The simple name per `java.lang.Class.getSimpleName()`: the last component
/// of the binary name, with array suffixes after it.
fn class_descriptor_is_anonymous(descriptor: &str) -> bool {
    let component = descriptor.trim_start_matches('[');
    let Some(name) = component.strip_prefix('L').and_then(|name| name.strip_suffix(';')) else {
        return false;
    };
    let Some((_, suffix)) = name.rsplit_once('$') else { return false; };
    !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
}

fn class_descriptor_to_simple_name(descriptor: &str) -> String {
    let array_depth = descriptor.chars().take_while(|c| *c == '[').count();
    let component = &descriptor[array_depth..];
    let simple = if class_descriptor_is_anonymous(component) {
        ""
    } else {
        match component {
            "Z" => "boolean", "B" => "byte", "C" => "char", "S" => "short",
            "I" => "int", "J" => "long", "F" => "float", "D" => "double", "V" => "void",
            _ => component
                .strip_prefix('L')
                .and_then(|inner| inner.strip_suffix(';'))
                .unwrap_or(component)
                .rsplit(['.', '/'])
                .next()
                .unwrap_or(component),
        }
    };
    format!("{}{}", simple, "[]".repeat(array_depth))
}

/// Parses a method prototype's parameter list into register-slot argument
/// kinds. The receiver is not part of the returned list; callers prepend it.
fn parse_argument_kinds(prototype: &str) -> Result<Vec<ArgKind>, String> {
    let params = prototype.strip_prefix('(')
        .and_then(|tail| tail.split_once(')').map(|(params, _)| params))
        .ok_or_else(|| format!("Malformed method prototype: {}", prototype))?;
    let bytes = params.as_bytes();
    let mut kinds = Vec::new();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        let start = cursor;
        while bytes.get(cursor) == Some(&b'[') { cursor += 1; }
        let kind = *bytes.get(cursor).ok_or("Truncated parameter descriptor")?;
        cursor += 1;
        if kind == b'L' {
            let end = params.get(cursor..).and_then(|s| s.find(';'))
                .ok_or("Unterminated object parameter descriptor")?;
            cursor += end + 1;
        } else if !matches!(kind, b'Z' | b'B' | b'C' | b'S' | b'I' | b'F' | b'J' | b'D') {
            return Err(format!("Unsupported parameter descriptor at byte {}", start));
        }
        let is_array = bytes[start] == b'[';
        kinds.push(if is_array || kind == b'L' {
            ArgKind::Ref
        } else {
            match kind {
                b'J' => ArgKind::Long,
                b'D' => ArgKind::Double,
                b'F' => ArgKind::Float,
                _ => ArgKind::Int,
            }
        });
    }
    Ok(kinds)
}

/// Decodes invoke arguments from the call-site registers using pre-parsed
/// argument kinds, producing the same values the descriptor-driven decoder
/// produced before the kind cache existed.
fn build_invoke_arguments(
    registers: &RegisterFile,
    register_indices: &[u16],
    kinds: &[ArgKind],
    is_static: bool,
) -> Result<Vec<Value>, String> {
    let mut args = Vec::with_capacity(register_indices.len());
    let mut word = 0usize;
    if !is_static {
        let reg = *register_indices.get(word).ok_or("Missing receiver register")?;
        args.push(Value::Object(registers.read_object(reg).map_err(|r| format!("Invalid receiver register {}", r))?));
        word += 1;
    }
    for kind in kinds {
        let reg = *register_indices.get(word).ok_or("Invoke register count is smaller than prototype")?;
        match kind {
            ArgKind::Ref => { args.push(Value::Object(registers.read_object(reg).map_err(|r| format!("Invalid object register {}", r))?)); word += 1; }
            ArgKind::Long => { args.push(Value::Long(registers.read_long(reg).map_err(|r| format!("Invalid wide register {}", r))?)); word += 2; }
            ArgKind::Double => { args.push(Value::Double(registers.read_double(reg).map_err(|r| format!("Invalid wide register {}", r))?)); word += 2; }
            ArgKind::Float => { args.push(Value::Float(registers.read_float(reg).map_err(|r| format!("Invalid float register {}", r))?)); word += 1; }
            ArgKind::Int => { args.push(Value::Int(registers.read_int(reg).map_err(|r| format!("Invalid integer register {}", r))?)); word += 1; }
        }
    }
    if word != register_indices.len() {
        return Err(format!("DEX invoke register words={} but prototype consumes={}", register_indices.len(), word));
    }
    Ok(args)
}

/// Outcome of raising a catchable exception from a framework intrinsic.
#[derive(Debug)]
enum RaisedException {
    /// A try block in the current frame covers the raising PC; jump to the
    /// handler with the exception as the pending move-exception value.
    Caught { handler_pc: usize, exception: u32 },
    /// No handler: unwind like the `throw` opcode does.
    Uncaught(ThrownException),
}

impl<'a> ArtVm<'a> {
    pub fn new(
        heap: &'a mut ManagedHeap,
        hierarchy: &'a mut ClassHierarchy,
        monitors: &'a mut MonitorTable,
        jni: &'a mut JniNativeRegistry,
        methods: &'a HashMap<u32, MethodCode>,
        strings: &'a [String],
    ) -> Self {
        Self {
            heap,
            hierarchy,
            monitors,
            jni,
            methods,
            static_fields: HashMap::new(),
            shared_static_fields: None,
            native_bridge: None,
            strings,
            diagnostics: None,
            method_references: None,
            method_lookup: None,
            type_descriptors: None,
            field_references: None,
            proto_references: None,
            method_handle_table: None,
            call_site_table: None,
            dex_inventories: None,
            method_dex_indices: None,
            resolved_methods: HashMap::default(),
            validated_invokes: std::collections::HashSet::default(),
            virtual_dispatch: HashMap::default(),
            class_mirrors: HashMap::new(),
            argument_kinds: HashMap::default(),
        }
    }

    /// Attaches the DEX→native bridge (see `GuestNativeBridge`).
    pub fn attach_native_bridge(&mut self, bridge: &'a mut dyn GuestNativeBridge) {
        self.native_bridge = Some(bridge);
    }

    /// Decodes invoke arguments using the prototype-kind cache, so repeated
    /// calls through one call site stop re-scanning descriptor text.
    /// Formats one StringConcatFactory dynamic operand per its runtime value.
    /// Primitives use their Java text (`Double.toString`/`Float.toString` for
    /// the floating kinds), Strings read from the heap, other objects render
    /// through the String.valueOf bridge used by native code.
    fn concat_operand_text(&mut self, value: &Value, pc: usize) -> Result<String, String> {
        match value {
            Value::Null => Ok("null".to_owned()),
            Value::Int(value) => Ok(value.to_string()),
            Value::Long(value) => Ok(value.to_string()),
            Value::Float(value) => Ok(crate::java_lang::float_to_string(*value)),
            Value::Double(value) => Ok(crate::java_lang::double_to_string(*value)),
            Value::Object(id) => {
                let descriptor = self.heap.get(*id)
                    .map_err(|error| format!("StringConcatFactory operand lookup failed: {:?}", error))?
                    .class_descriptor().to_owned();
                if descriptor == "Ljava/lang/String;" {
                    self.heap.get_string(*id).map(|text| text.to_owned())
                        .map_err(|error| format!("StringConcatFactory String operand read failed: {:?}", error))
                } else {
                    // String.valueOf for the boxed/wrapper/StringBuilder kinds the
                    // bridge covers; anything needing a real guest toString() still
                    // fails closed naming the operand class.
                    let rendered = {
                        let mut env = crate::jni::JniEnv::new(self.heap);
                        crate::java_lang::stringify(&env, value.clone())
                            .map_err(|_| format!(
                                "StringConcatFactory operand of class {descriptor} needs a toString bridge at PC {pc}",
                            ))
                    };
                    rendered
                }
            }
        }
    }

    /// Splits a prototype into argument descriptors (no receiver).
    fn prototype_parameters(prototype: &str) -> Result<Vec<String>, String> {
        let params = prototype.strip_prefix('(')
            .and_then(|tail| tail.split_once(')').map(|(params, _)| params))
            .ok_or_else(|| format!("Malformed method prototype: {}", prototype))?;
        let bytes = params.as_bytes();
        let mut out = Vec::new();
        let mut cursor = 0usize;
        while cursor < bytes.len() {
            let start = cursor;
            while bytes.get(cursor) == Some(&b'[') { cursor += 1; }
            let kind = *bytes.get(cursor).ok_or("Truncated parameter descriptor")?;
            cursor += 1;
            if kind == b'L' {
                let end = params.get(cursor..).and_then(|s| s.find(';'))
                    .ok_or("Unterminated object parameter descriptor")?;
                cursor += end + 1;
            }
            out.push(params[start..cursor].to_owned());
        }
        Ok(out)
    }

    /// One asType conversion step between a call-site value and the handle's
    /// type. Primitives widen and narrow as Java allows in a cast; primitives
    /// box/unbox against wrapper references; references pass through (Stride
    /// has no runtime subtype check to enforce here, like Field.get).
    fn as_type_convert(&mut self, value: Value, from: &str, to: &str, pc: usize) -> Result<Value, String> {
        let primitive = |descriptor: &str| !descriptor.starts_with('L') && !descriptor.starts_with('[');
        let numeric = |descriptor: &str| matches!(descriptor, "B" | "S" | "I" | "J" | "F" | "D" | "Z" | "C");
        match (primitive(from), primitive(to)) {
            (true, true) => {
                if !numeric(from) || !numeric(to) {
                    return Err(format!("asType cannot convert {from} to {to} at PC {pc}"));
                }
                Ok(match to {
                    "J" => Value::Long(match value { Value::Long(v) => v, Value::Int(v) => v as i64, other => other.as_int() as i64 }),
                    "I" => Value::Int(match value { Value::Int(v) => v, Value::Long(v) => v as i32, Value::Float(v) => v as i32, Value::Double(v) => v as i32, other => other.as_int() }),
                    "S" => Value::Int(match value { Value::Int(v) => int_to_short(v), other => int_to_short(other.as_int()) }),
                    "B" => Value::Int(match value { Value::Int(v) => int_to_byte(v), other => int_to_byte(other.as_int()) }),
                    "C" => Value::Int(match value { Value::Int(v) => int_to_char(v), other => int_to_char(other.as_int()) }),
                    "Z" => Value::Int(match value { Value::Int(v) => v & 1, other => other.as_int() & 1 }),
                    "F" => Value::Float(match value { Value::Float(v) => v, Value::Double(v) => v as f32, Value::Long(v) => v as f32, Value::Int(v) => v as f32, other => other.as_int() as f32 }),
                    "D" => Value::Double(match value { Value::Double(v) => v, Value::Float(v) => v as f64, Value::Long(v) => v as f64, Value::Int(v) => v as f64, other => other.as_int() as f64 }),
                    _ => return Err(format!("asType cannot convert {from} to {to} at PC {pc}")),
                })
            }
            (false, true) => {
                // Unbox a wrapper reference into the primitive.
                self.unbox_reflection_value(&value, to, pc)
            }
            (true, false) => {
                // Box the primitive into the wrapper the handle type names, or
                // pass through when the handle takes java.lang.Object.
                if to == "Ljava/lang/Object;" { return Ok(value); }
                self.box_reflection_value(value, from)
            }
            (false, false) => Ok(value),
        }
    }

    /// Converts invoke-polymorphic call-site arguments to the handle's
    /// signature (MethodHandles.asType argument adaptation).
    fn as_type_arguments(
        &mut self,
        registers: &RegisterFile,
        register_indices: &[u16],
        call_proto: &str,
        handle_signature: &str,
        pc: usize,
    ) -> Result<Vec<Value>, String> {
        let call_types = Self::prototype_parameters(call_proto)?;
        let handle_types = Self::prototype_parameters(handle_signature)?;
        if call_types.len() != handle_types.len() {
            return Err(format!(
                "asType arity mismatch: call {call_proto} has {} arguments, handle {handle_signature} takes {} at PC {}",
                call_types.len(), handle_types.len(), pc));
        }
        let mut converted = Vec::with_capacity(handle_types.len());
        for (index, (from, to)) in call_types.iter().zip(handle_types.iter()).enumerate() {
            let register = register_indices.get(index).copied().unwrap_or(0);
            let value = if from == "J" {
                Value::Long(registers.read_long(register).map_err(|e| format!("Invalid reg {}", e))?)
            } else if from == "D" {
                Value::Double(registers.read_double(register).map_err(|e| format!("Invalid reg {}", e))?)
            } else if from == "F" {
                Value::Float(registers.read_float(register).map_err(|e| format!("Invalid reg {}", e))?)
            } else if from.starts_with('L') || from.starts_with('[') {
                Value::Object(registers.read_object(register).map_err(|e| format!("Invalid reg {}", e))?)
            } else {
                Value::Int(registers.read_int(register).map_err(|e| format!("Invalid reg {}", e))?)
            };
            converted.push(self.as_type_convert(value, from, to, pc)?);
        }
        Ok(converted)
    }

    /// Converts the handle's return value to the call site's type (asType
    /// return adaptation). Void and same-type returns pass through.
    fn as_type_return(&mut self, value: Value, handle_signature: &str, call_proto: &str, pc: usize) -> Result<Value, String> {
        let handle_return = handle_signature.rsplit(')').next().unwrap_or("V").to_owned();
        let call_return = call_proto.rsplit(')').next().unwrap_or("V").to_owned();
        if handle_return == call_return || call_return == "V" || handle_return == "V" {
            return Ok(if call_return == "V" { Value::Null } else { value });
        }
        self.as_type_convert(value, &handle_return, &call_return, pc)
    }

    fn cached_invoke_arguments(
        &mut self,
        registers: &RegisterFile,
        register_indices: &[u16],
        prototype: &str,
        is_static: bool,
    ) -> Result<Vec<Value>, String> {
        let kinds = if let Some(kinds) = self.argument_kinds.get(prototype) {
            kinds.clone()
        } else {
            // Parse failures are never cached; the caller reports the same
            // error the descriptor-driven decoder produced.
            let kinds = Arc::new(parse_argument_kinds(prototype)?);
            self.argument_kinds.insert(prototype.to_owned(), kinds.clone());
            kinds
        };
        build_invoke_arguments(registers, register_indices, &kinds, is_static)
    }

    /// Shares application static fields with the owning AndroidRuntime so values survive
    /// separate interpreter invocations (for example onCreate -> onStart -> onResume).
    pub fn attach_static_fields(&mut self, fields: &'a mut HashMap<(String, String), Value>) {
        self.shared_static_fields = Some(fields);
    }

    fn read_static_field(&self, key: &(String, String)) -> Value {
        self.shared_static_fields.as_ref()
            .and_then(|fields| fields.get(key).copied())
            .or_else(|| self.static_fields.get(key).copied())
            .or_else(|| crate::framework_core::framework_static(&key.0, &key.1))
            .unwrap_or(Value::Int(0))
    }

    /// `sun.misc.Unsafe.theUnsafe` is a lazily materialized framework singleton:
    /// kotlinx.coroutines/atomicfu read it through reflection before any Unsafe
    /// intrinsic can run. The instance is stored in the static map so identity
    /// stays stable across interpreter invocations.
    fn get_or_allocate_unsafe_singleton(&mut self) -> Result<u32, String> {
        let key = ("Lsun/misc/Unsafe;".to_owned(), "theUnsafe".to_owned());
        if let Some(Value::Object(id)) = self.shared_static_fields.as_ref()
            .and_then(|fields| fields.get(&key).copied())
            .or_else(|| self.static_fields.get(&key).copied())
        {
            if id != 0 && self.heap.get(id).is_ok() {
                return Ok(id);
            }
        }
        let id = self.heap.allocate_instance("Lsun/misc/Unsafe;")
            .map_err(|error| format!("sun.misc.Unsafe singleton allocation failed: {:?}", error))?;
        self.write_static_field(key, Value::Object(id));
        Ok(id)
    }

    /// Stable offset encoding for sun.misc.Unsafe field handles. Instance-field
    /// offsets hash the bare field name (an object cannot hold two same-named
    /// fields); static-field offsets hash class and name together.
    fn unsafe_instance_offset(field_name: &str) -> i64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in format!("__stride_field_{field_name}").bytes() {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(0x1000_0000_01b3);
        }
        hash as i64
    }

    fn unsafe_static_offset(class_descriptor: &str, field_name: &str) -> i64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in format!("__stride_static_{class_descriptor}->{field_name}").bytes() {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(0x1000_0000_01b3);
        }
        hash as i64
    }

    /// Raise a catchable guest exception from a framework intrinsic. Java
    /// libraries routinely catch reflective lookups (`Class.forName`,
    /// `getDeclaredMethod`, `getDeclaredField`) to pick API-level fallbacks;
    /// Kotlin's `ReflectionFactory` bootstrap relies on a catchable
    /// `ClassNotFoundException` from `Class.forName`. Routing the failure
    /// through the normal try/catch machinery instead of a hard interpreter
    /// error keeps those apps' control flow intact.
    fn raise_guest_exception(
        &mut self,
        class_descriptor: &str,
        message: &str,
        try_blocks: &[TryBlock],
        pc: usize,
        trace: &mut RuntimeStackTrace,
        raising_class: &str,
        raising_name: &str,
        raising_proto: &str,
    ) -> Result<RaisedException, String> {
        let exception = self.heap.allocate_instance(class_descriptor)
            .map_err(|error| format!("{} allocation failed: {:?}", class_descriptor, error))?;
        let message_id = self.heap.allocate_string(message)
            .map_err(|error| format!("{} message allocation failed: {:?}", class_descriptor, error))?;
        self.heap.set_instance_field(exception, "detailMessage", Value::Object(message_id))
            .map_err(|error| format!("{} message write failed: {:?}", class_descriptor, error))?;
        for block in try_blocks.iter() {
            if block.covers(pc) {
                if let Some(target) = block.find_handler(class_descriptor, |thrown, caught| {
                    self.hierarchy.is_assignable_from(thrown, caught)
                }) {
                    return Ok(RaisedException::Caught { handler_pc: target, exception });
                }
            }
        }
        trace.push_frame(raising_class, raising_name, raising_proto, pc);
        Ok(RaisedException::Uncaught(ThrownException {
            exception_object: exception,
            class_descriptor: class_descriptor.to_owned(),
            message: Some(message.to_owned()),
            stack_trace: trace.clone(),
        }))
    }

    fn write_static_field(&mut self, key: (String, String), value: Value) {
        if let Some(fields) = self.shared_static_fields.as_mut() {
            (**fields).insert(key, value);
        } else {
            self.static_fields.insert(key, value);
        }
    }

    /// `Paint.Align.CENTER`, `Bitmap.Config.ARGB_8888`, `ImageView.ScaleType.FIT_XY` ...:
    /// constants of framework nested enum classes that no app code initializes.
    fn looks_like_framework_enum_constant(owner: &str, field: &str) -> bool {
        (owner.starts_with("Landroid/") || owner.starts_with("Ljava/")) && owner.contains('$')
            && !field.is_empty() && field.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    }

    /// Materializes (once) an enum-like instance with `name`/`ordinal`, so guest code
    /// that compares or reads it (and runtime handlers matching on `name`) get a stable object.
    fn framework_enum_constant(&mut self, key: &(String, String)) -> Result<u32, String> {
        let known = self.static_fields.keys().chain(self.shared_static_fields.iter().flat_map(|f| f.keys()))
            .filter(|(owner, field)| owner == &key.0 && field != &key.1).count();
        let id = self.heap.allocate_instance(&key.0).map_err(|e| format!("Enum constant allocation failed: {:?}", e))?;
        let name = self.heap.allocate_string(&key.1).map_err(|e| format!("Enum name allocation failed: {:?}", e))?;
        self.heap.set_instance_field(id, "name", Value::Object(name)).map_err(|e| format!("{:?}", e))?;
        self.heap.set_instance_field(id, "ordinal", Value::Int(known as i32)).map_err(|e| format!("{:?}", e))?;
        self.write_static_field(key.clone(), Value::Object(id));
        Ok(id)
    }

    fn get_or_create_class_mirror(&mut self, descriptor: &str) -> Result<u32, String> {
        if let Some(id) = self.class_mirrors.get(descriptor).copied() {
            if self.heap.contains(id) { return Ok(id); }
        }
        let mirror = self.heap.allocate_instance("Ljava/lang/Class;")
            .map_err(|error| format!("Class mirror allocation failed: {:?}", error))?;
        let represented = self.heap.allocate_string(descriptor)
            .map_err(|error| format!("Class descriptor allocation failed: {:?}", error))?;
        self.heap.set_instance_field(
            mirror, "__stride_represented_class_descriptor", Value::Object(represented)
        ).map_err(|error| format!("Class mirror initialization failed: {:?}", error))?;
        self.class_mirrors.insert(descriptor.to_owned(), mirror);
        Ok(mirror)
    }

    /// Finds the enum constant named `wanted`: a static field of `descriptor`
    /// holding an instance of that class whose `name` field matches.
    fn find_enum_constant(&self, descriptor: &str, wanted: &str) -> Option<u32> {
        let shared = self.shared_static_fields.as_ref().map(|fields| fields.iter());
        shared.into_iter().flatten().chain(self.static_fields.iter())
            .filter(|((owner, _), _)| owner == descriptor)
            .filter_map(|(_, value)| value.as_object().filter(|id| *id != 0))
            .find(|id| {
                // Constants with bodies are instances of an anonymous subclass.
                self.heap.get_instance_field(*id, "name").ok()
                        .and_then(|name| name.as_object())
                        .and_then(|name| self.heap.get_string(name).ok())
                        .is_some_and(|name| name == wanted)
            })
    }

    fn represented_class_descriptor(&self, mirror: u32) -> Result<String, String> {
        if self.heap.get(mirror)
            .map_err(|error| format!("Class mirror lookup failed: {:?}", error))?
            .class_descriptor() != "Ljava/lang/Class;" {
            return Err("object is not a java.lang.Class mirror".into());
        }
        let descriptor_id = self.heap.get_instance_field(
            mirror, "__stride_represented_class_descriptor"
        ).map_err(|error| format!("Class mirror descriptor lookup failed: {:?}", error))?
            .as_object().filter(|id| *id != 0)
            .ok_or("Class mirror has no represented descriptor")?;
        self.heap.get_string(descriptor_id)
            .map(|value| value.to_owned())
            .map_err(|error| format!("Class mirror descriptor is invalid: {:?}", error))
    }

    fn resolve_class_mirror_from_name(&mut self, binary_name: &str, pc: usize) -> Result<u32, String> {
        let descriptor = if binary_name.starts_with('[') {
            binary_name.replace('.', "/")
        } else {
            format!("L{};", binary_name.replace('.', "/"))
        };
        let valid_descriptor = descriptor.starts_with('[')
            || (descriptor.starts_with('L') && descriptor.ends_with(';') && descriptor.len() > 2);
        if !valid_descriptor {
            return Err(format!("Class loading received invalid class name {:?} at PC {}", binary_name, pc));
        }
        let component_descriptor = descriptor.trim_start_matches('[');
        let primitive_component = matches!(
            component_descriptor, "Z" | "B" | "C" | "S" | "I" | "J" | "F" | "D"
        );
        let known_in_current_dex = self.type_descriptors
            .is_some_and(|types| types.iter().any(|candidate| candidate == component_descriptor));
        let known_in_other_dex = self.dex_inventories
            .is_some_and(|inventories| inventories.iter().any(|inventory| {
                inventory.type_descriptors.iter().any(|candidate| candidate == component_descriptor)
            }));
        let known = primitive_component || known_in_current_dex || known_in_other_dex
            || self.hierarchy.get_class(component_descriptor).is_some();
        if !known {
            return Err(format!(
                "Class loading could not resolve {} ({} is absent from the loaded DEX type inventory) at PC {}",
                binary_name, descriptor, pc
            ));
        }
        self.get_or_create_class_mirror(&descriptor)
    }

    /// Attaches the session recorder without coupling standalone VM tests to a global logger.
    pub fn attach_diagnostics(&mut self, diagnostics: &'a RuntimeDiagnostics) {
        self.diagnostics = Some(diagnostics);
    }

    /// Boxes a primitive return value from a reflective `Method.invoke` into
    /// the matching java wrapper object, mirroring the JNI bridge's `value`
    /// field convention. Reference values pass through unchanged.
    fn box_reflection_value(&mut self, value: Value, descriptor: &str) -> Result<Value, String> {
        let wrapper = match (value, descriptor) {
            (Value::Int(number), "B") => ("Ljava/lang/Byte;", Value::Int(number)),
            (Value::Int(number), "S") => ("Ljava/lang/Short;", Value::Int(number)),
            (Value::Int(number), "C") => ("Ljava/lang/Character;", Value::Int(number)),
            (Value::Int(number), "I") => ("Ljava/lang/Integer;", Value::Int(number)),
            (Value::Int(number), "Z") => ("Ljava/lang/Boolean;", Value::Int(number)),
            (Value::Long(number), "J") => ("Ljava/lang/Long;", Value::Long(number)),
            (Value::Float(number), "F") => ("Ljava/lang/Float;", Value::Float(number)),
            (Value::Double(number), "D") => ("Ljava/lang/Double;", Value::Double(number)),
            (other, _) => return Ok(other),
        };
        let object = self.heap.allocate_instance(wrapper.0)
            .map_err(|error| format!("Method.invoke boxing allocation failed for {}: {:?}", wrapper.0, error))?;
        self.heap.set_instance_field(object, "value", wrapper.1)
            .map_err(|error| format!("Method.invoke boxing field write failed: {:?}", error))?;
        Ok(Value::Object(object))
    }

    /// Unboxes a `java.lang` wrapper object (or passes references/null through)
    /// into the primitive `Value` expected for a reflective call parameter.
    fn unbox_reflection_value(&self, value: &Value, descriptor: &str, index: usize) -> Result<Value, String> {
        if descriptor == "J" {
            return match value {
                Value::Long(_) | Value::Null | Value::Object(0) => Ok(value.clone()),
                other => Err(format!("Method.invoke parameter {index} expects long, got {:?}", other)),
            };
        }
        if descriptor == "F" || descriptor == "D" {
            return match value {
                Value::Float(_) | Value::Double(_) | Value::Null | Value::Object(0) => Ok(value.clone()),
                other => Err(format!("Method.invoke parameter {index} expects {}, got {:?}", descriptor, other)),
            };
        }
        let Some(id) = value.as_object().filter(|id| *id != 0) else {
            // Null, or already-primitive Int values (the caller boxed them into
            // the argument array as raw Ints) pass through unchanged.
            return Ok(value.clone());
        };
        if matches!(descriptor, "B" | "C" | "S" | "I" | "Z") {
            // Object arrays can only carry primitives as wrappers; read the
            // `value` field. A raw Int in a mixed array keeps its type.
            if let Ok(inner) = self.heap.get_instance_field(id, "value") {
                if matches!(inner, Value::Int(_)) {
                    return Ok(inner);
                }
            }
        }
        Ok(value.clone())
    }

    /// Allocates a `java.lang.invoke.MethodHandle` instance carrying the resolved
    /// DEX handle in private `__stride_*` fields. Same boxing convention as
    /// reflection Method/Field objects, so diagnostics can name the member.
    fn allocate_method_handle_object(&mut self, handle: &ResolvedMethodHandle) -> Result<u32, String> {
        let object = self.heap.allocate_instance("Ljava/lang/invoke/MethodHandle;")
            .map_err(|error| format!("MethodHandle allocation failed: {:?}", error))?;
        let class_string = self.heap.allocate_string(&handle.class)
            .map_err(|error| format!("MethodHandle class allocation failed: {:?}", error))?;
        let name_string = self.heap.allocate_string(&handle.name)
            .map_err(|error| format!("MethodHandle name allocation failed: {:?}", error))?;
        let signature_string = self.heap.allocate_string(&handle.signature)
            .map_err(|error| format!("MethodHandle signature allocation failed: {:?}", error))?;
        self.heap.set_instance_field(object, "__stride_handle_index", Value::Int(handle.index as i32))
            .map_err(|error| format!("MethodHandle index setup failed: {:?}", error))?;
        self.heap.set_instance_field(object, "__stride_handle_kind", Value::Int(handle.kind as i32))
            .map_err(|error| format!("MethodHandle kind setup failed: {:?}", error))?;
        self.heap.set_instance_field(object, "__stride_target_class", Value::Object(class_string))
            .map_err(|error| format!("MethodHandle class setup failed: {:?}", error))?;
        self.heap.set_instance_field(object, "__stride_target_name", Value::Object(name_string))
            .map_err(|error| format!("MethodHandle name setup failed: {:?}", error))?;
        self.heap.set_instance_field(object, "__stride_target_proto", Value::Object(signature_string))
            .map_err(|error| format!("MethodHandle signature setup failed: {:?}", error))?;
        Ok(object)
    }

    /// Reconstructs a resolved handle from a boxed MethodHandle object.
    fn read_method_handle_object(&self, object: u32, pc: usize) -> Result<ResolvedMethodHandle, String> {
        let descriptor = self.heap.get(object)
            .map_err(|error| format!("MethodHandle receiver lookup failed: {:?}", error))?
            .class_descriptor().to_owned();
        if descriptor != "Ljava/lang/invoke/MethodHandle;" {
            return Err(format!(
                "invoke-polymorphic receiver is not a MethodHandle (found {}) at PC {}",
                descriptor, pc
            ));
        }
        Ok(ResolvedMethodHandle {
            index: self.reflect_int_field(object, "__stride_handle_index")? as u32,
            kind: stride_dex_inspector::linkage::MethodHandleKind::from_value(
                self.reflect_int_field(object, "__stride_handle_kind")?)
                .ok_or_else(|| format!("MethodHandle object carries an invalid kind at PC {}", pc))?,
            class: self.reflect_string_field(object, "__stride_target_class")?,
            name: self.reflect_string_field(object, "__stride_target_name")?,
            signature: self.reflect_string_field(object, "__stride_target_proto")?,
        })
    }

    /// Allocates a `java.lang.reflect.Method` object carrying the reflected
    /// target signature in private runtime fields.
    fn allocate_reflect_method(
        &mut self,
        class: &str,
        name: &str,
        proto: &str,
        access_flags: u32,
    ) -> Result<u32, String> {
        let method = self.heap.allocate_instance("Ljava/lang/reflect/Method;")
            .map_err(|error| format!("Method reflection allocation failed: {:?}", error))?;
        let class_string = self.heap.allocate_string(class)
            .map_err(|error| format!("Method class allocation failed: {:?}", error))?;
        let name_string = self.heap.allocate_string(name)
            .map_err(|error| format!("Method name allocation failed: {:?}", error))?;
        let proto_string = self.heap.allocate_string(proto)
            .map_err(|error| format!("Method prototype allocation failed: {:?}", error))?;
        self.heap.set_instance_field(method, "__stride_target_class", Value::Object(class_string))
            .map_err(|error| format!("Method class setup failed: {:?}", error))?;
        self.heap.set_instance_field(method, "__stride_target_name", Value::Object(name_string))
            .map_err(|error| format!("Method name setup failed: {:?}", error))?;
        self.heap.set_instance_field(method, "__stride_target_proto", Value::Object(proto_string))
            .map_err(|error| format!("Method prototype setup failed: {:?}", error))?;
        self.heap.set_instance_field(method, "__stride_modifiers", Value::Int(access_flags as i32))
            .map_err(|error| format!("Method modifier setup failed: {:?}", error))?;
        Ok(method)
    }

    /// Allocates a `java.lang.reflect.Field` object carrying the reflected
    /// field metadata in private runtime fields.
    fn allocate_reflect_field(
        &mut self,
        class: &str,
        name: &str,
        field_type: &str,
        access_flags: u32,
        is_static: bool,
    ) -> Result<u32, String> {
        let field = self.heap.allocate_instance("Ljava/lang/reflect/Field;")
            .map_err(|error| format!("Field reflection allocation failed: {:?}", error))?;
        let class_string = self.heap.allocate_string(class)
            .map_err(|error| format!("Field class allocation failed: {:?}", error))?;
        let name_string = self.heap.allocate_string(name)
            .map_err(|error| format!("Field name allocation failed: {:?}", error))?;
        let type_string = self.heap.allocate_string(field_type)
            .map_err(|error| format!("Field type allocation failed: {:?}", error))?;
        self.heap.set_instance_field(field, "__stride_target_class", Value::Object(class_string))
            .map_err(|error| format!("Field class setup failed: {:?}", error))?;
        self.heap.set_instance_field(field, "__stride_target_name", Value::Object(name_string))
            .map_err(|error| format!("Field name setup failed: {:?}", error))?;
        self.heap.set_instance_field(field, "__stride_field_type", Value::Object(type_string))
            .map_err(|error| format!("Field type setup failed: {:?}", error))?;
        self.heap.set_instance_field(field, "__stride_modifiers", Value::Int(access_flags as i32))
            .map_err(|error| format!("Field modifier setup failed: {:?}", error))?;
        self.heap.set_instance_field(field, "__stride_field_static", Value::Int(if is_static { 1 } else { 0 }))
            .map_err(|error| format!("Field static flag setup failed: {:?}", error))?;
        Ok(field)
    }

    /// Reads the private `__stride_*` String field of a reflect object.
    fn reflect_string_field(&self, object: u32, field: &str) -> Result<String, String> {
        let string_id = self.heap.get_instance_field(object, field)
            .map_err(|error| format!("reflect metadata lookup failed for {}: {:?}", field, error))?
            .as_object().filter(|id| *id != 0)
            .ok_or_else(|| format!("reflect object is missing its {} metadata", field))?;
        self.heap.get_string(string_id).map(|value| value.to_owned())
            .map_err(|error| format!("reflect {} metadata is not a String: {:?}", field, error))
    }

    /// Reads a private `__stride_*` Int field from a boxed runtime object.
    fn reflect_int_field(&self, object: u32, field: &str) -> Result<i32, String> {
        Ok(self.heap.get_instance_field(object, field)
            .map_err(|error| format!("runtime field lookup failed for {}: {:?}", field, error))?
            .as_int())
    }

    /// Reads the private `__stride_modifiers` Int field of a reflect object.
    fn reflect_modifiers(&self, object: u32) -> Result<i32, String> {
        Ok(self.heap.get_instance_field(object, "__stride_modifiers")
            .map_err(|error| format!("reflect modifier lookup failed: {:?}", error))?
            .as_int())
    }

    /// Connects DEX-local method reference indexes to loaded runtime method IDs.
    /// Attaches DEX-local type_ids and field_ids tables. These indexes are not string_ids.
    pub fn attach_dex_metadata(
        &mut self,
        type_descriptors: &'a [String],
        field_references: &'a [FieldReference],
    ) {
        self.type_descriptors = Some(type_descriptors);
        self.field_references = Some(field_references);
    }

    fn use_dex_tables(&mut self, inventory: &'a ClassInventory) {
        self.strings = &inventory.strings;
        self.type_descriptors = Some(&inventory.type_descriptors);
        self.method_references = Some(&inventory.method_references);
        self.field_references = Some(&inventory.field_references);
        self.proto_references = Some(&inventory.proto_references);
        self.method_handle_table = Some(&inventory.method_handles);
        self.call_site_table = Some(&inventory.call_sites);
    }

    fn resolve_type_descriptor(&self, index: usize, fallback: &str) -> String {
        self.type_descriptors
            .and_then(|table| table.get(index))
            .cloned()
            .unwrap_or_else(|| fallback.to_owned())
    }

    /// Instance field name for a DEX field index, borrowed from the DEX table when present so hot
    /// iget/iput paths do not allocate a `String` per access.
    fn instance_field_name(&self, index: usize) -> std::borrow::Cow<'a, str> {
        match self.field_references.and_then(|table| table.get(index)) {
            Some(field) => std::borrow::Cow::Borrowed(field.name.as_str()),
            None => std::borrow::Cow::Owned(format!("field_{}", index)),
        }
    }

    fn resolve_field_reference(&self, index: usize) -> Option<&FieldReference> {
        self.field_references.and_then(|table| table.get(index))
    }

    pub fn attach_method_resolver(
        &mut self,
        references: &'a [MethodReference],
        lookup: &'a HashMap<(String, String, String), u32>,
    ) {
        self.method_references = Some(references);
        self.method_lookup = Some(lookup);
    }

    /// Attaches every DEX inventory and the runtime-method-to-DEX ownership map.
    /// DEX string/type/method/field indices are local to the DEX that owns the caller.
    pub fn attach_multi_dex_metadata(
        &mut self,
        inventories: &'a [Arc<ClassInventory>],
        method_dex_indices: &'a HashMap<u32, usize>,
    ) {
        self.dex_inventories = Some(inventories);
        self.method_dex_indices = Some(method_dex_indices);
    }

    /// Runs a class's `<clinit>` (superclass first) the first time guest code
    /// creates it, calls one of its static methods or touches a static field.
    /// Returns the instructions consumed.
    ///
    /// A failing initializer is reported through diagnostics and execution
    /// continues with whatever static state it managed to produce.
    fn ensure_class_initialized(
        &mut self,
        descriptor: &str,
        step_limit: usize,
        call_depth: usize,
    ) -> usize {
        let Some(lookup) = self.method_lookup else { return 0 };
        let Some(class) = self.hierarchy.get_class(descriptor) else { return 0 };
        if class.is_initialized {
            return 0;
        }
        let superclass = if class.is_interface() { None } else { class.superclass_descriptor.clone() };
        // Marked first: recursive access during initialization must not re-enter.
        if let Some(class) = self.hierarchy.get_class_mut(descriptor) {
            class.is_initialized = true;
        }
        let mut steps = match superclass {
            Some(parent) if call_depth < 64 => self.ensure_class_initialized(&parent, step_limit, call_depth + 1),
            _ => 0,
        };
        let key = (descriptor.to_owned(), "<clinit>".to_owned(), "()V".to_owned());
        let Some(id) = lookup.get(&key).copied().filter(|id| self.methods.contains_key(id)) else {
            return steps;
        };
        let mut trace = RuntimeStackTrace::new();
        let failure = match self.execute_internal(
            id, &[], step_limit.saturating_sub(steps), call_depth + 1, &mut trace,
        ) {
            Ok(report) => {
                steps += report.steps_executed;
                match report.stop_reason {
                    ExecutionStopReason::UncaughtException(exception) => Some(format!(
                        "threw {}: {:?}", exception.class_descriptor, exception.message
                    )),
                    ExecutionStopReason::StepLimitExceeded => Some("exceeded the instruction budget".to_owned()),
                    _ => None,
                }
            }
            Err(error) => Some(error),
        };
        if let (Some(diagnostics), Some(failure)) = (self.diagnostics, failure) {
            diagnostics.record_detailed(
                DiagnosticSeverity::RuntimeError, "ClassInitializer", "STATIC_INITIALIZER_FAILED",
                "A class static initializer did not complete; its static state may be partial",
                Some(&format!("{}: {}", descriptor, failure)),
                Some("Implement the framework or runtime behaviour named in the failure"),
            );
        }
        steps
    }

    pub fn execute_method(
        &mut self,
        method_id: u32,
        arguments: &[Value],
        step_limit: usize,
    ) -> Result<InterpreterReport, String> {
        let context = self.methods.get(&method_id)
            .map(|method| format!("{}->{}{}", method.class_descriptor, method.name, method.prototype))
            .unwrap_or_else(|| format!("method_id={}", method_id));
        let mut trace = RuntimeStackTrace::new();
        let result = self.execute_internal(method_id, arguments, step_limit, 0, &mut trace);
        if let (Some(diagnostics), Err(error)) = (self.diagnostics, &result) {
            diagnostics.record_detailed(
                DiagnosticSeverity::RuntimeError,
                "ART",
                "INTERPRETER_EXECUTION_FAILED",
                "Dalvik method execution failed",
                Some(&format!("{}: {}", context, error)),
                Some("Use the nested call-site/PC and opcode details to inspect DEX decoding, register use and unresolved framework calls"),
            );
        }
        result
    }

    fn execute_internal(
        &mut self,
        method_id: u32,
        arguments: &[Value],
        step_limit: usize,
        call_depth: usize,
        trace: &mut RuntimeStackTrace,
    ) -> Result<InterpreterReport, String> {
        if call_depth > 128 {
            if let Some(diagnostics) = self.diagnostics {
                diagnostics.record_detailed(
                    DiagnosticSeverity::RuntimeError, "ART", "CALL_DEPTH_LIMIT",
                    "Nested DEX method calls exceeded the runtime depth limit",
                    Some(&format!("method_id={} depth={} limit=128", method_id, call_depth)),
                    Some("Inspect recursive call paths and ensure the application is not stuck in unbounded recursion"),
                );
            }
            return Err("Call depth limit exceeded (128 frames)".into());
        }

        // The code map outlives this call, so frames borrow instead of copying it.
        let methods = self.methods;
        let Some(m) = methods.get(&method_id) else {
            if let Some(diagnostics) = self.diagnostics {
                diagnostics.record_detailed(
                    DiagnosticSeverity::MissingApi, "MethodResolver", "METHOD_ID_NOT_FOUND",
                    "Runtime method ID is not present in the loaded code map",
                    Some(&format!("method_id={} call_depth={}", method_id, call_depth)),
                    Some("Verify DEX method-index to runtime-method-ID mapping and whether the referenced class/method was loaded"),
                );
            }
            return Err(format!("Method ID {} not found", method_id));
        };
        let code_units: &[u16] = &m.code_units;
        let (registers_size, ins_size) = (m.registers_size, m.ins_size);
        let try_blocks = &m.try_blocks;
        let (method_class, method_name, method_proto) =
            (m.class_descriptor.as_str(), m.name.as_str(), m.prototype.as_str());
        // Intrinsic arms shadow `method_name`/`method_class` with lookup targets
        // (e.g. getDeclaredMethod's reflected name); exception raising needs the
        // executing frame's own identity, kept under dedicated names.
        let raising_frame_class = method_class;
        let raising_frame_name = method_name;
        let raising_frame_proto = method_proto;

        if code_units.is_empty() {
            return Ok(InterpreterReport {
                stop_reason: ExecutionStopReason::ReturnedVoid,
                steps_executed: 0,
            });
        }

        let mut rf = RegisterFile::new(registers_size);

        // Map arguments into incoming registers (high end of register window)
        let incoming_start = registers_size.saturating_sub(ins_size);
        let mut reg_idx = incoming_start as u16;
        for arg in arguments {
            match *arg {
                Value::Int(v) => {
                    let _ = rf.write_int(reg_idx, v);
                    reg_idx += 1;
                }
                Value::Long(v) => {
                    let _ = rf.write_long(reg_idx, v);
                    reg_idx += 2;
                }
                Value::Float(v) => {
                    let _ = rf.write_float(reg_idx, v);
                    reg_idx += 1;
                }
                Value::Double(v) => {
                    let _ = rf.write_double(reg_idx, v);
                    reg_idx += 2;
                }
                Value::Object(v) => {
                    let _ = rf.write_object(reg_idx, v);
                    reg_idx += 1;
                }
                Value::Null => {
                    let _ = rf.write_object(reg_idx, 0);
                    reg_idx += 1;
                }
            }
        }

        let mut pc = 0usize;
        let mut steps = 0usize;
        let mut pending_result: Option<Value> = None;
        let mut pending_exception: Option<u32> = None;
        let mut previous_pc: Option<usize> = None;
        // Only count a loop as stuck when execution revisits the same backward-edge
        // PC with an identical register snapshot and nothing outside the registers
        // can have changed (no calls or stores). Snapshots start late and are
        // sampled so ordinary compute loops pay almost nothing.
        let mut repeated_loop_states: HashMap<(usize, Vec<u32>), u16> = HashMap::new();
        let mut quiet_back_edges = 0u32;
        // The defining DEX of this method never changes during the frame.
        let frame_inventory: Option<&'a ClassInventory> = match (self.dex_inventories, self.method_dex_indices) {
            (Some(inventories), Some(owners)) => owners.get(&method_id)
                .and_then(|index| inventories.get(*index))
                .map(|inventory| &**inventory),
            _ => None,
        };

        while pc < code_units.len() && steps < step_limit {
            let back_edge = previous_pc.is_some_and(|previous| pc <= previous);
            if back_edge {
                quiet_back_edges = quiet_back_edges.saturating_add(1);
            }
            if back_edge && quiet_back_edges > 256 && quiet_back_edges % 16 == 0 {
                let key = (pc, rf.raw_slice().to_vec());
                if repeated_loop_states.len() >= 4096 && !repeated_loop_states.contains_key(&key) {
                    repeated_loop_states.clear();
                }
                let visits = repeated_loop_states.entry(key).or_insert(0);
                *visits = visits.saturating_add(1);
                if *visits >= 64 {
                    if let Some(diagnostics) = self.diagnostics {
                        diagnostics.record_detailed(
                            DiagnosticSeverity::RuntimeError,
                            "ART",
                            "CONFIRMED_STALLED_DEX_LOOP",
                            "Stopped a confirmed non-progressing Dalvik loop",
                            Some(&format!(
                                "{}->{}{} repeatedly revisited PC {} with an identical register state ({} back-edge visits)",
                                method_class, method_name, method_proto, pc, *visits
                            )),
                            Some("The interpreter stopped only after the same backward-edge PC and every register value repeated 64 times"),
                        );
                    }
                    return Ok(InterpreterReport {
                        stop_reason: ExecutionStopReason::StepLimitExceeded,
                        steps_executed: steps,
                    });
                }
            }
            previous_pc = Some(pc);
            // Restore the active caller's DEX tables after nested calls. A method
            // index such as method@0007 or field@0007 has meaning only in its
            // defining DEX; using classes.dex tables for classes2.dex corrupts dispatch.
            if let Some(inventory) = frame_inventory {
                self.use_dex_tables(inventory);
            }
            steps += 1;
            let first = code_units[pc];
            let op = (first & 0xff) as u8;
            let a8 = (first >> 8) as u16;
            let a4 = ((first >> 8) & 0x0f) as u16;
            let b4 = (first >> 12) as u16;

            if op != 0x0a && op != 0x0b && op != 0x0c {
                pending_result = None;
            }

            // Calls, stores and monitor operations are observable progress.
            if matches!(op, 0x1d | 0x1e | 0x26 | 0x4b..=0x51 | 0x59..=0x5f | 0x67..=0x6d | 0x6e..=0x78) {
                quiet_back_edges = 0;
                if !repeated_loop_states.is_empty() {
                    repeated_loop_states.clear();
                }
            }

            // Static access and instantiation initialize the class first.
            let initializes = match op {
                0x22 => self.type_descriptors
                    .and_then(|table| table.get(usize::from(*code_units.get(pc + 1)?))),
                0x60..=0x6d => self.field_references
                    .and_then(|table| table.get(usize::from(*code_units.get(pc + 1)?)))
                    .map(|field| &field.class_descriptor),
                0x71 | 0x77 => self.method_references
                    .and_then(|table| table.get(usize::from(*code_units.get(pc + 1)?)))
                    .map(|method| &method.class_descriptor),
                _ => None,
            };
            if let Some(descriptor) = initializes {
                let used = self.ensure_class_initialized(
                    descriptor, step_limit.saturating_sub(steps), call_depth,
                );
                steps += used;
                // A failed initializer still replaced the DEX tables in use.
                if let Some(inventory) = frame_inventory {
                    self.use_dex_tables(inventory);
                }
            }

            match op {
                0x00 => pc += 1, // nop
                0x01 => { // move vA, vB
                    let v = rf.read_int(b4).map_err(|e| format!("Invalid reg {}", e))?;
                    rf.write_int(a4, v).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 1;
                }
                0x02 => { // move/from16 vAA, vBBBB
                    let b = code_units[pc + 1];
                    let v = rf.read_int(b).map_err(|e| format!("Invalid reg {}", e))?;
                    rf.write_int(a8, v).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0x03 => { // move/16 vAAAA, vBBBB
                    let a = code_units[pc + 1];
                    let b = code_units[pc + 2];
                    let v = rf.read_int(b).map_err(|e| format!("Invalid reg {}", e))?;
                    rf.write_int(a, v).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 3;
                }
                0x04 => { // move-wide vA, vB
                    let v = rf.read_long(b4).map_err(|e| format!("Invalid reg {}", e))?;
                    rf.write_long(a4, v).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 1;
                }
                0x05 => { // move-wide/from16 vAA, vBBBB
                    let b = code_units[pc + 1];
                    let v = rf.read_long(b).map_err(|e| format!("Invalid reg {}", e))?;
                    rf.write_long(a8, v).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0x06 => { // move-wide/16 vAAAA, vBBBB
                    let a = code_units[pc + 1];
                    let b = code_units[pc + 2];
                    let v = rf.read_long(b).map_err(|e| format!("Invalid reg {}", e))?;
                    rf.write_long(a, v).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 3;
                }
                0x07..=0x09 => { // move-object variants
                    let src = if op == 0x07 { b4 } else if op == 0x08 { code_units[pc + 1] } else { code_units[pc + 2] };
                    let dst = if op == 0x07 { a4 } else if op == 0x08 { a8 } else { code_units[pc + 1] };
                    let v = rf.read_object(src).map_err(|e| format!("Invalid reg {}", e))?;
                    rf.write_object(dst, v).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += if op == 0x07 { 1 } else if op == 0x08 { 2 } else { 3 };
                }
                0x0a => { // move-result (int or float; preserve the 32-bit register representation)
                    match pending_result.take() {
                        Some(Value::Int(value)) => rf.write_int(a8, value).map_err(|e| format!("Invalid reg {}", e))?,
                        Some(Value::Float(value)) => rf.write_float(a8, value).map_err(|e| format!("Invalid reg {}", e))?,
                        Some(other) => return Err(format!("move-result expected int or float, received {:?}", other)),
                        None => return Err("move-result without preceding invoke".into()),
                    }
                    pc += 1;
                }
                0x0c => { // move-result-object
                    match pending_result.take() {
                        Some(Value::Object(value)) => rf.write_object(a8, value).map_err(|e| format!("Invalid reg {}", e))?,
                        Some(Value::Null) => rf.write_object(a8, 0).map_err(|e| format!("Invalid reg {}", e))?,
                        Some(other) => return Err(format!("move-result-object expected object, received {:?}", other)),
                        None => return Err("move-result-object without preceding invoke".into()),
                    }
                    pc += 1;
                }
                0x0b => { // move-result-wide (long or double; preserve both register words)
                    match pending_result.take() {
                        Some(Value::Long(value)) => rf.write_long(a8, value).map_err(|e| format!("Invalid reg {}", e))?,
                        Some(Value::Double(value)) => rf.write_double(a8, value).map_err(|e| format!("Invalid reg {}", e))?,
                        Some(other) => return Err(format!("move-result-wide expected long or double, received {:?}", other)),
                        None => return Err("move-result-wide without preceding invoke".into()),
                    }
                    pc += 1;
                }
                0x0d => { // move-exception vAA
                    if let Some(ex_id) = pending_exception.take() {
                        rf.write_object(a8, ex_id).map_err(|e| format!("Invalid reg {}", e))?;
                    } else {
                        return Err("move-exception without pending exception".into());
                    }
                    pc += 1;
                }
                0x0e => { // return-void
                    return Ok(InterpreterReport {
                        stop_reason: ExecutionStopReason::ReturnedVoid,
                        steps_executed: steps,
                    });
                }
                0x0f => { // return vAA
                    let val = rf.read_int(a8).map_err(|e| format!("Invalid reg {}", e))?;
                    return Ok(InterpreterReport {
                        stop_reason: ExecutionStopReason::ReturnedValue(Value::Int(val)),
                        steps_executed: steps,
                    });
                }
                0x10 => { // return-wide vAA
                    let val = rf.read_long(a8).map_err(|e| format!("Invalid reg {}", e))?;
                    return Ok(InterpreterReport {
                        stop_reason: ExecutionStopReason::ReturnedValue(Value::Long(val)),
                        steps_executed: steps,
                    });
                }
                0x11 => { // return-object vAA
                    let val = rf.read_object(a8).map_err(|e| format!("Invalid reg {}", e))?;
                    return Ok(InterpreterReport {
                        stop_reason: ExecutionStopReason::ReturnedValue(Value::Object(val)),
                        steps_executed: steps,
                    });
                }
                0x12 => { // const/4 vA, #+B
                    let lit = ((first >> 12) as i16) << 12 >> 12;
                    rf.write_int(a4, lit as i32).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 1;
                }
                0x13 => { // const/16 vAA, #+BBBB
                    let lit = code_units[pc + 1] as i16 as i32;
                    rf.write_int(a8, lit).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0x14 => { // const vAA, #+BBBBBBBB
                    let bits = (code_units[pc + 1] as u32) | ((code_units[pc + 2] as u32) << 16);
                    rf.write_int(a8, bits as i32).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 3;
                }
                0x15 => { // const/high16 vAA, #+BBBB0000
                    let val = (code_units[pc + 1] as i16 as i32) << 16;
                    rf.write_int(a8, val).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0x16 => { // const-wide/16 vAA, #+BBBB
                    let lit = code_units[pc + 1] as i16 as i64;
                    rf.write_long(a8, lit).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0x17 => { // const-wide/32 vAA, #+BBBBBBBB
                    let bits = (code_units[pc + 1] as u32) | ((code_units[pc + 2] as u32) << 16);
                    rf.write_long(a8, bits as i32 as i64).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 3;
                }
                0x18 => { // const-wide vAA, #+BBBBBBBBBBBBBBBB
                    let w0 = code_units[pc + 1] as u64;
                    let w1 = code_units[pc + 2] as u64;
                    let w2 = code_units[pc + 3] as u64;
                    let w3 = code_units[pc + 4] as u64;
                    let bits = w0 | (w1 << 16) | (w2 << 32) | (w3 << 48);
                    rf.write_long(a8, bits as i64).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 5;
                }
                0x19 => { // const-wide/high16 vAA, #+BBBB000000000000
                    let bits = (code_units[pc + 1] as u64) << 48;
                    rf.write_long(a8, bits as i64).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0x1c => { // const-class vAA, type@BBBB (21c)
                    let type_index = *code_units.get(pc + 1)
                        .ok_or_else(|| format!("Truncated const-class operand at PC {}", pc))? as usize;
                    let descriptor = self.type_descriptors
                        .and_then(|types| types.get(type_index))
                        .cloned()
                        .filter(|descriptor| !descriptor.is_empty())
                        .ok_or_else(|| format!(
                            "Invalid const-class type index {} at PC {} in {}->{}{}",
                            type_index, pc, method_class, method_name, method_proto
                        ))?;

                    let mirror_id = self.get_or_create_class_mirror(&descriptor)?;
                    rf.write_object(a8, mirror_id).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0x1a | 0x1b => { // const-string, const-string/jumbo
                    let str_idx = if op == 0x1a {
                        code_units[pc + 1] as usize
                    } else {
                        (code_units[pc + 1] as usize) | ((code_units[pc + 2] as usize) << 16)
                    };
                    let text = self.strings.get(str_idx).cloned().unwrap_or_default();
                    let str_id = self.heap.allocate_string(&text).map_err(|e| format!("{:?}", e))?;
                    rf.write_object(a8, str_id).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += if op == 0x1a { 2 } else { 3 };
                }
                0x1d => { // monitor-enter vAA
                    let obj = rf.read_object(a8).map_err(|e| format!("Invalid reg {}", e))?;
                    self.monitors.monitor_enter(obj, 1).map_err(|e| format!("{:?}", e))?;
                    pc += 1;
                }
                0x1e => { // monitor-exit vAA
                    let obj = rf.read_object(a8).map_err(|e| format!("Invalid reg {}", e))?;
                    self.monitors.monitor_exit(obj, 1).map_err(|e| format!("{:?}", e))?;
                    pc += 1;
                }
                0x1f => { // check-cast vAA, type@BBBB
                    let obj_id = rf.read_object(a8).map_err(|e| format!("Invalid reg {}", e))?;
                    if obj_id != 0 {
                        let type_idx = code_units[pc + 1] as usize;
                        let target_type = self.resolve_type_descriptor(type_idx, "Ljava/lang/Object;");
                        let actual_class = self.heap.get(obj_id)
                            .map_err(|e| format!("{:?}", e))?
                            .class_descriptor()
                            .to_owned();
                        if !self.hierarchy.is_assignable_from(&target_type, &actual_class) {
                            let exception_id = self.heap.allocate_instance("Ljava/lang/ClassCastException;")
                                .map_err(|e| format!("{:?}", e))?;
                            return Ok(InterpreterReport {
                                stop_reason: ExecutionStopReason::UncaughtException(ThrownException {
                                    exception_object: exception_id,
                                    class_descriptor: "Ljava/lang/ClassCastException;".into(),
                                    message: Some(format!("Cannot cast {} to {}", actual_class, target_type)),
                                    stack_trace: trace.clone(),
                                }),
                                steps_executed: steps,
                            });
                        }
                    }
                    pc += 2;
                }
                0x20 => { // instance-of vA, vB, type@CCCC
                    let obj_id = rf.read_object(b4).map_err(|e| format!("Invalid reg {}", e))?;
                    let matches = if obj_id == 0 {
                        0
                    } else {
                        let type_idx = code_units[pc + 1] as usize;
                        let target_type = self.resolve_type_descriptor(type_idx, "Ljava/lang/Object;");
                        let actual_obj = self.heap.get(obj_id).map_err(|e| format!("{:?}", e))?;
                        if self.hierarchy.is_assignable_from(&target_type, actual_obj.class_descriptor()) {
                            1
                        } else {
                            0
                        }
                    };
                    rf.write_int(a4, matches).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0x21 => { // array-length vA, vB
                    let arr_id = rf.read_object(b4).map_err(|e| format!("Invalid reg {}", e))?;
                    let len = self.heap.array_length(arr_id).map_err(|e| format!("{:?}", e))?;
                    rf.write_int(a4, len as i32).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 1;
                }
                0x22 => { // new-instance vAA, type@BBBB
                    let type_idx = code_units[pc + 1] as usize;
                    // Borrowed from the DEX table: no per-allocation String clone.
                    let descriptor: &'a str = self.type_descriptors
                        .and_then(|table| table.get(type_idx))
                        .map(String::as_str)
                        .unwrap_or("Ljava/lang/Object;");
                    // Strings are heap string objects: `<init>` fills this one in.
                    let id = if descriptor == "Ljava/lang/String;" {
                        self.heap.allocate_string("")
                    } else {
                        self.heap.allocate_instance(descriptor)
                    }.map_err(|e| format!("{:?}", e))?;
                    rf.write_object(a8, id).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0x23 => { // new-array vA, vB, type@CCCC
                    let len = rf.read_int(b4).map_err(|e| format!("Invalid reg {}", e))?;
                    let type_idx = code_units[pc + 1] as usize;
                    let elem_type: &'a str = self.type_descriptors
                        .and_then(|table| table.get(type_idx))
                        .map(String::as_str)
                        .unwrap_or("[I");
                    let id = self.heap.allocate_array(elem_type, len).map_err(|e| format!("{:?}", e))?;
                    rf.write_object(a4, id).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0x24 => { // filled-new-array {vC, vD, vE, vF, vG}, type@BBBB
                    let type_idx = code_units[pc + 1] as usize;
                    let count = ((first >> 12) & 0x0f) as usize;
                    let packed = code_units[pc + 2];
                    let candidate_regs = [
                        packed & 0x0f,
                        (packed >> 4) & 0x0f,
                        (packed >> 8) & 0x0f,
                        (packed >> 12) & 0x0f,
                        ((first >> 8) & 0x0f) as u16,
                    ];
                    let elem_type = self.resolve_type_descriptor(type_idx, "[I");
                    let arr_id = self.heap.allocate_array(&elem_type, count as i32).map_err(|e| format!("{:?}", e))?;
                    for (i, &reg) in candidate_regs[..count].iter().enumerate() {
                        let v = rf.read_int(reg).map_err(|e| format!("Invalid reg {}", e))?;
                        self.heap.set_array_element(arr_id, i as i32, Value::Int(v)).map_err(|e| format!("{:?}", e))?;
                    }
                    pending_result = Some(Value::Object(arr_id));
                    pc += 3;
                }
                0x25 => { // filled-new-array/range {vCCCC .. vNNNN}, type@BBBB
                    let count = a8 as usize;
                    let type_idx = code_units[pc + 1] as usize;
                    let start_reg = code_units[pc + 2];
                    let elem_type = self.resolve_type_descriptor(type_idx, "[I");
                    let arr_id = self.heap.allocate_array(&elem_type, count as i32).map_err(|e| format!("{:?}", e))?;
                    for i in 0..count {
                        let reg = start_reg + i as u16;
                        let v = rf.read_int(reg).map_err(|e| format!("Invalid reg {}", e))?;
                        self.heap.set_array_element(arr_id, i as i32, Value::Int(v)).map_err(|e| format!("{:?}", e))?;
                    }
                    pending_result = Some(Value::Object(arr_id));
                    pc += 3;
                }
                0x26 => { // fill-array-data vAA, +BBBBBBBB
                    let arr_id = rf.read_object(a8).map_err(|e| format!("Invalid reg {}", e))?;
                    let lo = code_units[pc + 1] as u32;
                    let hi = code_units[pc + 2] as u32;
                    let delta = ((hi << 16) | lo) as i32 as isize;
                    let payload_pc = (pc as isize + delta) as usize;
                    if payload_pc + 4 <= code_units.len() && code_units[payload_pc] == 0x0300 {
                        let elem_width = code_units[payload_pc + 1] as usize;
                        let size_lo = code_units[payload_pc + 2] as u32;
                        let size_hi = code_units[payload_pc + 3] as u32;
                        let size = ((size_hi << 16) | size_lo) as usize;
                        let data_start = payload_pc + 4;
                        if elem_width == 1 {
                            for i in 0..size {
                                let word = code_units[data_start + i / 2];
                                let b = if i % 2 == 0 { (word & 0xff) as u8 } else { (word >> 8) as u8 } as i8 as i32;
                                let _ = self.heap.set_array_element(arr_id, i as i32, Value::Int(b));
                            }
                        } else if elem_width == 2 {
                            for i in 0..size {
                                let w = code_units[data_start + i] as i16 as i32;
                                let _ = self.heap.set_array_element(arr_id, i as i32, Value::Int(w));
                            }
                        } else if elem_width == 4 {
                            for i in 0..size {
                                let wlo = code_units[data_start + i * 2] as u32;
                                let whi = code_units[data_start + i * 2 + 1] as u32;
                                let val = ((whi << 16) | wlo) as i32;
                                let _ = self.heap.set_array_element(arr_id, i as i32, Value::Int(val));
                            }
                        }
                    }
                    pc += 3;
                }
                0x27 => { // throw vAA
                    let ex_id = rf.read_object(a8).map_err(|e| format!("Invalid reg {}", e))?;
                    if ex_id == 0 {
                        let npe_id = self.heap.allocate_instance("Ljava/lang/NullPointerException;").map_err(|e| format!("{:?}", e))?;
                        return Ok(InterpreterReport {
                            stop_reason: ExecutionStopReason::UncaughtException(ThrownException {
                                exception_object: npe_id,
                                class_descriptor: "Ljava/lang/NullPointerException;".into(),
                                message: Some("throw with null exception".into()),
                                stack_trace: trace.clone(),
                            }),
                            steps_executed: steps,
                        });
                    }
                    let obj = self.heap.get(ex_id).map_err(|e| format!("{:?}", e))?;
                    let ex_desc = obj.class_descriptor().to_owned();

                    // Check if current method has a matching catch block covering PC
                    let mut caught_pc = None;
                    for block in try_blocks.iter() {
                        if block.covers(pc) {
                            if let Some(target) = block.find_handler(&ex_desc, |t, s| self.hierarchy.is_assignable_from(t, s)) {
                                caught_pc = Some(target);
                                break;
                            }
                        }
                    }

                    if let Some(target) = caught_pc {
                        pending_exception = Some(ex_id);
                        pc = target;
                        continue;
                    } else {
                        trace.push_frame(&method_class, &method_name, &method_proto, pc);
                        return Ok(InterpreterReport {
                            stop_reason: ExecutionStopReason::UncaughtException(ThrownException {
                                exception_object: ex_id,
                                message: self.heap.get_instance_field(ex_id, "detailMessage").ok()
                                    .and_then(|value| value.as_object())
                                    .and_then(|id| self.heap.get_string(id).ok().map(str::to_owned)),
                                class_descriptor: ex_desc,
                                stack_trace: trace.clone(),
                            }),
                            steps_executed: steps,
                        });
                    }
                }
                0x28 => { // goto +AA
                    let delta = (first >> 8) as u8 as i8 as isize;
                    pc = (pc as isize + delta) as usize;
                }
                0x29 => { // goto/16 +AAAA
                    let delta = code_units[pc + 1] as i16 as isize;
                    pc = (pc as isize + delta) as usize;
                }
                0x2a => { // goto/32 +AAAAAAAA
                    let lo = code_units[pc + 1] as u32;
                    let hi = code_units[pc + 2] as u32;
                    let delta = ((hi << 16) | lo) as i32 as isize;
                    pc = (pc as isize + delta) as usize;
                }
                0x2b => { // packed-switch vAA, +BBBBBBBB
                    let val = rf.read_int(a8).map_err(|e| format!("Invalid reg {}", e))?;
                    let lo = code_units[pc + 1] as u32;
                    let hi = code_units[pc + 2] as u32;
                    let offset = ((hi << 16) | lo) as i32 as isize;
                    let payload_pc = (pc as isize + offset) as usize;
                    if payload_pc + 4 <= code_units.len() && code_units[payload_pc] == 0x0100 {
                        let size = code_units[payload_pc + 1] as usize;
                        let first_key = ((code_units[payload_pc + 3] as u32) << 16 | (code_units[payload_pc + 2] as u32)) as i32;
                        let key_offset = val - first_key;
                        if key_offset >= 0 && (key_offset as usize) < size {
                            let target_idx = payload_pc + 4 + (key_offset as usize) * 2;
                            if target_idx + 1 < code_units.len() {
                                let tlo = code_units[target_idx] as u32;
                                let thi = code_units[target_idx + 1] as u32;
                                let target_delta = ((thi << 16) | tlo) as i32 as isize;
                                pc = (pc as isize + target_delta) as usize;
                                continue;
                            }
                        }
                    }
                    pc += 3;
                }
                0x2c => { // sparse-switch vAA, +BBBBBBBB
                    let val = rf.read_int(a8).map_err(|e| format!("Invalid reg {}", e))?;
                    let lo = code_units[pc + 1] as u32;
                    let hi = code_units[pc + 2] as u32;
                    let offset = ((hi << 16) | lo) as i32 as isize;
                    let payload_pc = (pc as isize + offset) as usize;
                    let mut branched = false;
                    if payload_pc + 2 <= code_units.len() && code_units[payload_pc] == 0x0200 {
                        let size = code_units[payload_pc + 1] as usize;
                        let keys_start = payload_pc + 2;
                        let targets_start = keys_start + size * 2;
                        for i in 0..size {
                            let klo = code_units[keys_start + i * 2] as u32;
                            let khi = code_units[keys_start + i * 2 + 1] as u32;
                            let k = ((khi << 16) | klo) as i32;
                            if k == val {
                                let tlo = code_units[targets_start + i * 2] as u32;
                                let thi = code_units[targets_start + i * 2 + 1] as u32;
                                let target_delta = ((thi << 16) | tlo) as i32 as isize;
                                pc = (pc as isize + target_delta) as usize;
                                branched = true;
                                break;
                            }
                        }
                    }
                    if !branched {
                        pc += 3;
                    }
                }
                0x2d..=0x31 => { // comparisons: cmpl-float, cmpg-float, cmpl-double, cmpg-double, cmp-long
                    match op {
                        0x2d => { // cmpl-float
                            let second = code_units[pc + 1];
                            let b = rf.read_float((second & 0xff) as u16).map_err(|e| format!("Invalid reg {}", e))?;
                            let c = rf.read_float((second >> 8) as u16).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_int(a8, cmpl_float(b, c)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x2e => { // cmpg-float
                            let second = code_units[pc + 1];
                            let b = rf.read_float((second & 0xff) as u16).map_err(|e| format!("Invalid reg {}", e))?;
                            let c = rf.read_float((second >> 8) as u16).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_int(a8, cmpg_float(b, c)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x2f => { // cmpl-double
                            let second = code_units[pc + 1];
                            let b = rf.read_double((second & 0xff) as u16).map_err(|e| format!("Invalid reg {}", e))?;
                            let c = rf.read_double((second >> 8) as u16).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_int(a8, cmpl_double(b, c)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x30 => { // cmpg-double
                            let second = code_units[pc + 1];
                            let b = rf.read_double((second & 0xff) as u16).map_err(|e| format!("Invalid reg {}", e))?;
                            let c = rf.read_double((second >> 8) as u16).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_int(a8, cmpg_double(b, c)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x31 => { // cmp-long
                            let second = code_units[pc + 1];
                            let b = rf.read_long((second & 0xff) as u16).map_err(|e| format!("Invalid reg {}", e))?;
                            let c = rf.read_long((second >> 8) as u16).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_int(a8, cmp_long(b, c)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        _ => {}
                    }
                    pc += 2;
                }
                0x32..=0x37 => { // if-test vA, vB, +CCCC
                    let lhs = rf.read_int(a4).map_err(|e| format!("Invalid reg {}", e))?;
                    let rhs = rf.read_int(b4).map_err(|e| format!("Invalid reg {}", e))?;
                    let delta = code_units[pc + 1] as i16 as isize;
                    let take = match op {
                        0x32 => lhs == rhs,
                        0x33 => lhs != rhs,
                        0x34 => lhs < rhs,
                        0x35 => lhs >= rhs,
                        0x36 => lhs > rhs,
                        _ => lhs <= rhs,
                    };
                    pc = if take { (pc as isize + delta) as usize } else { pc + 2 };
                }
                0x38..=0x3d => { // if-testz vAA, +BBBB
                    let v = rf.read_int(a8).map_err(|e| format!("Invalid reg {}", e))?;
                    let delta = code_units[pc + 1] as i16 as isize;
                    let take = match op {
                        0x38 => v == 0,
                        0x39 => v != 0,
                        0x3a => v < 0,
                        0x3b => v >= 0,
                        0x3c => v > 0,
                        _ => v <= 0,
                    };
                    pc = if take { (pc as isize + delta) as usize } else { pc + 2 };
                }
                0x44 | 0x47..=0x4a => { // aget, aget-boolean/byte/char/short
                    let second = code_units[pc + 1];
                    let arr_reg = (second & 0xff) as u16;
                    let idx_reg = (second >> 8) as u16;
                    let arr_id = rf.read_object(arr_reg).map_err(|e| format!("Invalid reg {}", e))?;
                    let idx = rf.read_int(idx_reg).map_err(|e| format!("Invalid reg {}", e))?;
                    let val = self.heap.get_array_element(arr_id, idx).map_err(|e| format!("{:?}", e))?;
                    let raw = val.as_int();
                    let normalized = match op {
                        0x47 => raw & 0x1,          // aget-boolean
                        0x48 => (raw as i8) as i32, // aget-byte
                        0x49 => (raw as u16) as i32,// aget-char
                        0x4a => (raw as i16) as i32,// aget-short
                        _ => raw,                   // aget
                    };
                    rf.write_int(a8, normalized).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0x45 => { // aget-wide
                    let second = code_units[pc + 1];
                    let arr_reg = (second & 0xff) as u16;
                    let idx_reg = (second >> 8) as u16;
                    let arr_id = rf.read_object(arr_reg).map_err(|e| format!("Invalid reg {}", e))?;
                    let idx = rf.read_int(idx_reg).map_err(|e| format!("Invalid reg {}", e))?;
                    let val = self.heap.get_array_element(arr_id, idx).map_err(|e| format!("{:?}", e))?;
                    rf.write_long(a8, val.as_long()).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0x46 => { // aget-object
                    let second = code_units[pc + 1];
                    let arr_reg = (second & 0xff) as u16;
                    let idx_reg = (second >> 8) as u16;
                    let arr_id = rf.read_object(arr_reg).map_err(|e| format!("Invalid reg {}", e))?;
                    let idx = rf.read_int(idx_reg).map_err(|e| format!("Invalid reg {}", e))?;
                    let val = self.heap.get_array_element(arr_id, idx).map_err(|e| format!("{:?}", e))?;
                    rf.write_object(a8, val.as_object().unwrap_or(0)).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0x4b | 0x4e..=0x51 => { // aput, aput-boolean/byte/char/short
                    let second = code_units[pc + 1];
                    let arr_reg = (second & 0xff) as u16;
                    let idx_reg = (second >> 8) as u16;
                    let arr_id = rf.read_object(arr_reg).map_err(|e| format!("Invalid reg {}", e))?;
                    let idx = rf.read_int(idx_reg).map_err(|e| format!("Invalid reg {}", e))?;
                    let raw = rf.read_int(a8).map_err(|e| format!("Invalid reg {}", e))?;
                    let normalized = match op {
                        0x4e => raw & 0x1,          // aput-boolean
                        0x4f => (raw as i8) as i32, // aput-byte
                        0x50 => (raw as u16) as i32,// aput-char
                        0x51 => (raw as i16) as i32,// aput-short
                        _ => raw,                   // aput
                    };
                    self.heap.set_array_element(arr_id, idx, Value::Int(normalized)).map_err(|e| format!("{:?}", e))?;
                    pc += 2;
                }
                0x4c => { // aput-wide
                    let second = code_units[pc + 1];
                    let arr_reg = (second & 0xff) as u16;
                    let idx_reg = (second >> 8) as u16;
                    let arr_id = rf.read_object(arr_reg).map_err(|e| format!("Invalid reg {}", e))?;
                    let idx = rf.read_int(idx_reg).map_err(|e| format!("Invalid reg {}", e))?;
                    let val = rf.read_long(a8).map_err(|e| format!("Invalid reg {}", e))?;
                    self.heap.set_array_element(arr_id, idx, Value::Long(val)).map_err(|e| format!("{:?}", e))?;
                    pc += 2;
                }
                0x4d => { // aput-object
                    let second = code_units[pc + 1];
                    let arr_reg = (second & 0xff) as u16;
                    let idx_reg = (second >> 8) as u16;
                    let arr_id = rf.read_object(arr_reg).map_err(|e| format!("Invalid reg {}", e))?;
                    let idx = rf.read_int(idx_reg).map_err(|e| format!("Invalid reg {}", e))?;
                    let val = rf.read_object(a8).map_err(|e| format!("Invalid reg {}", e))?;
                    self.heap.set_array_element(arr_id, idx, Value::Object(val)).map_err(|e| format!("{:?}", e))?;
                    pc += 2;
                }
                0x52 | 0x55..=0x58 => { // iget, iget-boolean/byte/char/short
                    let obj_id = rf.read_object(b4).map_err(|e| format!("Invalid reg {}", e))?;
                    let field_idx = code_units[pc + 1] as usize;
                    let field_name = self.instance_field_name(field_idx);
                    let val = self.heap.get_instance_field(obj_id, &field_name).map_err(|e| format!("{:?}", e))?;
                    rf.write_int(a4, val.as_int()).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0x53 => { // iget-wide
                    let obj_id = rf.read_object(b4).map_err(|e| format!("Invalid reg {}", e))?;
                    let field_idx = code_units[pc + 1] as usize;
                    let field_name = self.instance_field_name(field_idx);
                    let val = self.heap.get_instance_field(obj_id, &field_name).map_err(|e| format!("{:?}", e))?;
                    rf.write_long(a4, val.as_long()).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0x54 => { // iget-object
                    let obj_id = rf.read_object(b4).map_err(|e| format!("Invalid reg {}", e))?;
                    let field_idx = code_units[pc + 1] as usize;
                    let field_name = self.instance_field_name(field_idx);
                    let val = self.heap.get_instance_field(obj_id, &field_name).map_err(|e| format!("{:?}", e))?;
                    rf.write_object(a4, val.as_object().unwrap_or(0)).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0x59 | 0x5c..=0x5f => { // iput, iput-boolean/byte/char/short
                    let obj_id = rf.read_object(b4).map_err(|e| format!("Invalid reg {}", e))?;
                    let field_idx = code_units[pc + 1] as usize;
                    let field_name = self.instance_field_name(field_idx);
                    let val = rf.read_int(a4).map_err(|e| format!("Invalid reg {}", e))?;
                    self.heap.set_instance_field(obj_id, &field_name, Value::Int(val)).map_err(|e| format!("{:?}", e))?;
                    pc += 2;
                }
                0x5a => { // iput-wide
                    let obj_id = rf.read_object(b4).map_err(|e| format!("Invalid reg {}", e))?;
                    let field_idx = code_units[pc + 1] as usize;
                    let field_name = self.instance_field_name(field_idx);
                    let val = rf.read_long(a4).map_err(|e| format!("Invalid reg {}", e))?;
                    self.heap.set_instance_field(obj_id, &field_name, Value::Long(val)).map_err(|e| format!("{:?}", e))?;
                    pc += 2;
                }
                0x5b => { // iput-object
                    let obj_id = rf.read_object(b4).map_err(|e| format!("Invalid reg {}", e))?;
                    let field_idx = code_units[pc + 1] as usize;
                    let field_name = self.instance_field_name(field_idx);
                    let val = rf.read_object(a4).map_err(|e| format!("Invalid reg {}", e))?;
                    self.heap.set_instance_field(obj_id, &field_name, Value::Object(val)).map_err(|e| format!("{:?}", e))?;
                    pc += 2;
                }
                0x60..=0x66 => { // sget variants
                    let field_idx = code_units[pc + 1] as usize;
                    let field = self.resolve_field_reference(field_idx);
                    let field_name = field.map(|reference| reference.name.clone()).unwrap_or_else(|| format!("sfield_{}", field_idx));
                    let field_owner = field.map(|reference| reference.class_descriptor.clone()).unwrap_or_else(|| method_class.to_owned());
                    let key = (field_owner, field_name);
                    // `Integer.TYPE` and friends are the primitive Class mirrors.
                    let val = match crate::framework_core::primitive_type_descriptor(&key.0, &key.1) {
                        Some(primitive) => Value::Object(self.get_or_create_class_mirror(primitive)?),
                        None if key.0 == "Lsun/misc/Unsafe;" && key.1 == "theUnsafe" => {
                            Value::Object(self.get_or_allocate_unsafe_singleton()?)
                        }
                        None => match self.read_static_field(&key) {
                            Value::Int(0) if op == 0x62 && Self::looks_like_framework_enum_constant(&key.0, &key.1) => {
                                Value::Object(self.framework_enum_constant(&key)?)
                            }
                            other => other,
                        },
                    };
                    if op == 0x61 {
                        rf.write_long(a8, val.as_long()).map_err(|e| format!("Invalid reg {}", e))?;
                    } else if op == 0x62 {
                        rf.write_object(a8, val.as_object().unwrap_or(0)).map_err(|e| format!("Invalid reg {}", e))?;
                    } else {
                        // DEX boolean/byte/char/short gets must normalize the value
                        // to the source field width before placing it in a 32-bit register.
                        let raw = val.as_int();
                        let normalized = match op {
                            0x63 => raw & 0x1,                 // sget-boolean
                            0x64 => (raw as i8) as i32,        // sget-byte (sign extend)
                            0x65 => (raw as u16) as i32,       // sget-char (zero extend)
                            0x66 => (raw as i16) as i32,       // sget-short (sign extend)
                            _ => raw,                         // sget
                        };
                        rf.write_int(a8, normalized).map_err(|e| format!("Invalid reg {}", e))?;
                    }
                    pc += 2;
                }
                0x67..=0x6d => { // sput variants
                    let field_idx = code_units[pc + 1] as usize;
                    let field = self.resolve_field_reference(field_idx);
                    let field_name = field.map(|reference| reference.name.clone()).unwrap_or_else(|| format!("sfield_{}", field_idx));
                    let field_owner = field.map(|reference| reference.class_descriptor.clone()).unwrap_or_else(|| method_class.to_owned());
                    let key = (field_owner, field_name);
                    let val = if op == 0x68 {
                        Value::Long(rf.read_long(a8).map_err(|e| format!("Invalid reg {}", e))?)
                    } else if op == 0x69 {
                        Value::Object(rf.read_object(a8).map_err(|e| format!("Invalid reg {}", e))?)
                    } else {
                        let raw = rf.read_int(a8).map_err(|e| format!("Invalid reg {}", e))?;
                        let normalized = match op {
                            0x6a => raw & 0x1,                 // sput-boolean
                            0x6b => (raw as i8) as i32,        // sput-byte
                            0x6c => (raw as u16) as i32,       // sput-char
                            0x6d => (raw as i16) as i32,       // sput-short
                            _ => raw,                         // sput
                        };
                        Value::Int(normalized)
                    };
                    self.write_static_field(key, val);
                    pc += 2;
                }
                0x90..=0x9a => { // int binary arithmetic
                    let second = code_units[pc + 1];
                    let b = (second & 0xff) as u16;
                    let c = (second >> 8) as u16;
                    let lhs = rf.read_int(b).map_err(|e| format!("Invalid reg {}", e))?;
                    let rhs = rf.read_int(c).map_err(|e| format!("Invalid reg {}", e))?;
                    let res = match op {
                        0x90 => lhs.wrapping_add(rhs),
                        0x91 => lhs.wrapping_sub(rhs),
                        0x92 => lhs.wrapping_mul(rhs),
                        0x93 => if rhs == 0 { return Err("Division by zero".into()); } else { lhs.wrapping_div(rhs) },
                        0x94 => if rhs == 0 { return Err("Remainder by zero".into()); } else { lhs.wrapping_rem(rhs) },
                        0x95 => lhs & rhs,
                        0x96 => lhs | rhs,
                        0x97 => lhs ^ rhs,
                        0x98 => lhs << (rhs & 0x1f),
                        0x99 => lhs >> (rhs & 0x1f),
                        _ => ((lhs as u32) >> (rhs & 0x1f)) as i32,
                    };
                    rf.write_int(a8, res).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0x9b..=0xa5 => { // long binary arithmetic
                    let second = code_units[pc + 1];
                    let b = (second & 0xff) as u16;
                    let c = (second >> 8) as u16;
                    let lhs = rf.read_long(b).map_err(|e| format!("Invalid reg {}", e))?;
                    let rhs = rf.read_long(c).map_err(|e| format!("Invalid reg {}", e))?;
                    let res = match op {
                        0x9b => lhs.wrapping_add(rhs),
                        0x9c => lhs.wrapping_sub(rhs),
                        0x9d => lhs.wrapping_mul(rhs),
                        0x9e => if rhs == 0 { return Err("Division by zero".into()); } else { lhs.wrapping_div(rhs) },
                        0x9f => if rhs == 0 { return Err("Remainder by zero".into()); } else { lhs.wrapping_rem(rhs) },
                        0xa0 => lhs & rhs,
                        0xa1 => lhs | rhs,
                        0xa2 => lhs ^ rhs,
                        0xa3 => lhs << (rhs & 0x3f),
                        0xa4 => lhs >> (rhs & 0x3f),
                        _ => ((lhs as u64) >> (rhs & 0x3f)) as i64,
                    };
                    rf.write_long(a8, res).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0xd0..=0xd7 => { // binop/lit16
                    let lhs = rf.read_int(b4).map_err(|e| format!("Invalid reg {}", e))?;
                    let lit = code_units[pc + 1] as i16 as i32;
                    let res = match op {
                        0xd0 => lhs.wrapping_add(lit),
                        0xd1 => lit.wrapping_sub(lhs), // rsub
                        0xd2 => lhs.wrapping_mul(lit),
                        0xd3 => if lit == 0 { return Err("Division by zero".into()); } else { lhs.wrapping_div(lit) },
                        0xd4 => if lit == 0 { return Err("Remainder by zero".into()); } else { lhs.wrapping_rem(lit) },
                        0xd5 => lhs & lit,
                        0xd6 => lhs | lit,
                        _ => lhs ^ lit,
                    };
                    rf.write_int(a4, res).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0xd8..=0xe2 => { // binop/lit8
                    let second = code_units[pc + 1];
                    let b = (second & 0xff) as u16;
                    let lit = (second >> 8) as u8 as i8 as i32;
                    let lhs = rf.read_int(b).map_err(|e| format!("Invalid reg {}", e))?;
                    let res = match op {
                        0xd8 => lhs.wrapping_add(lit),
                        0xd9 => lit.wrapping_sub(lhs),
                        0xda => lhs.wrapping_mul(lit),
                        0xdb => if lit == 0 { return Err("Division by zero".into()); } else { lhs.wrapping_div(lit) },
                        0xdc => if lit == 0 { return Err("Remainder by zero".into()); } else { lhs.wrapping_rem(lit) },
                        0xdd => lhs & lit,
                        0xde => lhs | lit,
                        0xdf => lhs ^ lit,
                        0xe0 => lhs << (lit & 0x1f),
                        0xe1 => lhs >> (lit & 0x1f),
                        _ => ((lhs as u32) >> (lit & 0x1f)) as i32,
                    };
                    rf.write_int(a8, res).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0x7b..=0x8f => { // conversions and unary operations
                    match op {
                        0x7b => { // neg-int
                            let v = rf.read_int(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_int(a4, -v).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x7c => { // not-int
                            let v = rf.read_int(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_int(a4, !v).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x7d => { // neg-long
                            let v = rf.read_long(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_long(a4, -v).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x7e => { // not-long
                            let v = rf.read_long(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_long(a4, !v).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x7f => { // neg-float
                            let v = rf.read_float(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_float(a4, -v).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x80 => { // neg-double
                            let v = rf.read_double(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_double(a4, -v).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x81 => { // int-to-long
                            let v = rf.read_int(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_long(a4, int_to_long(v)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x82 => { // int-to-float
                            let v = rf.read_int(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_float(a4, int_to_float(v)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x83 => { // int-to-double
                            let v = rf.read_int(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_double(a4, int_to_double(v)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x84 => { // long-to-int
                            let v = rf.read_long(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_int(a4, long_to_int(v)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x85 => { // long-to-float
                            let v = rf.read_long(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_float(a4, long_to_float(v)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x86 => { // long-to-double
                            let v = rf.read_long(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_double(a4, long_to_double(v)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x87 => { // float-to-int
                            let v = rf.read_float(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_int(a4, float_to_int(v)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x88 => { // float-to-long
                            let v = rf.read_float(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_long(a4, float_to_long(v)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x89 => { // float-to-double
                            let v = rf.read_float(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_double(a4, float_to_double(v)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x8a => { // double-to-int
                            let v = rf.read_double(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_int(a4, double_to_int(v)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x8b => { // double-to-long
                            let v = rf.read_double(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_long(a4, double_to_long(v)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x8c => { // double-to-float
                            let v = rf.read_double(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_float(a4, double_to_float(v)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x8d => { // int-to-byte
                            let v = rf.read_int(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_int(a4, int_to_byte(v)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x8e => { // int-to-char
                            let v = rf.read_int(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_int(a4, int_to_char(v)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        0x8f => { // int-to-short
                            let v = rf.read_int(b4).map_err(|e| format!("Invalid reg {}", e))?;
                            rf.write_int(a4, int_to_short(v)).map_err(|e| format!("Invalid reg {}", e))?;
                        }
                        _ => {}
                    }
                    pc += 1;
                }
                0xa6..=0xaa => { // float 3-register binary arithmetic
                    let second = code_units[pc + 1];
                    let b = (second & 0xff) as u16;
                    let c = (second >> 8) as u16;
                    let lhs = rf.read_float(b).map_err(|e| format!("Invalid reg {}", e))?;
                    let rhs = rf.read_float(c).map_err(|e| format!("Invalid reg {}", e))?;
                    let res = match op {
                        0xa6 => lhs + rhs,
                        0xa7 => lhs - rhs,
                        0xa8 => lhs * rhs,
                        0xa9 => lhs / rhs,
                        _ => lhs % rhs,
                    };
                    rf.write_float(a8, res).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0xab..=0xaf => { // double 3-register binary arithmetic
                    let second = code_units[pc + 1];
                    let b = (second & 0xff) as u16;
                    let c = (second >> 8) as u16;
                    let lhs = rf.read_double(b).map_err(|e| format!("Invalid reg {}", e))?;
                    let rhs = rf.read_double(c).map_err(|e| format!("Invalid reg {}", e))?;
                    let res = match op {
                        0xab => lhs + rhs,
                        0xac => lhs - rhs,
                        0xad => lhs * rhs,
                        0xae => lhs / rhs,
                        _ => lhs % rhs,
                    };
                    rf.write_double(a8, res).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0xb0..=0xba => { // int /2addr
                    let lhs = rf.read_int(a4).map_err(|e| format!("Invalid reg {}", e))?;
                    let rhs = rf.read_int(b4).map_err(|e| format!("Invalid reg {}", e))?;
                    let res = match op {
                        0xb0 => lhs.wrapping_add(rhs),
                        0xb1 => lhs.wrapping_sub(rhs),
                        0xb2 => lhs.wrapping_mul(rhs),
                        0xb3 => if rhs == 0 { return Err("Division by zero".into()); } else { lhs.wrapping_div(rhs) },
                        0xb4 => if rhs == 0 { return Err("Remainder by zero".into()); } else { lhs.wrapping_rem(rhs) },
                        0xb5 => lhs & rhs,
                        0xb6 => lhs | rhs,
                        0xb7 => lhs ^ rhs,
                        0xb8 => lhs << (rhs & 0x1f),
                        0xb9 => lhs >> (rhs & 0x1f),
                        _ => ((lhs as u32) >> (rhs & 0x1f)) as i32,
                    };
                    rf.write_int(a4, res).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 1;
                }
                0xbb..=0xc5 => { // long /2addr
                    let lhs = rf.read_long(a4).map_err(|e| format!("Invalid reg {}", e))?;
                    // DEX long shifts take an int shift distance in B, not a long.
                    let rhs = if (0xc3..=0xc5).contains(&op) {
                        i64::from(rf.read_int(b4).map_err(|e| format!("Invalid reg {}", e))?)
                    } else {
                        rf.read_long(b4).map_err(|e| format!("Invalid reg {}", e))?
                    };
                    let res = match op {
                        0xbb => lhs.wrapping_add(rhs),
                        0xbc => lhs.wrapping_sub(rhs),
                        0xbd => lhs.wrapping_mul(rhs),
                        0xbe => if rhs == 0 { return Err("Division by zero".into()); } else { lhs.wrapping_div(rhs) },
                        0xbf => if rhs == 0 { return Err("Remainder by zero".into()); } else { lhs.wrapping_rem(rhs) },
                        0xc0 => lhs & rhs,
                        0xc1 => lhs | rhs,
                        0xc2 => lhs ^ rhs,
                        0xc3 => lhs << (rhs & 0x3f),
                        0xc4 => lhs >> (rhs & 0x3f),
                        _ => ((lhs as u64) >> (rhs & 0x3f)) as i64,
                    };
                    rf.write_long(a4, res).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 1;
                }
                0xc6..=0xca => { // float /2addr
                    let lhs = rf.read_float(a4).map_err(|e| format!("Invalid reg {}", e))?;
                    let rhs = rf.read_float(b4).map_err(|e| format!("Invalid reg {}", e))?;
                    let res = match op {
                        0xc6 => lhs + rhs,
                        0xc7 => lhs - rhs,
                        0xc8 => lhs * rhs,
                        0xc9 => lhs / rhs,
                        _ => lhs % rhs,
                    };
                    rf.write_float(a4, res).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 1;
                }
                0xcb..=0xcf => { // double /2addr
                    let lhs = rf.read_double(a4).map_err(|e| format!("Invalid reg {}", e))?;
                    let rhs = rf.read_double(b4).map_err(|e| format!("Invalid reg {}", e))?;
                    let res = match op {
                        0xcb => lhs + rhs,
                        0xcc => lhs - rhs,
                        0xcd => lhs * rhs,
                        0xce => lhs / rhs,
                        _ => lhs % rhs,
                    };
                    rf.write_double(a4, res).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 1;
                }
                0xfe | 0xff => { // const-method-handle | const-method-type (format 21c)
                    let table_index = code_units[pc + 1] as usize;
                    let value = if op == 0xff {
                        let proto = self.proto_references
                            .and_then(|table| table.get(table_index))
                            .ok_or_else(|| format!(
                                "const-method-type index {} is outside the DEX proto table at PC {}",
                                table_index, pc))?;
                        self.heap.allocate_string(proto)
                            .and_then(|string| {
                                self.heap.allocate_instance("Ljava/lang/invoke/MethodType;")
                                    .map(|object| (object, string))
                            })
                            .map(|(object, proto_string)| {
                                let _ = self.heap.set_instance_field(object, "__stride_target_proto", Value::Object(proto_string));
                                Value::Object(object)
                            })
                            .map_err(|error| format!("const-method-type allocation failed: {:?}", error))?
                    } else {
                        let handle = self.method_handle_table
                            .and_then(|table| table.get(table_index))
                            .ok_or_else(|| format!(
                                "const-method-handle index {} is outside the DEX method-handle table at PC {}",
                                table_index, pc))?;
                        let boxed = self.allocate_method_handle_object(handle)?;
                        Value::Object(boxed)
                    };
                    let object = match value {
                        Value::Object(object) => object,
                        _ => unreachable!("const-method-handle/type always boxes an object"),
                    };
                    rf.write_object(a8, object).map_err(|e| format!("Invalid reg {}", e))?;
                    pc += 2;
                }
                0xfa | 0xfb => { // invoke-polymorphic[/range] (formats 45cc / 4rcc)
                    let (argument_registers, expected_proto_index) = if op == 0xfa {
                        let count = ((first >> 12) & 0x0f) as usize;
                        let packed = code_units[pc + 3];
                        let g = ((first >> 8) & 0x0f) as u16;
                        let registers = [
                            packed & 0x0f, (packed >> 4) & 0x0f, (packed >> 8) & 0x0f, (packed >> 12) & 0x0f, g,
                        ];
                        (registers[..count].to_vec(), code_units[pc + 2] as usize)
                    } else {
                        let count = a8 as usize;
                        let start = code_units[pc + 3];
                        let mut registers = Vec::with_capacity(count);
                        for i in 0..count {
                            registers.push(start.checked_add(i as u16)
                                .ok_or_else(|| "invoke-polymorphic register range overflow".to_string())?);
                        }
                        (registers, code_units[pc + 2] as usize)
                    };
                    let call_proto = self.proto_references
                        .and_then(|table| table.get(expected_proto_index))
                        .ok_or_else(|| format!(
                            "invoke-polymorphic proto index {} is outside the DEX proto table at PC {}",
                            expected_proto_index, pc))?;
                    let Some(&handle_register) = argument_registers.first() else {
                        return Err(format!(
                            "invoke-polymorphic at PC {} lists no method-handle register", pc));
                    };
                    let handle_object = rf.read_object(handle_register)
                        .map_err(|e| format!("Invalid reg {}", e))?;
                    if handle_object == 0 {
                        return Err(format!(
                            "java.lang.NullPointerException: invoke-polymorphic method handle is null at PC {}", pc));
                    }
                    let handle = self.read_method_handle_object(handle_object, pc)?;
                    if handle.kind.references_field() {
                        // B2: field method handles execute through the same
                        // static/instance stores sget/iput use, boxing like
                        // java.lang.reflect.Field does.
                        let field_descriptor = handle.signature.trim_start_matches('(')
                            .split(')').next().unwrap_or("I").to_owned();
                        let receiver = if matches!(handle.kind, stride_dex_inspector::linkage::MethodHandleKind::StaticGet | stride_dex_inspector::linkage::MethodHandleKind::StaticPut) {
                            None
                        } else {
                            let id = argument_registers.get(1)
                                .and_then(|&reg| rf.read_object(reg).ok())
                                .and_then(|id| if id == 0 { None } else { Some(id) })
                                .ok_or_else(|| format!(
                                    "java.lang.NullPointerException: field handle {} on {}.{} has a null receiver at PC {}",
                                    handle.class, handle.name, handle.signature, pc))?;
                            Some(id)
                        };
                        let key = (handle.class.clone(), handle.name.clone());
                        if matches!(handle.kind, stride_dex_inspector::linkage::MethodHandleKind::StaticGet | stride_dex_inspector::linkage::MethodHandleKind::InstanceGet) {
                            let raw = match &receiver {
                                None => self.read_static_field(&key),
                                Some(id) => self.heap.get_instance_field(*id, &handle.name)
                                    .map_err(|error| format!("field handle {}.{} lookup failed at PC {}: {:?}", handle.class, handle.name, pc, error))?,
                            };
                            let boxed = self.box_reflection_value(raw, &field_descriptor)?;
                            pending_result = Some(boxed);
                        } else {
                            let source_register = argument_registers.last().copied()
                                .ok_or_else(|| format!("field handle {} on {}.{} lists no value register at PC {}",
                                    handle.class, handle.name, handle.signature, pc))?;
                            // Field descriptor decides the raw kind: J/D are wide
                            // registers, object descriptors read the reference, the
                            // rest read the 32-bit register.
                            let raw = match field_descriptor.as_str() {
                                "J" => Value::Long(rf.read_long(source_register).map_err(|e| format!("Invalid reg {}", e))?),
                                "D" => Value::Double(rf.read_double(source_register).map_err(|e| format!("Invalid reg {}", e))?),
                                "F" => Value::Float(rf.read_int(source_register).map_err(|e| format!("Invalid reg {}", e))? as i32 as f32),
                                _ if field_descriptor.starts_with('L') || field_descriptor.starts_with('[') => {
                                    Value::Object(rf.read_object(source_register).map_err(|e| format!("Invalid reg {}", e))?)
                                }
                                _ => Value::Int(rf.read_int(source_register).map_err(|e| format!("Invalid reg {}", e))?),
                            };
                            let unboxed = self.unbox_reflection_value(&raw, &field_descriptor, 0)?;
                            match &receiver {
                                None => self.write_static_field(key, unboxed),
                                Some(id) => { self.heap.set_instance_field(*id, &handle.name, unboxed)
                                    .map_err(|error| format!("field handle {}.{} write failed at PC {}: {:?}", handle.class, handle.name, pc, error))?; }
                            }
                            pending_result = None;
                        }
                        pc += 4;
                        continue;
                    }
                    let converted_arguments = if *call_proto != handle.signature {
                        if let Some(diagnostics) = self.diagnostics {
                            diagnostics.record_detailed(
                                DiagnosticSeverity::MissingApi, "ART", "METHOD_HANDLE_ASTYPE",
                                "invoke-polymorphic call site signature differs from the handle signature",
                                Some(&format!("handle {}->{}{} called as {} (converted by MethodHandles.asType)",
                                    handle.class, handle.name, handle.signature, call_proto)),
                                Some("Arguments convert between the call type and the handle type as asType does"),
                            );
                        }
                        Some(self.as_type_arguments(&rf, &argument_registers[1..], call_proto, &handle.signature, pc)?)
                    } else {
                        None
                    };
                    let method_id = self.method_lookup
                        .and_then(|lookup| lookup.get(&(handle.class.clone(), handle.name.clone(), handle.signature.clone())).copied());
                    let Some(method_id) = method_id else {
                        if let Some(diagnostics) = self.diagnostics {
                            diagnostics.record_detailed(
                                DiagnosticSeverity::MissingApi, "ART", "POLYMORPHIC_TARGET_UNRESOLVED",
                                "invoke-polymorphic target has no executable DEX body",
                                Some(&format!("{}->{}{}", handle.class, handle.name, handle.signature)),
                                Some("The handle member is linked but has no loaded method body"),
                            );
                        }
                        return Err(format!(
                            "invoke-polymorphic target {}->{}{} has no executable body at PC {}",
                            handle.class, handle.name, handle.signature, pc));
                    };
                    // Drop the method-handle register; the remaining registers hold
                    // the target invocation (its receiver for instance kinds).
                    let is_static_target = handle.kind == stride_dex_inspector::linkage::MethodHandleKind::InvokeStatic;
                    let mut invoke_args = self.cached_invoke_arguments(
                        &rf, &argument_registers[1..], call_proto, is_static_target)?;
                    if let Some(converted) = converted_arguments {
                        invoke_args = converted;
                    }
                    let remaining = step_limit.saturating_sub(steps);
                    let trace_depth_before_call = trace.frames.len();
                    let sub_report = self.execute_internal(method_id, &invoke_args, remaining, call_depth + 1, trace)
                        .map_err(|error| format!(
                            "invoke-polymorphic {}->{}{} at PC {}: {}",
                            handle.class, handle.name, handle.signature, pc, error))?;
                    steps += sub_report.steps_executed;
                    match sub_report.stop_reason {
                        ExecutionStopReason::ReturnedValue(value) => {
                            // asType return conversion: handle return -> call type.
                            pending_result = Some(self.as_type_return(value, &handle.signature, call_proto, pc)?);
                        }
                        ExecutionStopReason::ReturnedVoid | ExecutionStopReason::StepLimitExceeded => {
                            pending_result = None;
                        }
                        ExecutionStopReason::UncaughtException(mut uncaught_ex) => {
                            let mut caught_pc = None;
                            for block in try_blocks.iter() {
                                if block.covers(pc) {
                                    if let Some(target) = block.find_handler(&uncaught_ex.class_descriptor, |t, s| self.hierarchy.is_assignable_from(t, s)) {
                                        caught_pc = Some(target);
                                        break;
                                    }
                                }
                            }
                            if let Some(target) = caught_pc {
                                trace.frames.truncate(trace_depth_before_call);
                                pending_exception = Some(uncaught_ex.exception_object);
                                pc = target;
                                continue;
                            } else {
                                trace.push_frame(&method_class, &method_name, &method_proto, pc);
                                uncaught_ex.stack_trace = trace.clone();
                                return Ok(InterpreterReport {
                                    stop_reason: ExecutionStopReason::UncaughtException(uncaught_ex),
                                    steps_executed: steps,
                                });
                            }
                        }
                    }
                    pc += 4;
                }
                0xfc | 0xfd => { // invoke-custom[/range] (formats 35c / 3rc)
                    let (argument_registers, call_site_index) = if op == 0xfc {
                        let count = ((first >> 12) & 0x0f) as usize;
                        let packed = code_units[pc + 2];
                        let g = ((first >> 8) & 0x0f) as u16;
                        let registers = [
                            packed & 0x0f, (packed >> 4) & 0x0f, (packed >> 8) & 0x0f, (packed >> 12) & 0x0f, g,
                        ];
                        (registers[..count].to_vec(), code_units[pc + 1] as usize)
                    } else {
                        let count = a8 as usize;
                        let start = code_units[pc + 2];
                        let mut registers = Vec::with_capacity(count);
                        for i in 0..count {
                            registers.push(start.checked_add(i as u16)
                                .ok_or_else(|| "invoke-custom register range overflow".to_string())?);
                        }
                        (registers, code_units[pc + 1] as usize)
                    };
                    let call_site = self.call_site_table
                        .and_then(|table| table.get(call_site_index))
                        .ok_or_else(|| format!(
                            "invoke-custom call-site index {} is outside the DEX call-site table at PC {}",
                            call_site_index, pc))?;
                    // The invokedynamic registers carry the call-site arguments in the
                    // call signature's own kinds (wide values occupy two registers).
                    // There is no receiver: for instance-capturing lambdas the captured
                    // object arrives as the first declared parameter.
                    let call_args = self.cached_invoke_arguments(
                        &rf, &argument_registers, &call_site.method_type, true)?;
                    let bootstrap = &call_site.bootstrap;
                    if bootstrap.class == "Ljava/lang/invoke/StringConcatFactory;"
                        && (bootstrap.name == "makeConcatWithConstants" || bootstrap.name == "makeConcat") {
                        // StringConcatFactory: dynamic args fill \u0001 slots in the
                        // recipe; bootstrap constants fill \u0002 slots.
                        let (recipe, constants) = if bootstrap.name == "makeConcat" {
                            // makeConcat has no recipe: every dynamic operand appends
                            // in order, which is a \u{1} slot per argument.
                            ("\u{1}".repeat(call_args.len()), Vec::<BootstrapValue>::new())
                        } else {
                            let Some(BootstrapValue::String(recipe)) = call_site.arguments.first() else {
                                return Err(format!(
                                    "StringConcatFactory call site {} has no recipe string at PC {}", call_site.index, pc));
                            };
                            (recipe.clone(), call_site.arguments.iter().skip(1).cloned().collect())
                        };
                        let mut pieces = String::new();
                        let mut dynamic = call_args.iter();
                        let mut constant = constants.iter();
                        let _ = &dynamic;
                        for character in recipe.chars() {
                            match character {
                                '\u{1}' => {
                                    let value = dynamic.next()
                                        .ok_or_else(|| format!(
                                            "StringConcatFactory recipe has more \\u0001 slots than arguments at PC {}", pc))?;
                                    pieces.push_str(&self.concat_operand_text(value, pc)?);
                                }
                                '\u{2}' => {
                                    let value = constant.next()
                                        .ok_or_else(|| format!(
                                            "StringConcatFactory recipe has more \\u0002 slots than constants at PC {}", pc))?;
                                    match value {
                                        BootstrapValue::String(text) => pieces.push_str(text),
                                        BootstrapValue::Int(v) => pieces.push_str(&v.to_string()),
                                        BootstrapValue::Long(v) => pieces.push_str(&v.to_string()),
                                        BootstrapValue::Null => pieces.push_str("null"),
                                        BootstrapValue::Boolean(v) => pieces.push_str(if *v { "true" } else { "false" }),
                                        other => return Err(format!(
                                            "StringConcatFactory constant of unsupported kind {:?} at PC {}", other, pc)),
                                    }
                                }
                                other => pieces.push(other),
                            }
                        }
                        let result = self.heap.allocate_string(&pieces)
                            .map_err(|error| format!("StringConcatFactory allocation failed: {:?}", error))?;
                        pending_result = Some(Value::Object(result));
                        pc += 3;
                        continue;
                    }
                    if bootstrap.class == "Ljava/lang/invoke/LambdaMetafactory;"
                        && (bootstrap.name == "metafactory" || bootstrap.name == "altMetafactory") {
                        // LambdaMetafactory: arguments = [samMethodType, implMethod,
                        // instantiatedMethodType, (flags...)]. The call site target is
                        // the implementation method; the invokedynamic registers carry
                        // the captured arguments followed by the SAM arguments.
                        let Some(BootstrapValue::MethodHandle(target)) = call_site.arguments.get(1) else {
                            return Err(format!(
                                "LambdaMetafactory call site {} has no implementation MethodHandle at PC {}",
                                call_site.index, pc));
                        };
                        if target.kind.references_field() {
                            return Err(format!(
                                "LambdaMetafactory implementation is a field handle at PC {}: field handles are not bridged", pc));
                        }
                        let method_id = self.method_lookup
                            .and_then(|lookup| lookup.get(&(target.class.clone(), target.name.clone(), target.signature.clone())).copied());
                        let Some(method_id) = method_id else {
                            if let Some(diagnostics) = self.diagnostics {
                                diagnostics.record_detailed(
                                    DiagnosticSeverity::MissingApi, "ART", "LAMBDA_IMPLEMENTATION_UNRESOLVED",
                                    "A LambdaMetafactory call site has no executable implementation body",
                                    Some(&format!("{}->{}{}", target.class, target.name, target.signature)),
                                    Some("The lambda implementation method is not loaded"),
                                );
                            }
                            return Err(format!(
                                "invoke-custom lambda implementation {}->{}{} has no executable body at PC {}",
                                target.class, target.name, target.signature, pc));
                        };
                        let remaining = step_limit.saturating_sub(steps);
                        let trace_depth_before_call = trace.frames.len();
                        let sub_report = self.execute_internal(method_id, &call_args, remaining, call_depth + 1, trace)
                            .map_err(|error| format!(
                                "invoke-custom lambda {}->{}{} at PC {}: {}",
                                target.class, target.name, target.signature, pc, error))?;
                        steps += sub_report.steps_executed;
                        match sub_report.stop_reason {
                            ExecutionStopReason::ReturnedValue(value) => {
                                pending_result = Some(value);
                            }
                            ExecutionStopReason::ReturnedVoid | ExecutionStopReason::StepLimitExceeded => {
                                pending_result = None;
                            }
                            ExecutionStopReason::UncaughtException(mut uncaught_ex) => {
                                let mut caught_pc = None;
                                for block in try_blocks.iter() {
                                    if block.covers(pc) {
                                        if let Some(target_pc) = block.find_handler(&uncaught_ex.class_descriptor, |t, s| self.hierarchy.is_assignable_from(t, s)) {
                                            caught_pc = Some(target_pc);
                                            break;
                                        }
                                    }
                                }
                                if let Some(handler_pc) = caught_pc {
                                    trace.frames.truncate(trace_depth_before_call);
                                    pending_exception = Some(uncaught_ex.exception_object);
                                    pc = handler_pc;
                                    continue;
                                } else {
                                    trace.push_frame(&method_class, &method_name, &method_proto, pc);
                                    uncaught_ex.stack_trace = trace.clone();
                                    return Ok(InterpreterReport {
                                        stop_reason: ExecutionStopReason::UncaughtException(uncaught_ex),
                                        steps_executed: steps,
                                    });
                                }
                            }
                        }
                        pc += 3;
                        continue;
                    }
                    if let Some(diagnostics) = self.diagnostics {
                        diagnostics.record_detailed(
                            DiagnosticSeverity::MissingApi, "ART", "UNSUPPORTED_BOOTSTRAP_METHOD",
                            "invoke-custom used a bootstrap method that is not implemented",
                            Some(&format!(
                                "bootstrap {}->{}{}; call site {} signature {}; this DEX cannot execute this call until the bootstrap is bridged",
                                bootstrap.class, bootstrap.name, bootstrap.signature, call_site.index, call_site.method_type)),
                            Some("Report the app so this bootstrap gets prioritized; only StringConcatFactory and LambdaMetafactory are bridged"),
                        );
                    }
                    return Err(format!(
                        "Unsupported invoke-custom bootstrap {}->{}{} at PC {} (call site {})",
                        bootstrap.class, bootstrap.name, bootstrap.signature, pc, call_site.index));
                }
                0x6e | 0x6f | 0x70 | 0x71 | 0x72 | 0x74 | 0x75 | 0x76 | 0x77 | 0x78 => { // Method invoke family
                    let dex_method_index = code_units[pc + 1];
                    let is_range = op >= 0x74;
                    let count = if is_range { a8 as usize } else { ((first >> 12) & 0x0f) as usize };
                    let mut register_buffer = [0u16; 5];
                    let range_registers: Vec<u16>;
                    let argument_registers: &[u16] = if is_range {
                        let start = code_units[pc + 2];
                        let mut collected = Vec::with_capacity(count);
                        for i in 0..count {
                            collected.push(start.checked_add(i as u16)
                                .ok_or_else(|| "Invoke register range overflow".to_string())?);
                        }
                        range_registers = collected;
                        &range_registers
                    } else {
                        let packed = code_units[pc + 2];
                        register_buffer = [
                            packed & 0x0f,
                            (packed >> 4) & 0x0f,
                            (packed >> 8) & 0x0f,
                            (packed >> 12) & 0x0f,
                            ((first >> 8) & 0x0f) as u16,
                        ];
                        &register_buffer[..count]
                    };

                    // DEX invoke operands index the DEX method_ids table, not the
                    // runtime's compact method-code map. Resolve the full signature first.
                    let reference = self.method_references
                        .and_then(|references| references.get(dex_method_index as usize));
                    let signature = reference.map(|r| (
                        r.class_descriptor.as_str(), r.name.as_str(), r.prototype.as_str()
                    ));
                    let runtime_method_id = if let Some((class, name, proto)) = signature {
                        let table = self.method_references.map_or(0, |table| table.as_ptr() as usize);
                        let lookup = self.method_lookup;
                        *self.resolved_methods.entry((table, dex_method_index)).or_insert_with(|| {
                            lookup.and_then(|lookup| {
                                lookup.get(&(class.to_owned(), name.to_owned(), proto.to_owned())).copied()
                            })
                        })
                    } else if self.method_references.is_none() {
                        Some(u32::from(dex_method_index))
                    } else {
                        None
                    };
                    // Static references name the class they were compiled against, which
                    // may only inherit the method (Kotlin multifile facades such as
                    // kotlin.LazyKt do this). Look in the superclass chain.
                    let runtime_method_id = match (runtime_method_id, signature) {
                        (None, Some((class, name, proto))) if matches!(op, 0x71 | 0x77) => {
                            let mut owner = class.to_owned();
                            let mut found = None;
                            for _ in 0..32 {
                                let Some(parent) = self.hierarchy.get_class(&owner)
                                    .and_then(|class| class.superclass_descriptor.clone())
                                else { break };
                                if let Some(id) = self.method_lookup.and_then(|lookup| {
                                    lookup.get(&(parent.clone(), name.to_owned(), proto.to_owned())).copied()
                                }) {
                                    found = Some(id);
                                    break;
                                }
                                owner = parent;
                            }
                            found
                        }
                        (id, _) => id,
                    };
                    let exact_target_method = runtime_method_id.and_then(|id| self.methods.get(&id));
                    let (target_class, target_name, target_proto) = if let Some(r) = reference {
                        (r.class_descriptor.as_str(), r.name.as_str(), r.prototype.as_str())
                    } else if let Some(target) = exact_target_method {
                        (target.class_descriptor.as_str(), target.name.as_str(), target.prototype.as_str())
                    } else {
                        ("<unknown>", "<unknown>", "()V")
                    };

                    let invoke_table = self.method_references.map_or(0, |table| table.as_ptr() as usize);
                    let invoke_site = (invoke_table, dex_method_index, op);
                    if reference.is_none() || !self.validated_invokes.contains(&invoke_site) {
                        validate_invoke_kind(
                            self.hierarchy, op, target_class, target_name, target_proto,
                        ).map_err(|error| format!("Invalid DEX invoke at PC {}: {}", pc, error))?;
                        // Remember only agreement with a real linked declaration.
                        if reference.is_some() && self.hierarchy.get_class(target_class)
                            .is_some_and(|class| class.methods.contains_key(&(target_name.to_owned(), target_proto.to_owned())))
                        {
                            self.validated_invokes.insert(invoke_site);
                        }
                    }

                    let is_static_invoke = matches!(op, 0x71 | 0x77);
                    let args = self.cached_invoke_arguments(&rf, argument_registers, target_proto, is_static_invoke)
                        .map_err(|error| format!(
                            "Invalid invoke arguments for {}->{}{} at PC {}: {}",
                            target_class, target_name, target_proto, pc, error
                        ))?;

                    // invoke-virtual and invoke-interface must dispatch against the
                    // receiver's runtime class, not merely the declaring class in method_ids.
                    // Without this, overridden callbacks and inherited app methods silently
                    // execute the base implementation (or fail when the interface is abstract).
                    let mut dispatched_method_id = runtime_method_id;
                    if matches!(op, 0x6e | 0x72 | 0x74 | 0x78) {
                        if let Some(receiver_id) = args.first().and_then(Value::as_object).filter(|id| *id != 0) {
                            if let Ok(receiver_object) = self.heap.get(receiver_id) {
                                let receiver_class = receiver_object.class_descriptor();
                                let dispatch_site = (invoke_table, dex_method_index);
                                let cached = if reference.is_some() {
                                    self.virtual_dispatch.get(&dispatch_site)
                                        .and_then(|per_class| per_class.get(receiver_class)).copied()
                                } else { None };
                                if let Some(implementation) = cached {
                                    dispatched_method_id = Some(implementation);
                                } else if let Some((_, implementation)) = self.hierarchy.resolve_virtual_method(
                                    receiver_class, target_name, target_proto,
                                ) {
                                    dispatched_method_id = Some(implementation.method_index);
                                    if reference.is_some() {
                                        self.virtual_dispatch.entry(dispatch_site).or_default()
                                            .insert(receiver_class.to_owned(), implementation.method_index);
                                    }
                                }
                            }
                        }
                    }
                    let target_method = if should_force_registered_framework_bridge(
                        target_class, target_name, target_proto,
                    ) {
                        None
                    } else {
                        dispatched_method_id.and_then(|id| self.methods.get(&id))
                    };
                    let resolved_owner = target_method
                        .map(|method| method.class_descriptor.as_str())
                        .unwrap_or(target_class);
                    if let Some(result) = dispatch_appcompat_activity_shim(
                        self.heap, self.jni, self.hierarchy, resolved_owner, target_name, target_proto, &args,
                    )? {
                        pending_result = result;
                        pc += 3;
                        continue;
                    }

                    // Enum.valueOf(Class, String): needs the enum's initialized static
                    // state, so it lives here rather than in the JNI registry.
                    if target_method.is_none()
                        && target_class == "Ljava/lang/Enum;"
                        && target_name == "valueOf"
                        && target_proto == "(Ljava/lang/Class;Ljava/lang/String;)Ljava/lang/Enum;"
                    {
                        let mirror = args.first().and_then(Value::as_object).filter(|id| *id != 0)
                            .ok_or("java.lang.NullPointerException: Enum.valueOf class".to_owned())?;
                        let name_id = args.get(1).and_then(Value::as_object).filter(|id| *id != 0)
                            .ok_or("java.lang.NullPointerException: Name is null".to_owned())?;
                        let descriptor = self.represented_class_descriptor(mirror)?;
                        let wanted = self.heap.get_string(name_id)
                            .map_err(|error| format!("Enum.valueOf name lookup failed: {:?}", error))?.to_owned();
                        steps += self.ensure_class_initialized(&descriptor, step_limit.saturating_sub(steps), call_depth);
                        let constant = self.find_enum_constant(&descriptor, &wanted);
                        match constant {
                            Some(id) => {
                                pending_result = Some(Value::Object(id));
                                pc += 3;
                                continue;
                            }
                            None => return Err(format!(
                                "java.lang.IllegalArgumentException: No enum constant {}.{}",
                                descriptor.trim_start_matches('L').trim_end_matches(';').replace('/', "."), wanted
                            )),
                        }
                    }

                    // Object.getClass(): must return the SAME managed Class mirror
                    // for a descriptor on every call so identity comparisons
                    // (getClass() == SomeClass.class) keep working, which only the
                    // interpreter's mirror cache can guarantee. Unblocks androidx
                    // lifecycle, Antimine's <clinit> and Lexica's launcher path.
                    if target_method.is_none()
                        && target_class == "Ljava/lang/Object;"
                        && target_name == "getClass"
                        && target_proto == "()Ljava/lang/Class;"
                    {
                        let receiver = args.first().and_then(Value::as_object).filter(|id| *id != 0)
                            .ok_or_else(|| format!(
                                "java.lang.NullPointerException: getClass receiver is null at PC {} in {}->{}{}",
                                pc, method_class, method_name, method_proto
                            ))?;
                        // Arrays must report "[<element>;" like Java, not the element class.
                        let descriptor = match self.heap.get(receiver)
                            .map_err(|error| format!("getClass receiver lookup failed: {:?}", error))? {
                            crate::heap::HeapObject::Array(array) => format!("[{}", array.element_descriptor),
                            object => object.class_descriptor().to_owned(),
                        };
                        let mirror = self.get_or_create_class_mirror(&descriptor)?;
                        pending_result = Some(Value::Object(mirror));
                        pc += 3;
                        continue;
                    }

                    // sun.misc.Unsafe: kotlinx.coroutines/atomicfu resolve `theUnsafe`
                    // through reflection and then drive atomics through these entry
                    // points. Field offsets are name-hash handles (see
                    // unsafe_instance_offset); the receiver is the framework
                    // singleton, the target object is args[1]. A null target with a
                    // static offset addresses the static field map instead.
                    if target_method.is_none()
                        && target_class == "Lsun/misc/Unsafe;"
                        && matches!(
                            (target_name, target_proto),
                            ("objectFieldOffset", "(Ljava/lang/reflect/Field;)J")
                                | ("staticFieldOffset", "(Ljava/lang/reflect/Field;)J")
                                | ("staticFieldBase", "(Ljava/lang/reflect/Field;)Ljava/lang/Object;")
                                | ("getObject", "(Ljava/lang/Object;J)Ljava/lang/Object;")
                                | ("getObjectVolatile", "(Ljava/lang/Object;J)Ljava/lang/Object;")
                                | ("putObject", "(Ljava/lang/Object;JLjava/lang/Object;)V")
                                | ("putObjectVolatile", "(Ljava/lang/Object;JLjava/lang/Object;)V")
                                | ("putOrderedObject", "(Ljava/lang/Object;JLjava/lang/Object;)V")
                                | ("compareAndSwapObject", "(Ljava/lang/Object;JLjava/lang/Object;Ljava/lang/Object;)Z")
                                | ("getAndSetObject", "(Ljava/lang/Object;JLjava/lang/Object;)Ljava/lang/Object;")
                                | ("getInt", "(Ljava/lang/Object;J)I")
                                | ("getIntVolatile", "(Ljava/lang/Object;J)I")
                                | ("putInt", "(Ljava/lang/Object;JI)V")
                                | ("putIntVolatile", "(Ljava/lang/Object;JI)V")
                                | ("compareAndSwapInt", "(Ljava/lang/Object;JII)Z")
                                | ("getAndAddInt", "(Ljava/lang/Object;JI)I")
                                | ("getAndSetInt", "(Ljava/lang/Object;JI)I")
                                | ("getLong", "(Ljava/lang/Object;J)J")
                                | ("getLongVolatile", "(Ljava/lang/Object;J)J")
                                | ("putLong", "(Ljava/lang/Object;JJ)V")
                                | ("putLongVolatile", "(Ljava/lang/Object;JJ)V")
                                | ("compareAndSwapLong", "(Ljava/lang/Object;JJJ)Z")
                                | ("getAndAddLong", "(Ljava/lang/Object;JJ)J")
                                | ("getAndSetLong", "(Ljava/lang/Object;JJ)J")
                                | ("arrayBaseOffset", "(Ljava/lang/Class;)I")
                                | ("arrayIndexScale", "(Ljava/lang/Class;)I")
                                | ("pageSize", "()J")
                                | ("addressSize", "()I")
                                | ("allocateInstance", "(Ljava/lang/Class;)Ljava/lang/Object;")
                        )
                    {
                        // Helper: read the field name/class carried by a reflect Field.
                        let reflect_field_info = |heap: &crate::heap::ManagedHeap, field_id: Option<u32>| -> Result<Option<(String, String)>, String> {
                            let Some(id) = field_id.filter(|id| *id != 0) else { return Ok(None) };
                            let declaring = heap.get_string(
                                heap.get_instance_field(id, "__stride_target_class")
                                    .map_err(|e| format!("Unsafe Field class lookup failed: {e:?}"))?
                                    .as_object().filter(|v| *v != 0).ok_or("Unsafe Field class is null")?,
                            ).map_err(|e| format!("Unsafe Field class is not a String: {e:?}"))?.to_owned();
                            let name = heap.get_string(
                                heap.get_instance_field(id, "__stride_target_name")
                                    .map_err(|e| format!("Unsafe Field name lookup failed: {e:?}"))?
                                    .as_object().filter(|v| *v != 0).ok_or("Unsafe Field name is null")?,
                            ).map_err(|e| format!("Unsafe Field name is not a String: {e:?}"))?.to_owned();
                            Ok(Some((declaring, name)))
                        };
                        // Resolve the current value behind an (object, offset) pair.
                        let resolve_offset = |vm: &Self, target: Value, offset: i64| -> Result<Option<(String, Value)>, String> {
                            match target.as_object().filter(|id| *id != 0) {
                                Some(object) => {
                                    let names = vm.heap.instance_field_names(object)
                                        .map_err(|e| format!("Unsafe target field enumeration failed: {e:?}"))?;
                                    for name in names {
                                        if Self::unsafe_instance_offset(&name) == offset {
                                            let value = vm.heap.get_instance_field(object, &name)
                                                .map_err(|e| format!("Unsafe field {name} read failed: {e:?}"))?;
                                            return Ok(Some((name, value)));
                                        }
                                    }
                                    Ok(None)
                                }
                                None => {
                                    let keys: Vec<(String, String)> = vm.static_fields.keys().cloned()
                                        .chain(vm.shared_static_fields.iter().flat_map(|fields| fields.keys().cloned()))
                                        .collect();
                                    for key in keys {
                                        if Self::unsafe_static_offset(&key.0, &key.1) == offset {
                                            let value = vm.read_static_field(&key);
                                            return Ok(Some((format!("{}->{}", key.0, key.1), value)));
                                        }
                                    }
                                    Ok(None)
                                }
                            }
                        };
                        let write_offset = |vm: &mut Self, target: Value, offset: i64, value: Value| -> Result<bool, String> {
                            match target.as_object().filter(|id| *id != 0) {
                                Some(object) => {
                                    let names = vm.heap.instance_field_names(object)
                                        .map_err(|e| format!("Unsafe target field enumeration failed: {e:?}"))?;
                                    for name in names {
                                        if Self::unsafe_instance_offset(&name) == offset {
                                            vm.heap.set_instance_field(object, &name, value)
                                                .map_err(|e| format!("Unsafe field {name} write failed: {e:?}"))?;
                                            return Ok(true);
                                        }
                                    }
                                    Ok(false)
                                }
                                None => {
                                    let keys: Vec<(String, String)> = vm.static_fields.keys().cloned()
                                        .chain(vm.shared_static_fields.iter().flat_map(|fields| fields.keys().cloned()))
                                        .collect();
                                    for key in keys {
                                        if Self::unsafe_static_offset(&key.0, &key.1) == offset {
                                            vm.write_static_field(key, value);
                                            return Ok(true);
                                        }
                                    }
                                    Ok(false)
                                }
                            }
                        };
                        let long_argument = |index: usize| -> Result<i64, String> {
                            args.get(index).map(|value| value.as_long())
                                .ok_or_else(|| format!("Unsafe.{} missing argument {index}", target_name))
                        };
                        let same_reference = |left: Value, right: Value| -> bool {
                            let normalize = |value: Value| match value {
                                Value::Object(0) => Value::Null,
                                other => other,
                            };
                            normalize(left) == normalize(right)
                        };
                        match target_name {
                            "objectFieldOffset" | "staticFieldOffset" => {
                                let Some((declaring, name)) = reflect_field_info(self.heap, args.get(1).and_then(Value::as_object))?
                                    else { return Err(format!(
                                        "sun.misc.Unsafe.{} received a null or non-reflect Field at PC {}", target_name, pc)); };
                                let offset = if target_name == "staticFieldOffset" {
                                    Self::unsafe_static_offset(&declaring, &name)
                                } else {
                                    Self::unsafe_instance_offset(&name)
                                };
                                pending_result = Some(Value::Long(offset));
                            }
                            "staticFieldBase" => {
                                pending_result = Some(Value::Null);
                            }
                            "arrayBaseOffset" => pending_result = Some(Value::Int(0)),
                            "arrayIndexScale" => pending_result = Some(Value::Int(1)),
                            "pageSize" => pending_result = Some(Value::Long(4096)),
                            "addressSize" => pending_result = Some(Value::Int(8)),
                            "allocateInstance" => {
                                let class_argument = args.get(1).and_then(Value::as_object).filter(|id| *id != 0)
                                    .ok_or_else(|| format!("Unsafe.allocateInstance class is null at PC {}", pc))?;
                                let descriptor = self.represented_class_descriptor(class_argument)?;
                                let instance = self.heap.allocate_instance(&descriptor)
                                    .map_err(|error| format!("Unsafe.allocateInstance allocation failed: {:?}", error))?;
                                pending_result = Some(Value::Object(instance));
                            }
                            "getObject" | "getObjectVolatile" => {
                                let offset = long_argument(2)?;
                                match resolve_offset(self, *args.get(1).unwrap_or(&Value::Null), offset)? {
                                    Some((_, value)) => pending_result = Some(value),
                                    None => return Err(format!(
                                        "sun.misc.Unsafe.{} could not resolve offset {:#x} at PC {}",
                                        target_name, offset, pc)),
                                }
                            }
                            "putObject" | "putObjectVolatile" | "putOrderedObject" => {
                                let offset = long_argument(2)?;
                                let value = *args.get(3).unwrap_or(&Value::Null);
                                if !write_offset(self, *args.get(1).unwrap_or(&Value::Null), offset, value)? {
                                    return Err(format!(
                                        "sun.misc.Unsafe.{} could not resolve offset {:#x} at PC {}",
                                        target_name, offset, pc));
                                }
                                pending_result = None;
                            }
                            "compareAndSwapObject" => {
                                let offset = long_argument(2)?;
                                let expect = *args.get(3).unwrap_or(&Value::Null);
                                let update = *args.get(4).unwrap_or(&Value::Null);
                                let swapped = match resolve_offset(self, *args.get(1).unwrap_or(&Value::Null), offset)? {
                                    Some((_, current)) if same_reference(current, expect) => {
                                        write_offset(self, *args.get(1).unwrap_or(&Value::Null), offset, update)?;
                                        true
                                    }
                                    _ => false,
                                };
                                pending_result = Some(Value::Int(i32::from(swapped)));
                            }
                            "getAndSetObject" => {
                                let offset = long_argument(2)?;
                                let update = *args.get(3).unwrap_or(&Value::Null);
                                match resolve_offset(self, *args.get(1).unwrap_or(&Value::Null), offset)? {
                                    Some((_, current)) => {
                                        write_offset(self, *args.get(1).unwrap_or(&Value::Null), offset, update)?;
                                        pending_result = Some(current);
                                    }
                                    None => return Err(format!(
                                        "sun.misc.Unsafe.getAndSetObject could not resolve offset {:#x} at PC {}", offset, pc)),
                                }
                            }
                            "getInt" | "getIntVolatile" => {
                                let offset = long_argument(2)?;
                                match resolve_offset(self, *args.get(1).unwrap_or(&Value::Null), offset)? {
                                    Some((_, value)) => pending_result = Some(Value::Int(value.as_int())),
                                    None => return Err(format!(
                                        "sun.misc.Unsafe.{} could not resolve offset {:#x} at PC {}",
                                        target_name, offset, pc)),
                                }
                            }
                            "putInt" | "putIntVolatile" => {
                                let offset = long_argument(2)?;
                                let value = args.get(3).map(Value::as_int).unwrap_or(0);
                                if !write_offset(self, *args.get(1).unwrap_or(&Value::Null), offset, Value::Int(value))? {
                                    return Err(format!(
                                        "sun.misc.Unsafe.{} could not resolve offset {:#x} at PC {}",
                                        target_name, offset, pc));
                                }
                                pending_result = None;
                            }
                            "compareAndSwapInt" => {
                                let offset = long_argument(2)?;
                                let expect = args.get(3).map(Value::as_int).unwrap_or(0);
                                let update = args.get(4).map(Value::as_int).unwrap_or(0);
                                let swapped = match resolve_offset(self, *args.get(1).unwrap_or(&Value::Null), offset)? {
                                    Some((_, Value::Int(current))) if current == expect => {
                                        write_offset(self, *args.get(1).unwrap_or(&Value::Null), offset, Value::Int(update))?;
                                        true
                                    }
                                    _ => false,
                                };
                                pending_result = Some(Value::Int(i32::from(swapped)));
                            }
                            "getAndAddInt" | "getAndSetInt" => {
                                let offset = long_argument(2)?;
                                let operand = args.get(3).map(Value::as_int).unwrap_or(0);
                                match resolve_offset(self, *args.get(1).unwrap_or(&Value::Null), offset)? {
                                    Some((_, Value::Int(current))) => {
                                        let next = if target_name == "getAndAddInt" {
                                            current.wrapping_add(operand)
                                        } else {
                                            operand
                                        };
                                        write_offset(self, *args.get(1).unwrap_or(&Value::Null), offset, Value::Int(next))?;
                                        pending_result = Some(Value::Int(current));
                                    }
                                    other => return Err(format!(
                                        "sun.misc.Unsafe.{} could not resolve int offset {:#x} ({:?}) at PC {}",
                                        target_name, offset, other.map(|(_, v)| v), pc)),
                                }
                            }
                            "getLong" | "getLongVolatile" => {
                                let offset = long_argument(2)?;
                                match resolve_offset(self, *args.get(1).unwrap_or(&Value::Null), offset)? {
                                    Some((_, value)) => pending_result = Some(Value::Long(value.as_long())),
                                    None => return Err(format!(
                                        "sun.misc.Unsafe.{} could not resolve offset {:#x} at PC {}",
                                        target_name, offset, pc)),
                                }
                            }
                            "putLong" | "putLongVolatile" => {
                                let offset = long_argument(2)?;
                                let value = args.get(3).map(Value::as_long).unwrap_or(0);
                                if !write_offset(self, *args.get(1).unwrap_or(&Value::Null), offset, Value::Long(value))? {
                                    return Err(format!(
                                        "sun.misc.Unsafe.{} could not resolve offset {:#x} at PC {}",
                                        target_name, offset, pc));
                                }
                                pending_result = None;
                            }
                            "compareAndSwapLong" => {
                                let offset = long_argument(2)?;
                                let expect = args.get(3).map(Value::as_long).unwrap_or(0);
                                let update = args.get(4).map(Value::as_long).unwrap_or(0);
                                let swapped = match resolve_offset(self, *args.get(1).unwrap_or(&Value::Null), offset)? {
                                    Some((_, Value::Long(current))) if current == expect => {
                                        write_offset(self, *args.get(1).unwrap_or(&Value::Null), offset, Value::Long(update))?;
                                        true
                                    }
                                    _ => false,
                                };
                                pending_result = Some(Value::Int(i32::from(swapped)));
                            }
                            "getAndAddLong" | "getAndSetLong" => {
                                let offset = long_argument(2)?;
                                let operand = args.get(3).map(Value::as_long).unwrap_or(0);
                                match resolve_offset(self, *args.get(1).unwrap_or(&Value::Null), offset)? {
                                    Some((_, Value::Long(current))) => {
                                        let next = if target_name == "getAndAddLong" {
                                            current.wrapping_add(operand)
                                        } else {
                                            operand
                                        };
                                        write_offset(self, *args.get(1).unwrap_or(&Value::Null), offset, Value::Long(next))?;
                                        pending_result = Some(Value::Long(current));
                                    }
                                    other => return Err(format!(
                                        "sun.misc.Unsafe.{} could not resolve long offset {:#x} ({:?}) at PC {}",
                                        target_name, offset, other.map(|(_, v)| v), pc)),
                                }
                            }
                            _ => unreachable!("Unsafe signature checked above"),
                        }
                        pc += 3;
                        continue;
                    }

                    // Framework and native references are dispatched by their complete
                    // DEX signature, only when no app-defined MethodCode exists.
                    let native_handler = if target_method.is_some() {
                        None
                    } else {
                        resolve_framework_handler(self.jni, self.hierarchy, target_class, target_name, target_proto)
                    };
                    // Minimal managed java.lang.StringBuilder support. Keep the
                    // mutable buffer on the guest object (not in host-global state),
                    // so multiple builders and nested calls remain independent.
                    if target_method.is_none()
                        && target_class == "Ljava/lang/StringBuilder;"
                    {
                        match (target_name, target_proto) {
                            ("<init>", "()V") => {
                                if let Some(Value::Object(builder)) = args.first() {
                                    if *builder != 0 {
                                        let empty = self.heap.allocate_string("")
                                            .map_err(|error| format!("StringBuilder allocation failed: {:?}", error))?;
                                        self.heap.set_instance_field(*builder, "__stride_builder_value", Value::Object(empty))
                                            .map_err(|error| format!("StringBuilder initialization failed: {:?}", error))?;
                                    }
                                }
                                pending_result = None;
                                pc += 3;
                                continue;
                            }
                            ("append", "(J)Ljava/lang/StringBuilder;") => {
                                let builder = args.first().and_then(Value::as_object)
                                    .filter(|id| *id != 0)
                                    .ok_or_else(|| format!("StringBuilder.append(long) receiver is null at PC {}", pc))?;
                                let value = args.get(1).ok_or_else(|| format!(
                                    "StringBuilder.append(long) missing wide argument at PC {}", pc
                                ))?.as_long();
                                let previous = match self.heap.get_instance_field(builder, "__stride_builder_value")
                                    .map_err(|error| format!("StringBuilder buffer lookup failed: {:?}", error))? {
                                    Value::Object(id) if id != 0 => self.heap.get_string(id)
                                        .map_err(|error| format!("StringBuilder buffer is invalid: {:?}", error))?.to_owned(),
                                    Value::Null | Value::Object(0) | Value::Int(0) => String::new(),
                                    other => return Err(format!("StringBuilder buffer has invalid value {:?} at PC {}", other, pc)),
                                };
                                let combined = format!("{}{}", previous, value);
                                let string = self.heap.allocate_string(&combined)
                                    .map_err(|error| format!("StringBuilder append allocation failed: {:?}", error))?;
                                self.heap.set_instance_field(builder, "__stride_builder_value", Value::Object(string))
                                    .map_err(|error| format!("StringBuilder buffer update failed: {:?}", error))?;
                                pending_result = Some(Value::Object(builder));
                                pc += 3;
                                continue;
                            }
                            ("toString", "()Ljava/lang/String;") => {
                                let builder = args.first().and_then(Value::as_object)
                                    .filter(|id| *id != 0)
                                    .ok_or_else(|| format!("StringBuilder.toString receiver is null at PC {}", pc))?;
                                let value = match self.heap.get_instance_field(builder, "__stride_builder_value")
                                    .map_err(|error| format!("StringBuilder buffer lookup failed: {:?}", error))? {
                                    Value::Object(id) if id != 0 => self.heap.get_string(id)
                                        .map_err(|error| format!("StringBuilder buffer is invalid: {:?}", error))?.to_owned(),
                                    Value::Null | Value::Object(0) | Value::Int(0) => String::new(),
                                    other => return Err(format!("StringBuilder buffer has invalid value {:?} at PC {}", other, pc)),
                                };
                                let string = self.heap.allocate_string(&value)
                                    .map_err(|error| format!("StringBuilder.toString allocation failed: {:?}", error))?;
                                pending_result = Some(Value::Object(string));
                                pc += 3;
                                continue;
                            }
                            _ => {}
                        }
                    }

                    // java.lang.String.valueOf(int) is a core Java library method,
                    // not an app DEX method. Keep the primitive conversion in the
                    // interpreter so callers such as custom View.onSizeChanged can
                    // render without requiring a framework DEX implementation.
                    if target_method.is_none()
                        && target_class == "Ljava/lang/String;"
                        && target_name == "valueOf"
                        && target_proto == "(I)Ljava/lang/String;"
                    {
                        let value = match args.first() {
                            Some(Value::Int(value)) => *value,
                            other => return Err(format!(
                                "String.valueOf(int) expected one integer argument at PC {}: {:?}",
                                pc, other
                            )),
                        };
                        let string = self.heap.allocate_string(&value.to_string())
                            .map_err(|error| format!(
                                "String.valueOf(int) allocation failed at PC {}: {:?}", pc, error
                            ))?;
                        pending_result = Some(Value::Object(string));
                        pc += 3;
                        continue;
                    }

                    // java.lang.reflect.Array.newInstance(Class, int[]) is used by
                    // support libraries such as AppCompat. Class mirrors retain the
                    // exact DEX descriptor, so array rank and primitive/reference
                    // component types can be constructed without guessing.
                    if target_method.is_none()
                        && target_class == "Ljava/lang/reflect/Array;"
                        && target_name == "newInstance"
                        && target_proto == "(Ljava/lang/Class;[I)Ljava/lang/Object;"
                    {
                        let class_mirror = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Array.newInstance received a null Class at PC {}", pc))?;
                        if self.heap.get(class_mirror)
                            .map_err(|error| format!("Array.newInstance Class lookup failed: {:?}", error))?
                            .class_descriptor() != "Ljava/lang/Class;" {
                            return Err(format!("Array.newInstance received a non-Class object at PC {}", pc));
                        }
                        let descriptor_id = match self.heap.get_instance_field(
                            class_mirror, "__stride_represented_class_descriptor"
                        ).map_err(|error| format!("Array.newInstance Class descriptor lookup failed: {:?}", error))? {
                            Value::Object(id) if id != 0 => id,
                            _ => return Err(format!("Array.newInstance Class mirror has no represented descriptor at PC {}", pc)),
                        };
                        let component_descriptor = self.heap.get_string(descriptor_id)
                            .map_err(|error| format!("Array.newInstance component descriptor is invalid: {:?}", error))?
                            .to_owned();
                        let valid_component = matches!(
                            component_descriptor.as_str(),
                            "Z" | "B" | "C" | "S" | "I" | "J" | "F" | "D"
                        ) || component_descriptor.starts_with('[')
                            || (component_descriptor.starts_with('L') && component_descriptor.ends_with(';'));
                        if !valid_component || component_descriptor == "V" {
                            return Err(format!(
                                "Array.newInstance received invalid component descriptor {:?} at PC {}",
                                component_descriptor, pc
                            ));
                        }
                        let dimensions_id = args.get(1).and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Array.newInstance received null dimensions at PC {}", pc))?;
                        let dimensions_length = self.heap.array_length(dimensions_id)
                            .map_err(|error| format!("Array.newInstance dimensions are not an int array: {:?}", error))?;
                        if dimensions_length == 0 || dimensions_length > 255 {
                            return Err(format!(
                                "Array.newInstance requires 1..=255 dimensions, received {} at PC {}",
                                dimensions_length, pc
                            ));
                        }
                        let dimensions_descriptor = self.heap.get(dimensions_id)
                            .map_err(|error| format!("Array.newInstance dimensions lookup failed: {:?}", error))?
                            .class_descriptor().to_owned();
                        if dimensions_descriptor != "[I" {
                            return Err(format!(
                                "Array.newInstance dimensions must be int[], received {} at PC {}",
                                dimensions_descriptor, pc
                            ));
                        }
                        let mut dimensions = Vec::with_capacity(dimensions_length);
                        for index in 0..dimensions_length {
                            let dimension = match self.heap.get_array_element(dimensions_id, index as i32)
                                .map_err(|error| format!("Array.newInstance dimension read failed: {:?}", error))? {
                                Value::Int(value) => value,
                                other => return Err(format!(
                                    "Array.newInstance dimension {} is not an int: {:?}", index, other
                                )),
                            };
                            if dimension < 0 {
                                return Err(format!(
                                    "Array.newInstance dimension {} is negative ({}) at PC {}",
                                    index, dimension, pc
                                ));
                            }
                            dimensions.push(dimension);
                        }
                        let array = allocate_reflective_array(
                            self.heap, &component_descriptor, &dimensions, 0
                        )?;
                        pending_result = Some(Value::Object(array));
                        pc += 3;
                        continue;
                    }

                    // Array.clone is a real virtual method on every DEX array type.
                    // Arrays are not class_def entries, so ordinary hierarchy lookup cannot
                    // resolve this method_id owner. Clone the managed backing array while
                    // preserving its exact runtime descriptor and shallow element semantics.
                    if target_method.is_none()
                        && target_class.starts_with('[')
                        && target_name == "clone"
                        && target_proto == "()Ljava/lang/Object;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Array.clone receiver is null at PC {}", pc))?;
                        let actual_descriptor = self.heap.get(receiver)
                            .map_err(|error| format!("Array.clone receiver lookup failed at PC {}: {:?}", pc, error))?
                            .class_descriptor().to_owned();
                        // Reference arrays are covariant: `Object[]` is a valid owner for
                        // any `T[]` (javac emits it for enum `$VALUES.clone()`).
                        let covariant = target_class == "[Ljava/lang/Object;"
                            && (actual_descriptor.starts_with("[L") || actual_descriptor.starts_with("[["));
                        if actual_descriptor != target_class && !covariant {
                            return Err(format!(
                                "Array.clone owner mismatch at PC {}: DEX owner {} but receiver is {}",
                                pc, target_class, actual_descriptor
                            ));
                        }
                        let length = self.heap.array_length(receiver)
                            .map_err(|error| format!("Array.clone receiver is not an array at PC {}: {:?}", pc, error))?;
                        let clone = self.heap.allocate_array(&actual_descriptor, length as i32)
                            .map_err(|error| format!("Array.clone allocation failed at PC {}: {:?}", pc, error))?;
                        for index in 0..length {
                            let value = self.heap.get_array_element(receiver, index as i32)
                                .map_err(|error| format!("Array.clone read failed at index {}: {:?}", index, error))?;
                            self.heap.set_array_element(clone, index as i32, value)
                                .map_err(|error| format!("Array.clone write failed at index {}: {:?}", index, error))?;
                        }
                        pending_result = Some(Value::Object(clone));
                        pc += 3;
                        continue;
                    }

                    // Class.forName is used by apps that keep framework and application
                    // class names in metadata instead of emitting const-class instructions.
                    // Resolve the binary name against the package's DEX type inventory and
                    // return the same stable Class mirror used by const-class.
                    if (target_class == "Ljava/lang/Class;" && target_name == "forName"
                        && matches!(
                            target_proto,
                            "(Ljava/lang/String;)Ljava/lang/Class;"
                                | "(Ljava/lang/String;ZLjava/lang/ClassLoader;)Ljava/lang/Class;"
                        ))
                        || (target_class == "Ljava/lang/ClassLoader;" && target_name == "loadClass"
                            && matches!(
                                target_proto,
                                "(Ljava/lang/String;)Ljava/lang/Class;"
                                    | "(Ljava/lang/String;Z)Ljava/lang/Class;"
                            ))
                    {
                        let name_argument = if target_class == "Ljava/lang/ClassLoader;" { args.get(1) } else { args.first() };
                        let name_id = name_argument.and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("{} received a null class name at PC {}", target_name, pc))?;
                        let binary_name = self.heap.get_string(name_id)
                            .map_err(|error| format!("{} name is not a String at PC {}: {:?}", target_name, pc, error))?
                            .to_owned();
                        // Class.forName failures must be catchable ClassNotFoundExceptions:
                        // Kotlin's ReflectionFactory bootstrap and every API-level
                        // compat shim wraps forName in try/catch. A hard error here
                        // would abort class initialization instead of taking the
                        // library's fallback path.
                        let mirror = match self.resolve_class_mirror_from_name(&binary_name, pc) {
                            Ok(mirror) => mirror,
                            Err(_) => {
                                let message = format!("java.lang.ClassNotFoundException: {binary_name}");
                                match self.raise_guest_exception(
                                    "Ljava/lang/ClassNotFoundException;",
                                    &message, try_blocks, pc, trace,
                                    method_class, method_name, method_proto,
                                )? {
                                    RaisedException::Caught { handler_pc, exception } => {
                                        pending_exception = Some(exception);
                                        pc = handler_pc;
                                        continue;
                                    }
                                    RaisedException::Uncaught(thrown) => {
                                        return Ok(InterpreterReport {
                                            stop_reason: ExecutionStopReason::UncaughtException(thrown),
                                            steps_executed: steps,
                                        });
                                    }
                                }
                            }
                        };
                        pending_result = Some(Value::Object(mirror));
                        pc += 3;
                        continue;
                    }

                    // java.lang.Class reflection must return stable mirrors rather
                    // than unresolved-call nulls. This is used by framework code
                    // that inspects array component types before Array.newInstance.
                    if target_class == "Ljava/lang/Class;" && target_name == "getComponentType"
                        && target_proto == "()Ljava/lang/Class;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Class.getComponentType receiver is null at PC {}", pc))?;
                        let descriptor = self.represented_class_descriptor(receiver)?;
                        let result = match descriptor.strip_prefix('[') {
                            Some(component) => Value::Object(self.get_or_create_class_mirror(component)?),
                            None => Value::Null,
                        };
                        pending_result = Some(result);
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/Class;" && target_name == "isArray"
                        && target_proto == "()Z"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Class.isArray receiver is null at PC {}", pc))?;
                        let descriptor = self.represented_class_descriptor(receiver)?;
                        pending_result = Some(Value::Int(if descriptor.starts_with('[') { 1 } else { 0 }));
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/Class;" && target_name == "isPrimitive"
                        && target_proto == "()Z"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Class.isPrimitive receiver is null at PC {}", pc))?;
                        let descriptor = self.represented_class_descriptor(receiver)?;
                        let primitive = matches!(descriptor.as_str(), "Z" | "B" | "C" | "S" | "I" | "J" | "F" | "D");
                        pending_result = Some(Value::Int(if primitive { 1 } else { 0 }));
                        pc += 3;
                        continue;
                    }

                    // ---- Java reflection: java.lang.Class metadata ----
                    // Serialization and JSON libraries (Gson, Jackson-style
                    // mappers) drive app models through Class.getName(),
                    // getSuperclass(), isInstance()/isAssignableFrom() and
                    // the Method/Field lookup families.
                    if target_class == "Ljava/lang/Class;" && target_name == "getName"
                        && target_proto == "()Ljava/lang/String;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Class.getName receiver is null at PC {}", pc))?;
                        let descriptor = self.represented_class_descriptor(receiver)?;
                        let name = class_descriptor_to_java_name(&descriptor);
                        let string = self.heap.allocate_string(&name)
                            .map_err(|error| format!("Class.getName allocation failed at PC {}: {:?}", pc, error))?;
                        pending_result = Some(Value::Object(string));
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/Class;" && target_name == "getSimpleName"
                        && target_proto == "()Ljava/lang/String;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Class.getSimpleName receiver is null at PC {}", pc))?;
                        let descriptor = self.represented_class_descriptor(receiver)?;
                        let name = class_descriptor_to_simple_name(&descriptor);
                        let string = self.heap.allocate_string(&name)
                            .map_err(|error| format!("Class.getSimpleName allocation failed at PC {}: {:?}", pc, error))?;
                        pending_result = Some(Value::Object(string));
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/Class;" && target_name == "isAnonymousClass"
                        && target_proto == "()Z"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Class.isAnonymousClass receiver is null at PC {}", pc))?;
                        let descriptor = self.represented_class_descriptor(receiver)?;
                        pending_result = Some(Value::Int(i32::from(class_descriptor_is_anonymous(&descriptor))));
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/Class;" && target_name == "getSuperclass"
                        && target_proto == "()Ljava/lang/Class;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Class.getSuperclass receiver is null at PC {}", pc))?;
                        let descriptor = self.represented_class_descriptor(receiver)?;
                        let superclass = self.hierarchy.get_class(&descriptor)
                            .and_then(|class| class.superclass_descriptor.clone());
                        pending_result = match superclass {
                            Some(parent) => {
                                let mirror = self.get_or_create_class_mirror(&parent)?;
                                Some(Value::Object(mirror))
                            }
                            None => Some(Value::Null),
                        };
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/Class;" && target_name == "isInstance"
                        && target_proto == "(Ljava/lang/Object;)Z"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Class.isInstance receiver is null at PC {}", pc))?;
                        let descriptor = self.represented_class_descriptor(receiver)?;
                        let matches = match args.get(1).and_then(Value::as_object).filter(|id| *id != 0) {
                            Some(object) => {
                                let object_class = self.heap.get(object)
                                    .map_err(|error| format!("Class.isInstance argument lookup failed at PC {}: {:?}", pc, error))?
                                    .class_descriptor().to_owned();
                                self.hierarchy.is_assignable_from(&descriptor, &object_class)
                            }
                            None => false,
                        };
                        pending_result = Some(Value::Int(if matches { 1 } else { 0 }));
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/Class;" && target_name == "isAssignableFrom"
                        && target_proto == "(Ljava/lang/Class;)Z"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Class.isAssignableFrom receiver is null at PC {}", pc))?;
                        let target = self.represented_class_descriptor(receiver)?;
                        let argument_mirror = args.get(1).and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Class.isAssignableFrom argument Class is null at PC {}", pc))?;
                        let source = self.represented_class_descriptor(argument_mirror)?;
                        pending_result = Some(Value::Int(
                            if self.hierarchy.is_assignable_from(&target, &source) { 1 } else { 0 },
                        ));
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/Class;" && target_name == "getModifiers"
                        && target_proto == "()I"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Class.getModifiers receiver is null at PC {}", pc))?;
                        let descriptor = self.represented_class_descriptor(receiver)?;
                        let modifiers = self.hierarchy.get_class(&descriptor)
                            .map(|class| class.access_flags)
                            .unwrap_or(0x0001);
                        pending_result = Some(Value::Int(modifiers as i32));
                        pc += 3;
                        continue;
                    }

                    // Class.getDeclaredMethod(String, Class[]) / getMethod(...)
                    // resolve against linked class declarations. The parameter
                    // Class[] mirrors are turned back into descriptors; the
                    // return type comes from the single matching declaration.
                    if target_class == "Ljava/lang/Class;"
                        && matches!(target_name, "getDeclaredMethod" | "getMethod")
                        && target_proto == "(Ljava/lang/String;[Ljava/lang/Class;)Ljava/lang/reflect/Method;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Class.{} receiver is null at PC {}", target_name, pc))?;
                        let descriptor = self.represented_class_descriptor(receiver)?;
                        let name_id = args.get(1).and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Class.{} method name is null at PC {}", target_name, pc))?;
                        let method_name = self.heap.get_string(name_id)
                            .map_err(|error| format!("Class.{} name is not a String at PC {}: {:?}", target_name, pc, error))?
                            .to_owned();
                        let mut parameter_descriptors = Vec::new();
                        if let Some(array) = args.get(2).and_then(Value::as_object).filter(|id| *id != 0) {
                            let length = self.heap.array_length(array)
                                .map_err(|error| format!("Class.{} parameter array lookup failed at PC {}: {:?}", target_name, pc, error))?;
                            for index in 0..length {
                                let mirror = self.heap.get_array_element(array, index as i32)
                                    .map_err(|error| format!("Class.{} parameter read failed at PC {}: {:?}", target_name, pc, error))?
                                    .as_object().filter(|id| *id != 0)
                                    .ok_or_else(|| format!("Class.{} parameter {} Class is null at PC {}", target_name, index, pc))?;
                                parameter_descriptors.push(self.represented_class_descriptor(mirror)?);
                            }
                        }
                        // Walk the class chain; getMethod only considers public
                        // declarations like the Java API.
                        let public_only = target_name == "getMethod";
                        let mut owner = descriptor.clone();
                        // Signatures are collected into owned strings because the
                        // walk borrows the shared hierarchy behind `&self`.
                        let mut found_signature: Option<(String, String, u32)> = None;
                        for _ in 0..128 {
                            let Some(class) = self.hierarchy.get_class(&owner) else { break };
                            for ((candidate_name, candidate_proto), definition) in class.methods.iter() {
                                if candidate_name != &method_name { continue; }
                                let candidate_params = parse_parameter_descriptors(candidate_proto)?;
                                if candidate_params != parameter_descriptors { continue; }
                                if public_only && definition.access_flags & 0x0001 == 0 { continue; }
                                found_signature = Some((
                                    owner.clone(),
                                    candidate_proto.clone(),
                                    definition.access_flags,
                                ));
                                break;
                            }
                            if found_signature.is_some() { break; }
                            match &class.superclass_descriptor {
                                Some(parent) => owner = parent.clone(),
                                None => break,
                            }
                        }
                        let Some((declaring, prototype, access_flags)) = found_signature else {
                            if let Some(diagnostics) = self.diagnostics {
                                diagnostics.record_detailed(
                                    DiagnosticSeverity::MissingApi, "Reflection", "REFLECT_METHOD_NOT_FOUND",
                                    "A reflected method lookup found no linked DEX declaration",
                                    Some(&format!("{}->{}{}", descriptor, method_name, parameter_descriptors.join(""))),
                                    Some("Check the reflected class, method name and parameter types against the loaded DEX declarations"),
                                );
                            }
                            // NoSuchMethodException is a normal, catchable lookup
                            // failure: API-level compat shims catch it to pick
                            // fallback implementations.
                            let message = format!("java.lang.NoSuchMethodException: {}.{}({})",
                                class_descriptor_to_java_name(&descriptor), method_name,
                                parameter_descriptors.join(""));
                            match self.raise_guest_exception(
                                "Ljava/lang/NoSuchMethodException;",
                                &message, try_blocks, pc, trace,
                                raising_frame_class, raising_frame_name, raising_frame_proto,
                            )? {
                                RaisedException::Caught { handler_pc, exception } => {
                                    pending_exception = Some(exception);
                                    pc = handler_pc;
                                    continue;
                                }
                                RaisedException::Uncaught(thrown) => {
                                    return Ok(InterpreterReport {
                                        stop_reason: ExecutionStopReason::UncaughtException(thrown),
                                        steps_executed: steps,
                                    });
                                }
                            }
                        };
                        let method = self.allocate_reflect_method(&declaring, &method_name, &prototype, access_flags)?;
                        pending_result = Some(Value::Object(method));
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/Class;"
                        && matches!(target_name, "getDeclaredMethods" | "getMethods")
                        && target_proto == "()[Ljava/lang/reflect/Method;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Class.{} receiver is null at PC {}", target_name, pc))?;
                        let descriptor = self.represented_class_descriptor(receiver)?;
                        let public_only = target_name == "getMethods";
                        let mut signatures: Vec<(String, String, String)> = Vec::new();
                        let mut owner = descriptor.clone();
                        for _ in 0..128 {
                            let Some(class) = self.hierarchy.get_class(&owner) else { break };
                            for ((name, prototype), definition) in class.methods.iter() {
                                if public_only && definition.access_flags & 0x0001 == 0 { continue; }
                                signatures.push((owner.clone(), name.clone(), prototype.clone()));
                            }
                            match &class.superclass_descriptor {
                                Some(parent) => owner = parent.clone(),
                                None => break,
                            }
                        }
                        // getDeclaredMethods returns only the receiver class's own
                        // declarations; getMethods walks the whole chain.
                        if !public_only {
                            signatures.retain(|(declaring, _, _)| declaring == &descriptor);
                        }
                        let array = self.heap.allocate_array(
                            "[Ljava/lang/reflect/Method;", signatures.len() as i32
                        ).map_err(|error| format!("Class.{} array allocation failed at PC {}: {:?}", target_name, pc, error))?;
                        for (index, (declaring, name, prototype)) in signatures.iter().enumerate() {
                            let access_flags = self.hierarchy.get_class(declaring)
                                .and_then(|class| class.methods.get(&(name.clone(), prototype.clone())))
                                .map(|definition| definition.access_flags)
                                .unwrap_or(0x0001);
                            let method = self.allocate_reflect_method(declaring, name, prototype, access_flags)?;
                            self.heap.set_array_element(array, index as i32, Value::Object(method))
                                .map_err(|error| format!("Class.{} array write failed at PC {}: {:?}", target_name, pc, error))?;
                        }
                        pending_result = Some(Value::Object(array));
                        pc += 3;
                        continue;
                    }

                    // Class.getDeclaredField(String) / getField(String).
                    if target_class == "Ljava/lang/Class;"
                        && matches!(target_name, "getDeclaredField" | "getField")
                        && target_proto == "(Ljava/lang/String;)Ljava/lang/reflect/Field;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Class.{} receiver is null at PC {}", target_name, pc))?;
                        let descriptor = self.represented_class_descriptor(receiver)?;
                        let name_id = args.get(1).and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Class.{} field name is null at PC {}", target_name, pc))?;
                        let field_name = self.heap.get_string(name_id)
                            .map_err(|error| format!("Class.{} name is not a String at PC {}: {:?}", target_name, pc, error))?
                            .to_owned();
                        let public_only = target_name == "getField";
                        let mut owner = descriptor.clone();
                        let mut found: Option<(String, String, u32, bool)> = None;
                        for _ in 0..128 {
                            let Some(class) = self.hierarchy.get_class(&owner) else { break };
                            if let Some(definition) = class.fields.get(&field_name) {
                                if !(public_only && definition.access_flags & 0x0001 == 0) {
                                    found = Some((
                                        owner.clone(),
                                        definition.field_type.clone(),
                                        definition.access_flags,
                                        definition.is_static,
                                    ));
                                    break;
                                }
                            }
                            match &class.superclass_descriptor {
                                Some(parent) => owner = parent.clone(),
                                None => break,
                            }
                        }
                        if found.is_none() {
                            found = reflected_framework_static_field(&descriptor, &field_name);
                        }
                        let Some((declaring, field_type, access_flags, is_static)) = found else {
                            if let Some(diagnostics) = self.diagnostics {
                                diagnostics.record_detailed(
                                    DiagnosticSeverity::MissingApi, "Reflection", "REFLECT_FIELD_NOT_FOUND",
                                    "A reflected field lookup found no linked DEX declaration",
                                    Some(&format!("{}->{}", descriptor, field_name)),
                                    Some("Check the reflected class and field name against the loaded DEX declarations"),
                                );
                            }
                            // NoSuchFieldException is catchable: atomicfu's
                            // fallback chains and serialization libraries catch
                            // it before switching strategies.
                            let message = format!("java.lang.NoSuchFieldException: {}.{}",
                                class_descriptor_to_java_name(&descriptor), field_name);
                            match self.raise_guest_exception(
                                "Ljava/lang/NoSuchFieldException;",
                                &message, try_blocks, pc, trace,
                                raising_frame_class, raising_frame_name, raising_frame_proto,
                            )? {
                                RaisedException::Caught { handler_pc, exception } => {
                                    pending_exception = Some(exception);
                                    pc = handler_pc;
                                    continue;
                                }
                                RaisedException::Uncaught(thrown) => {
                                    return Ok(InterpreterReport {
                                        stop_reason: ExecutionStopReason::UncaughtException(thrown),
                                        steps_executed: steps,
                                    });
                                }
                            }
                        };
                        let field = self.allocate_reflect_field(&declaring, &field_name, &field_type, access_flags, is_static)?;
                        pending_result = Some(Value::Object(field));
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/Class;" && target_name == "getDeclaredFields"
                        && target_proto == "()[Ljava/lang/reflect/Field;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Class.getDeclaredFields receiver is null at PC {}", pc))?;
                        let descriptor = self.represented_class_descriptor(receiver)?;
                        let mut entries: Vec<(String, u32, bool, String)> = Vec::new();
                        if let Some(class) = self.hierarchy.get_class(&descriptor) {
                            for (name, definition) in class.fields.iter() {
                                entries.push((
                                    definition.field_type.clone(),
                                    definition.access_flags,
                                    definition.is_static,
                                    name.clone(),
                                ));
                            }
                        }
                        let array = self.heap.allocate_array(
                            "[Ljava/lang/reflect/Field;", entries.len() as i32
                        ).map_err(|error| format!("Class.getDeclaredFields array allocation failed at PC {}: {:?}", pc, error))?;
                        for (index, (field_type, access_flags, is_static, name)) in entries.iter().enumerate() {
                            let field = self.allocate_reflect_field(&descriptor, name, field_type, *access_flags, *is_static)?;
                            self.heap.set_array_element(array, index as i32, Value::Object(field))
                                .map_err(|error| format!("Class.getDeclaredFields array write failed at PC {}: {:?}", pc, error))?;
                        }
                        pending_result = Some(Value::Object(array));
                        pc += 3;
                        continue;
                    }

                    // Class.newInstance(): allocate the represented class and
                    // run its no-argument constructor like Object.<init>.
                    if target_class == "Ljava/lang/Class;" && target_name == "newInstance"
                        && target_proto == "()Ljava/lang/Object;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Class.newInstance receiver is null at PC {}", pc))?;
                        let descriptor = self.represented_class_descriptor(receiver)?;
                        let constructor_proto = "()V";
                        let mut owner = descriptor.clone();
                        let mut constructor_id = None;
                        for _ in 0..128 {
                            let Some(class) = self.hierarchy.get_class(&owner) else { break };
                            if class.methods.contains_key(&("<init>".to_owned(), constructor_proto.to_owned())) {
                                if let Some(id) = self.method_lookup
                                    .and_then(|lookup| lookup.get(&(owner.clone(), "<init>".to_owned(), constructor_proto.to_owned())).copied()) {
                                    constructor_id = Some(id);
                                    break;
                                }
                            }
                            match &class.superclass_descriptor {
                                Some(parent) => owner = parent.clone(),
                                None => break,
                            }
                        }
                        let instance = self.heap.allocate_instance(&descriptor)
                            .map_err(|error| format!("Class.newInstance allocation failed for {} at PC {}: {:?}", descriptor, pc, error))?;
                        if let Some(id) = constructor_id {
                            let remaining = step_limit.saturating_sub(steps);
                            let trace_depth_before_call = trace.frames.len();
                            let sub_report = self.execute_internal(id, &[Value::Object(instance)], remaining, call_depth + 1, trace)
                                .map_err(|error| format!("Class.newInstance constructor for {} failed at PC {}: {}", descriptor, pc, error))?;
                            steps += sub_report.steps_executed;
                            if let ExecutionStopReason::UncaughtException(mut uncaught_ex) = sub_report.stop_reason {
                                // Mirror the standard nested-call exception handling:
                                // a handler in this frame catches the constructor
                                // exception; otherwise it keeps unwinding.
                                let mut caught_pc = None;
                                for block in try_blocks.iter() {
                                    if block.covers(pc) {
                                        if let Some(target) = block.find_handler(&uncaught_ex.class_descriptor, |t, s| self.hierarchy.is_assignable_from(t, s)) {
                                            caught_pc = Some(target);
                                            break;
                                        }
                                    }
                                }
                                if let Some(target) = caught_pc {
                                    trace.frames.truncate(trace_depth_before_call);
                                    pending_exception = Some(uncaught_ex.exception_object);
                                    pc = target;
                                    continue;
                                }
                                trace.push_frame(&method_class, &method_name, &method_proto, pc);
                                uncaught_ex.stack_trace = trace.clone();
                                return Ok(InterpreterReport {
                                    stop_reason: ExecutionStopReason::UncaughtException(uncaught_ex),
                                    steps_executed: steps,
                                });
                            }
                            if let ExecutionStopReason::StepLimitExceeded = sub_report.stop_reason {
                                return Ok(InterpreterReport {
                                    stop_reason: ExecutionStopReason::StepLimitExceeded,
                                    steps_executed: steps,
                                });
                            }
                        }
                        pending_result = Some(Value::Object(instance));
                        pc += 3;
                        continue;
                    }

                    // ---- java.lang.reflect.Method ----
                    // Method.invoke re-enters the interpreter with the resolved
                    // DEX declaration, unboxing the Object[] arguments and boxing
                    // primitive returns like the JVM does for reflective calls.
                    if target_class == "Ljava/lang/reflect/Method;" && target_name == "invoke"
                        && target_proto == "(Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Method.invoke receiver is null at PC {}", pc))?;
                        if self.heap.get(receiver)
                            .map_err(|error| format!("Method.invoke receiver lookup failed at PC {}: {:?}", pc, error))?
                            .class_descriptor() != "Ljava/lang/reflect/Method;" {
                            return Err(format!("Method.invoke receiver is not a Method object at PC {}", pc));
                        }
                        let declaring = self.reflect_string_field(receiver, "__stride_target_class")?;
                        let method_name = self.reflect_string_field(receiver, "__stride_target_name")?;
                        let prototype = self.reflect_string_field(receiver, "__stride_target_proto")?;
                        let access_flags = self.reflect_modifiers(receiver)? as u32;
                        let is_static = access_flags & 0x0008 != 0;
                        let parameter_descriptors = parse_parameter_descriptors(&prototype)?;
                        let return_descriptor = parse_return_descriptor(&prototype)?;
                        // Resolve the target declaration to a runtime method ID.
                        let method_id = self.method_lookup
                            .and_then(|lookup| lookup.get(&(declaring.clone(), method_name.clone(), prototype.clone())).copied());
                        let Some(method_id) = method_id else {
                            if let Some(diagnostics) = self.diagnostics {
                                diagnostics.record_detailed(
                                    DiagnosticSeverity::MissingApi, "Reflection", "REFLECT_INVOKE_TARGET_UNRESOLVED",
                                    "A reflective invocation found no executable DEX body for the reflected declaration",
                                    Some(&format!("{}->{}{}", declaring, method_name, prototype)),
                                    Some("The declaration is linked but has no loaded method body; framework reflect targets are not yet bridged"),
                                );
                            }
                            return Err(format!(
                                "java.lang.reflect.InvocationTargetException: no executable body for {}->{}{} at PC {}",
                                declaring, method_name, prototype, pc
                            ));
                        };
                        // Receiver for instance methods; static methods ignore it.
                        let receiver_object = if is_static {
                            None
                        } else {
                            match args.get(1).and_then(Value::as_object).filter(|id| *id != 0) {
                                Some(object) => Some(object),
                                None => return Err(format!(
                                    "java.lang.NullPointerException: Method.invoke receiver for instance method {}->{} at PC {}",
                                    declaring, method_name, pc
                                )),
                            }
                        };
                        // Unbox Object[] arguments per the prototype.
                        let mut invoke_args = Vec::with_capacity(parameter_descriptors.len() + 1);
                        if let Some(object) = receiver_object {
                            invoke_args.push(Value::Object(object));
                        }
                        if let Some(array) = args.get(2).and_then(Value::as_object).filter(|id| *id != 0) {
                            let length = self.heap.array_length(array)
                                .map_err(|error| format!("Method.invoke argument array lookup failed at PC {}: {:?}", pc, error))?;
                            if length as usize != parameter_descriptors.len() {
                                return Err(format!(
                                    "java.lang.IllegalArgumentException: Method.invoke expected {} arguments, received {} at PC {}",
                                    parameter_descriptors.len(), length, pc
                                ));
                            }
                            for (index, descriptor) in parameter_descriptors.iter().enumerate() {
                                let element = self.heap.get_array_element(array, index as i32)
                                    .map_err(|error| format!("Method.invoke argument read failed at PC {}: {:?}", pc, error))?;
                                invoke_args.push(self.unbox_reflection_value(&element, descriptor, index)?);
                            }
                        } else if !parameter_descriptors.is_empty() {
                            return Err(format!(
                                "java.lang.IllegalArgumentException: Method.invoke expected {} arguments, received null array at PC {}",
                                parameter_descriptors.len(), pc
                            ));
                        }
                        let remaining = step_limit.saturating_sub(steps);
                        let trace_depth_before_call = trace.frames.len();
                        let sub_report = self.execute_internal(method_id, &invoke_args, remaining, call_depth + 1, trace)
                            .map_err(|error| format!(
                                "Reflective {}->{}{} invocation at PC {}: {}",
                                declaring, method_name, prototype, pc, error
                            ))?;
                        steps += sub_report.steps_executed;
                        match sub_report.stop_reason {
                            ExecutionStopReason::ReturnedValue(value) => {
                                pending_result = Some(self.box_reflection_value(value, &return_descriptor)?);
                            }
                            ExecutionStopReason::ReturnedVoid | ExecutionStopReason::StepLimitExceeded => {
                                pending_result = None;
                            }
                            ExecutionStopReason::UncaughtException(mut uncaught_ex) => {
                                let mut caught_pc = None;
                                for block in try_blocks.iter() {
                                    if block.covers(pc) {
                                        if let Some(target) = block.find_handler(&uncaught_ex.class_descriptor, |t, s| self.hierarchy.is_assignable_from(t, s)) {
                                            caught_pc = Some(target);
                                            break;
                                        }
                                    }
                                }
                                if let Some(target) = caught_pc {
                                    trace.frames.truncate(trace_depth_before_call);
                                    pending_exception = Some(uncaught_ex.exception_object);
                                    pc = target;
                                    continue;
                                }
                                trace.push_frame(&method_class, &method_name, &method_proto, pc);
                                uncaught_ex.stack_trace = trace.clone();
                                return Ok(InterpreterReport {
                                    stop_reason: ExecutionStopReason::UncaughtException(uncaught_ex),
                                    steps_executed: steps,
                                });
                            }
                        }
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/reflect/Method;" && target_name == "getName"
                        && target_proto == "()Ljava/lang/String;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Method.getName receiver is null at PC {}", pc))?;
                        let name = self.reflect_string_field(receiver, "__stride_target_name")?;
                        let string = self.heap.allocate_string(&name)
                            .map_err(|error| format!("Method.getName allocation failed at PC {}: {:?}", pc, error))?;
                        pending_result = Some(Value::Object(string));
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/reflect/Method;" && target_name == "getDeclaringClass"
                        && target_proto == "()Ljava/lang/Class;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Method.getDeclaringClass receiver is null at PC {}", pc))?;
                        let declaring = self.reflect_string_field(receiver, "__stride_target_class")?;
                        let mirror = self.get_or_create_class_mirror(&declaring)?;
                        pending_result = Some(Value::Object(mirror));
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/reflect/Method;" && target_name == "getParameterTypes"
                        && target_proto == "()[Ljava/lang/Class;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Method.getParameterTypes receiver is null at PC {}", pc))?;
                        let prototype = self.reflect_string_field(receiver, "__stride_target_proto")?;
                        let parameters = parse_parameter_descriptors(&prototype)?;
                        let array = self.heap.allocate_array("[Ljava/lang/Class;", parameters.len() as i32)
                            .map_err(|error| format!("Method.getParameterTypes allocation failed at PC {}: {:?}", pc, error))?;
                        for (index, descriptor) in parameters.iter().enumerate() {
                            let mirror = self.get_or_create_class_mirror(descriptor)?;
                            self.heap.set_array_element(array, index as i32, Value::Object(mirror))
                                .map_err(|error| format!("Method.getParameterTypes write failed at PC {}: {:?}", pc, error))?;
                        }
                        pending_result = Some(Value::Object(array));
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/reflect/Method;" && target_name == "getReturnType"
                        && target_proto == "()Ljava/lang/Class;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Method.getReturnType receiver is null at PC {}", pc))?;
                        let prototype = self.reflect_string_field(receiver, "__stride_target_proto")?;
                        let returns = parse_return_descriptor(&prototype)?;
                        let mirror = self.get_or_create_class_mirror(&returns)?;
                        pending_result = Some(Value::Object(mirror));
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/reflect/Method;" && target_name == "getModifiers"
                        && target_proto == "()I"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Method.getModifiers receiver is null at PC {}", pc))?;
                        pending_result = Some(Value::Int(self.reflect_modifiers(receiver)?));
                        pc += 3;
                        continue;
                    }

                    // ---- java.lang.reflect.Field ----
                    // Field.get/set operate on the managed heap: instance fields
                    // through the receiver object, static fields through the shared
                    // static-field store. Java access checks are not enforced;
                    // Stride's reflective surface is already host-privileged.
                    if target_class == "Ljava/lang/reflect/Field;" && target_name == "get"
                        && target_proto == "(Ljava/lang/Object;)Ljava/lang/Object;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Field.get receiver is null at PC {}", pc))?;
                        let declaring = self.reflect_string_field(receiver, "__stride_target_class")?;
                        let field_name = self.reflect_string_field(receiver, "__stride_target_name")?;
                        let field_type = self.reflect_string_field(receiver, "__stride_field_type")?;
                        let is_static = self.heap.get_instance_field(receiver, "__stride_field_static")
                            .map_err(|error| format!("Field.get static lookup failed at PC {}: {:?}", pc, error))?
                            .as_int() != 0;
                        let raw = if is_static {
                            if declaring == "Lsun/misc/Unsafe;" && field_name == "theUnsafe" {
                                Value::Object(self.get_or_allocate_unsafe_singleton()?)
                            } else {
                                self.read_static_field(&(declaring, field_name))
                            }
                        } else {
                            let object = args.get(1).and_then(Value::as_object)
                                .filter(|id| *id != 0)
                                .ok_or_else(|| format!("java.lang.NullPointerException: Field.get instance receiver is null at PC {}", pc))?;
                            self.heap.get_instance_field(object, &field_name)
                                .map_err(|error| format!("Field.get instance field {} lookup failed at PC {}: {:?}", field_name, pc, error))?
                        };
                        pending_result = Some(self.box_reflection_value(raw, &field_type)?);
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/reflect/Field;" && target_name == "getInt"
                        && target_proto == "(Ljava/lang/Object;)I"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Field.getInt receiver is null at PC {}", pc))?;
                        let declaring = self.reflect_string_field(receiver, "__stride_target_class")?;
                        let field_name = self.reflect_string_field(receiver, "__stride_target_name")?;
                        let field_type = self.reflect_string_field(receiver, "__stride_field_type")?;
                        if field_type != "I" {
                            return Err(format!("java.lang.IllegalArgumentException: Field.getInt cannot read {} at PC {}", field_type, pc));
                        }
                        let is_static = self.heap.get_instance_field(receiver, "__stride_field_static")
                            .map_err(|error| format!("Field.getInt static lookup failed at PC {}: {:?}", pc, error))?
                            .as_int() != 0;
                        let raw = if is_static {
                            self.read_static_field(&(declaring, field_name))
                        } else {
                            let object = args.get(1).and_then(Value::as_object)
                                .filter(|id| *id != 0)
                                .ok_or_else(|| format!("java.lang.NullPointerException: Field.getInt instance receiver is null at PC {}", pc))?;
                            self.heap.get_instance_field(object, &field_name)
                                .map_err(|error| format!("Field.getInt field {} lookup failed at PC {}: {:?}", field_name, pc, error))?
                        };
                        pending_result = Some(Value::Int(raw.as_int()));
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/reflect/Field;" && target_name == "set"
                        && target_proto == "(Ljava/lang/Object;Ljava/lang/Object;)V"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Field.set receiver is null at PC {}", pc))?;
                        let declaring = self.reflect_string_field(receiver, "__stride_target_class")?;
                        let field_name = self.reflect_string_field(receiver, "__stride_target_name")?;
                        let field_type = self.reflect_string_field(receiver, "__stride_field_type")?;
                        let is_static = self.heap.get_instance_field(receiver, "__stride_field_static")
                            .map_err(|error| format!("Field.set static lookup failed at PC {}: {:?}", pc, error))?
                            .as_int() != 0;
                        let value = args.get(2).cloned().unwrap_or(Value::Null);
                        let unboxed = self.unbox_reflection_value(&value, &field_type, 0)?;
                        if is_static {
                            self.write_static_field((declaring, field_name), unboxed);
                        } else {
                            let object = args.get(1).and_then(Value::as_object)
                                .filter(|id| *id != 0)
                                .ok_or_else(|| format!("java.lang.NullPointerException: Field.set instance receiver is null at PC {}", pc))?;
                            self.heap.set_instance_field(object, &field_name, unboxed)
                                .map_err(|error| format!("Field.set instance write failed at PC {}: {:?}", pc, error))?;
                        }
                        pending_result = None;
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/reflect/Field;" && target_name == "getName"
                        && target_proto == "()Ljava/lang/String;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Field.getName receiver is null at PC {}", pc))?;
                        let name = self.reflect_string_field(receiver, "__stride_target_name")?;
                        let string = self.heap.allocate_string(&name)
                            .map_err(|error| format!("Field.getName allocation failed at PC {}: {:?}", pc, error))?;
                        pending_result = Some(Value::Object(string));
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/reflect/Field;" && target_name == "getType"
                        && target_proto == "()Ljava/lang/Class;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Field.getType receiver is null at PC {}", pc))?;
                        let field_type = self.reflect_string_field(receiver, "__stride_field_type")?;
                        let mirror = self.get_or_create_class_mirror(&field_type)?;
                        pending_result = Some(Value::Object(mirror));
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/reflect/Field;" && target_name == "getModifiers"
                        && target_proto == "()I"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Field.getModifiers receiver is null at PC {}", pc))?;
                        pending_result = Some(Value::Int(self.reflect_modifiers(receiver)?));
                        pc += 3;
                        continue;
                    }

                    // setAccessible only records the requested state. Stride's
                    // reflective surface does not enforce Java access checks, so
                    // the flag is stored for guest-visible getAccessible queries.
                    if target_class == "Ljava/lang/reflect/Field;" && target_name == "setAccessible"
                        && target_proto == "(Z)V"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Field.setAccessible receiver is null at PC {}", pc))?;
                        let flag = args.get(1).map(Value::as_int).unwrap_or(0) != 0;
                        self.heap.set_instance_field(receiver, "__stride_accessible", Value::Int(if flag { 1 } else { 0 }))
                            .map_err(|error| format!("Field.setAccessible write failed at PC {}: {:?}", pc, error))?;
                        pending_result = None;
                        pc += 3;
                        continue;
                    }

                    if target_class == "Ljava/lang/reflect/Field;" && target_name == "getDeclaringClass"
                        && target_proto == "()Ljava/lang/Class;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Field.getDeclaringClass receiver is null at PC {}", pc))?;
                        let declaring = self.reflect_string_field(receiver, "__stride_target_class")?;
                        let mirror = self.get_or_create_class_mirror(&declaring)?;
                        pending_result = Some(Value::Object(mirror));
                        pc += 3;
                        continue;
                    }

                    // ---- java.lang.reflect.Modifier ----
                    if target_class == "Ljava/lang/reflect/Modifier;" && target_proto == "(I)Z" {
                        let bit = match target_name {
                            "isPublic" => 0x0001,
                            "isPrivate" => 0x0002,
                            "isProtected" => 0x0004,
                            "isStatic" => 0x0008,
                            "isFinal" => 0x0010,
                            "isSynchronized" => 0x0020,
                            "isVolatile" => 0x0040,
                            "isTransient" => 0x0080,
                            "isNative" => 0x0100,
                            "isInterface" => 0x0200,
                            "isAbstract" => 0x0400,
                            "isStrict" => 0x0800,
                            _ => 0,
                        };
                        if bit != 0 {
                            let modifiers = args.first().map(Value::as_int).unwrap_or(0);
                            pending_result = Some(Value::Int(if modifiers & bit as i32 != 0 { 1 } else { 0 }));
                            pc += 3;
                            continue;
                        }
                    }

                    // Thread.getStackTrace exposes the active guest DEX call frames.
                    // The interpreter records exceptional unwind frames; the current
                    // executing caller is added explicitly so callers never receive a
                    // fabricated success-shaped null result.
                    if target_class == "Ljava/lang/Thread;"
                        && target_name == "getStackTrace"
                        && target_proto == "()[Ljava/lang/StackTraceElement;"
                    {
                        let receiver = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Thread.getStackTrace receiver is null at PC {}", pc))?;
                        if !self.heap.contains(receiver) {
                            return Err(format!("Thread.getStackTrace receiver is invalid at PC {}", pc));
                        }
                        let mut frames = vec![
                            // Real Android prepends the hidden VM entry frames; kotlin's
                            // Intrinsics sanitizeStackTrace walks the trace assuming they
                            // exist, and a 1-element trace made it read index 1 of a
                            // length-1 array (ArrayIndexOutOfBounds, Subway Surfers).
                            crate::exceptions::StackFrameInfo {
                                class_descriptor: "Ldalvik/system/VMStack;".to_owned(),
                                method_name: "getThreadStackTrace".to_owned(),
                                prototype: "([Ljava/lang/Thread;)[Ljava/lang/StackTraceElement;".to_owned(),
                                code_unit_offset: 0,
                            },
                            crate::exceptions::StackFrameInfo {
                                class_descriptor: "Ljava/lang/Thread;".to_owned(),
                                method_name: "getStackTrace".to_owned(),
                                prototype: "()[Ljava/lang/StackTraceElement;".to_owned(),
                                code_unit_offset: 0,
                            },
                        ];
                        frames.extend(trace.frames.clone());
                        frames.push(crate::exceptions::StackFrameInfo {
                            class_descriptor: method_class.to_owned(),
                            method_name: method_name.to_owned(),
                            prototype: method_proto.to_owned(),
                            code_unit_offset: pc,
                        });
                        let array = self.heap.allocate_array(
                            "[Ljava/lang/StackTraceElement;", frames.len() as i32
                        ).map_err(|error| format!("Thread.getStackTrace array allocation failed: {:?}", error))?;
                        // Android stack traces list the innermost frame first:
                        // [VMStack.getThreadStackTrace, Thread.getStackTrace, caller…].
                        for (index, frame) in frames.iter().enumerate() {
                            let element = self.heap.allocate_instance("Ljava/lang/StackTraceElement;")
                                .map_err(|error| format!("StackTraceElement allocation failed: {:?}", error))?;
                            let class_name = frame.class_descriptor
                                .strip_prefix('L').unwrap_or(&frame.class_descriptor)
                                .strip_suffix(';').unwrap_or(&frame.class_descriptor)
                                .replace('/', ".");
                            let class_string = self.heap.allocate_string(&class_name)
                                .map_err(|error| format!("StackTraceElement class allocation failed: {:?}", error))?;
                            let method_string = self.heap.allocate_string(&frame.method_name)
                                .map_err(|error| format!("StackTraceElement method allocation failed: {:?}", error))?;
                            self.heap.set_instance_field(element, "declaringClass", Value::Object(class_string))
                                .map_err(|error| format!("StackTraceElement class field failed: {:?}", error))?;
                            self.heap.set_instance_field(element, "methodName", Value::Object(method_string))
                                .map_err(|error| format!("StackTraceElement method field failed: {:?}", error))?;
                            self.heap.set_instance_field(element, "fileName", Value::Null)
                                .map_err(|error| format!("StackTraceElement file field failed: {:?}", error))?;
                            self.heap.set_instance_field(element, "lineNumber", Value::Int(-1))
                                .map_err(|error| format!("StackTraceElement line field failed: {:?}", error))?;
                            self.heap.set_array_element(array, index as i32, Value::Object(element))
                                .map_err(|error| format!("Thread.getStackTrace element assignment failed: {:?}", error))?;
                        }
                        pending_result = Some(Value::Object(array));
                        pc += 3;
                        continue;
                    }

                    // Executors.newFixedThreadPool(int, ThreadFactory) is part of the
                    // Java boot-library surface used by AndroidX ArchTaskExecutor during
                    // Activity construction. Represent the pool as a managed guest object;
                    // execution is intentionally not claimed to be parallel until the
                    // scheduler can safely dispatch guest Runnable callbacks.
                    if target_method.is_none()
                        && target_class == "Ljava/util/concurrent/Executors;"
                        && target_name == "newFixedThreadPool"
                        && target_proto == "(ILjava/util/concurrent/ThreadFactory;)Ljava/util/concurrent/ExecutorService;"
                    {
                        let pool_size = match args.first() {
                            Some(Value::Int(size)) if *size > 0 => *size,
                            _ => return Err(format!(
                                "Invalid pool size for Executors.newFixedThreadPool at PC {}",
                                pc
                            )),
                        };
                        if !matches!(args.get(1), Some(Value::Object(id)) if *id != 0) {
                            return Err(format!(
                                "Invalid ThreadFactory for Executors.newFixedThreadPool at PC {}",
                                pc
                            ));
                        }
                        let executor = self.heap.allocate_instance(
                            "Ljava/util/concurrent/ThreadPoolExecutor;"
                        ).map_err(|error| format!(
                            "ThreadPoolExecutor allocation failed at PC {}: {:?}", pc, error
                        ))?;
                        self.heap.set_instance_field(executor, "__stride_core_pool_size", Value::Int(pool_size))
                            .map_err(|error| format!("ThreadPoolExecutor core size initialization failed: {:?}", error))?;
                        self.heap.set_instance_field(executor, "__stride_max_pool_size", Value::Int(pool_size))
                            .map_err(|error| format!("ThreadPoolExecutor max size initialization failed: {:?}", error))?;
                        self.heap.set_instance_field(executor, "__stride_thread_factory", args[1])
                            .map_err(|error| format!("ThreadPoolExecutor factory initialization failed: {:?}", error))?;
                        self.heap.set_instance_field(executor, "__stride_shutdown", Value::Int(0))
                            .map_err(|error| format!("ThreadPoolExecutor state initialization failed: {:?}", error))?;
                        pending_result = Some(Value::Object(executor));
                        pc += 3;
                        continue;
                    }

                    // java.lang.Object.<init>()V is a VM intrinsic: every Java
                    // object ultimately invokes it, but it has no DEX body or JNI
                    // implementation. Resolve this exact boot method as a no-op.
                    // Keep the signature exact; do not turn arbitrary unresolved
                    // constructors into successful calls.
                    if target_method.is_none()
                        && target_class == "Ljava/lang/Object;"
                        && target_name == "<init>"
                        && target_proto == "()V"
                    {
                        match args.first() {
                            Some(Value::Object(receiver)) if *receiver != 0 => {
                                pending_result = None;
                                pc += 3;
                                continue;
                            }
                            _ => return Err(format!(
                                "Invalid null receiver for intrinsic Object.<init>()V at PC {}",
                                pc
                            )),
                        }
                    }

                    // WeakReference stores its constructor argument in the inherited
                    // Reference.referent field. Keep this exact boot signature managed:
                    // the runtime does not emulate GC-driven weak reachability/clearing.
                    if target_method.is_none()
                        && target_class == "Ljava/lang/ref/WeakReference;"
                        && target_name == "<init>"
                        && target_proto == "(Ljava/lang/Object;)V"
                    {
                        let receiver = match args.first() {
                            Some(Value::Object(id)) if *id != 0 => *id,
                            _ => return Err(format!(
                                "Invalid null receiver for intrinsic WeakReference.<init>(Object)V at PC {}",
                                pc
                            )),
                        };
                        self.heap.get(receiver).map_err(|error| format!(
                            "Invalid WeakReference receiver at PC {}: {:?}", pc, error
                        ))?;
                        let referent = match args.get(1) {
                            Some(Value::Null) | Some(Value::Object(0)) => Value::Null,
                            Some(Value::Object(id)) => {
                                self.heap.get(*id).map_err(|error| format!(
                                    "Invalid WeakReference referent at PC {}: {:?}", pc, error
                                ))?;
                                Value::Object(*id)
                            }
                            _ => return Err(format!(
                                "Invalid referent for intrinsic WeakReference.<init>(Object)V at PC {}",
                                pc
                            )),
                        };
                        self.heap.set_instance_field(receiver, "referent", referent)
                            .map_err(|error| format!("WeakReference referent initialization failed: {:?}", error))?;
                        pending_result = None;
                        pc += 3;
                        continue;
                    }

                    // get() and clear() are declared on java.lang.ref.Reference,
                    // inherited by WeakReference. They operate on the managed referent
                    // slot; this is a compatibility subset, not a weak-GC implementation.
                    if target_method.is_none()
                        && target_class == "Ljava/lang/ref/Reference;"
                        && matches!(
                            (target_name, target_proto),
                            ("get", "()Ljava/lang/Object;") | ("clear", "()V")
                        )
                    {
                        let receiver = match args.first() {
                            Some(Value::Object(id)) if *id != 0 => *id,
                            _ => return Err(format!(
                                "Invalid null receiver for Reference.{}{} at PC {}",
                                target_name, target_proto, pc
                            )),
                        };
                        self.heap.get(receiver).map_err(|error| format!(
                            "Invalid Reference receiver for {}{} at PC {}: {:?}",
                            target_name, target_proto, pc, error
                        ))?;
                        if target_name == "get" {
                            let referent = self.heap.get_instance_field(receiver, "referent")
                                .unwrap_or(Value::Null);
                            pending_result = Some(referent);
                        } else {
                            self.heap.set_instance_field(receiver, "referent", Value::Null)
                                .map_err(|error| format!("Reference.clear() failed: {:?}", error))?;
                            pending_result = None;
                        }
                        pc += 3;
                        continue;
                    }

                    // AtomicReference's no-argument constructor initializes its
                    // backing value to null. DEX new-instance objects are zero-initialized,
                    // so this exact boot-library constructor is a safe no-op intrinsic.
                    // Keep this limited to the no-arg signature; constructors accepting an
                    // initial value must execute a real framework implementation.
                    // WeakHashMap's no-argument constructor leaves its lazily
                    // allocated table and bookkeeping fields at their zero values.
                    // Validate the receiver and keep this intrinsic signature-exact.
                    if target_method.is_none()
                        && target_class == "Ljava/util/WeakHashMap;"
                        && target_name == "<init>"
                        && target_proto == "()V"
                    {
                        match args.first() {
                            Some(Value::Object(receiver)) if *receiver != 0 => {
                                self.heap.get(*receiver).map_err(|error| format!(
                                    "Invalid receiver for WeakHashMap.<init>()V at PC {}: {:?}",
                                    pc, error
                                ))?;
                                // Initialize the default load factor. Backing-table and
                                // weak-reference operations remain separate compatibility work.
                                self.heap.set_instance_field(*receiver, "loadFactor", Value::Float(0.75))
                                    .map_err(|error| format!("WeakHashMap loadFactor initialization failed: {:?}", error))?;
                                self.heap.set_instance_field(*receiver, "threshold", Value::Int(0))
                                    .map_err(|error| format!("WeakHashMap threshold initialization failed: {:?}", error))?;
                                pending_result = None;
                                pc += 3;
                                continue;
                            }
                            _ => return Err(format!(
                                "Invalid null receiver for intrinsic WeakHashMap.<init>()V at PC {}",
                                pc
                            )),
                        }
                    }

                    // ArrayList's no-argument constructor starts with an empty,
                    // lazily-grown backing store. Managed indexed fields are used until
                    // a later runtime phase needs an array-backed implementation.
                    if target_method.is_none()
                        && target_class == "Ljava/util/ArrayList;"
                        && target_name == "<init>"
                        && target_proto == "()V"
                    {
                        match args.first() {
                            Some(Value::Object(receiver)) if *receiver != 0 => {
                                self.heap.get(*receiver).map_err(|error| format!(
                                    "Invalid receiver for ArrayList.<init>()V at PC {}: {:?}", pc, error
                                ))?;
                                self.heap.set_instance_field(*receiver, "__stride_arraylist_size", Value::Int(0))
                                    .map_err(|error| format!("ArrayList size initialization failed: {:?}", error))?;
                                pending_result = None;
                                pc += 3;
                                continue;
                            }
                            _ => return Err(format!(
                                "Invalid null receiver for intrinsic ArrayList.<init>()V at PC {}",
                                pc
                            )),
                        }
                    }

                    // java.util.HashMap's no-argument constructor initializes its
                    // default load factor and leaves the backing table lazy. This is
                    // sufficient for construction only; map operations are implemented
                    // separately and must still resolve to real bridges/runtime methods.
                    if target_method.is_none()
                        && target_class == "Ljava/util/HashMap;"
                        && target_name == "<init>"
                        && target_proto == "()V"
                    {
                        match args.first() {
                            Some(Value::Object(receiver)) if *receiver != 0 => {
                                self.heap.get(*receiver).map_err(|error| format!(
                                    "Invalid receiver for HashMap.<init>()V at PC {}: {:?}",
                                    pc, error
                                ))?;
                                self.heap.set_instance_field(*receiver, "loadFactor", Value::Float(0.75))
                                    .map_err(|error| format!("HashMap loadFactor initialization failed: {:?}", error))?;
                                self.heap.set_instance_field(*receiver, "threshold", Value::Int(0))
                                    .map_err(|error| format!("HashMap threshold initialization failed: {:?}", error))?;
                                pending_result = None;
                                pc += 3;
                                continue;
                            }
                            _ => return Err(format!(
                                "Invalid null receiver for intrinsic HashMap.<init>()V at PC {}",
                                pc
                            )),
                        }
                    }

                    // CopyOnWriteArrayList's no-argument constructor creates an empty
                    // snapshot-backed managed collection. This exact intrinsic is used by
                    // AndroidX MenuHostHelper during Activity construction.
                    if target_method.is_none()
                        && target_class == "Ljava/util/concurrent/CopyOnWriteArrayList;"
                        && target_name == "<init>"
                        && target_proto == "()V"
                    {
                        match args.first() {
                            Some(Value::Object(receiver)) if *receiver != 0 => {
                                self.heap.get(*receiver).map_err(|error| format!(
                                    "Invalid receiver for CopyOnWriteArrayList.<init>()V at PC {}: {:?}",
                                    pc, error
                                ))?;
                                self.heap.set_instance_field(
                                    *receiver,
                                    "__stride_copy_on_write_array_list_size",
                                    Value::Int(0),
                                ).map_err(|error| format!(
                                    "CopyOnWriteArrayList size initialization failed: {:?}", error
                                ))?;
                                pending_result = None;
                                pc += 3;
                                continue;
                            }
                            _ => return Err(format!(
                                "Invalid null receiver for intrinsic CopyOnWriteArrayList.<init>()V at PC {}",
                                pc
                            )),
                        }
                    }

                    // CopyOnWriteArraySet's no-argument constructor creates an empty
                    // backing set. Stride stores managed collection contents in explicit
                    // instance fields, so a zero-initialized receiver is already the correct
                    // empty state. This intrinsic covers construction only; collection
                    // operations must still be implemented with their own exact signatures.
                    if target_method.is_none()
                        && target_class == "Ljava/util/concurrent/CopyOnWriteArraySet;"
                        && target_name == "<init>"
                        && target_proto == "()V"
                    {
                        match args.first() {
                            Some(Value::Object(receiver)) if *receiver != 0 => {
                                self.heap.get(*receiver).map_err(|error| format!(
                                    "Invalid receiver for CopyOnWriteArraySet.<init>()V at PC {}: {:?}",
                                    pc, error
                                ))?;
                                self.heap.set_instance_field(
                                    *receiver,
                                    "__stride_copy_on_write_array_set_size",
                                    Value::Int(0),
                                ).map_err(|error| format!(
                                    "CopyOnWriteArraySet size initialization failed: {:?}", error
                                ))?;
                                pending_result = None;
                                pc += 3;
                                continue;
                            }
                            _ => return Err(format!(
                                "Invalid null receiver for intrinsic CopyOnWriteArraySet.<init>()V at PC {}",
                                pc
                            )),
                        }
                    }

                    // Managed CopyOnWriteArraySet subset used by AndroidX ContextAwareHelper.
                    // Elements use managed-object identity (Object.equals overrides are not
                    // dispatched here); iterators take a snapshot, matching copy-on-write
                    // traversal semantics for listener notification.
                    if target_method.is_none()
                        && target_class == "Ljava/util/concurrent/CopyOnWriteArraySet;"
                        && matches!(
                            (target_name, target_proto),
                            ("add", "(Ljava/lang/Object;)Z")
                                | ("remove", "(Ljava/lang/Object;)Z")
                                | ("contains", "(Ljava/lang/Object;)Z")
                                | ("size", "()I")
                                | ("isEmpty", "()Z")
                                | ("clear", "()V")
                                | ("iterator", "()Ljava/util/Iterator;")
                        )
                    {
                        let receiver = match args.first() {
                            Some(Value::Object(id)) if *id != 0 => *id,
                            _ => return Err(format!(
                                "Invalid null receiver for CopyOnWriteArraySet.{}{} at PC {}",
                                target_name, target_proto, pc
                            )),
                        };
                        self.heap.get(receiver).map_err(|error| format!(
                            "Invalid CopyOnWriteArraySet receiver at PC {}: {:?}", pc, error
                        ))?;
                        let size_field = "__stride_copy_on_write_array_set_size";
                        let entry_prefix = "__stride_copy_on_write_array_set_entry_";
                        let size = match self.heap.get_instance_field(receiver, size_field)
                            .map_err(|error| format!("CopyOnWriteArraySet size read failed: {:?}", error))? {
                            Value::Int(value) if value >= 0 => value as usize,
                            _ => 0,
                        };
                        let mut entries = Vec::with_capacity(size);
                        for index in 0..size {
                            let field = format!("{}{}", entry_prefix, index);
                            let value = self.heap.get_instance_field(receiver, &field)
                                .map_err(|error| format!("CopyOnWriteArraySet entry read failed: {:?}", error))?;
                            entries.push(value);
                        }
                        match target_name {
                            "size" => pending_result = Some(Value::Int(size.min(i32::MAX as usize) as i32)),
                            "isEmpty" => pending_result = Some(Value::Int(if size == 0 { 1 } else { 0 })),
                            "contains" | "add" | "remove" => {
                                let candidate = match args.get(1) {
                                    Some(Value::Object(id)) if *id != 0 => {
                                        self.heap.get(*id).map_err(|error| format!(
                                            "Invalid CopyOnWriteArraySet element at PC {}: {:?}", pc, error
                                        ))?;
                                        Value::Object(*id)
                                    }
                                    Some(Value::Object(0)) | Some(Value::Null) => Value::Null,
                                    Some(other) => return Err(format!(
                                        "Unsupported CopyOnWriteArraySet element {:?} at PC {}", other, pc
                                    )),
                                    None => return Err(format!(
                                        "Missing CopyOnWriteArraySet element for {} at PC {}", target_name, pc
                                    )),
                                };
                                let position = entries.iter().position(|value| {
                                    let normalized = if *value == Value::Object(0) { Value::Null } else { *value };
                                    normalized == candidate
                                });
                                match target_name {
                                    "contains" => pending_result = Some(Value::Int(if position.is_some() { 1 } else { 0 })),
                                    "add" => {
                                        if position.is_none() {
                                            let field = format!("{}{}", entry_prefix, size);
                                            self.heap.set_instance_field(receiver, &field, candidate)
                                                .map_err(|error| format!("CopyOnWriteArraySet add failed: {:?}", error))?;
                                            self.heap.set_instance_field(receiver, size_field, Value::Int((size + 1) as i32))
                                                .map_err(|error| format!("CopyOnWriteArraySet size update failed: {:?}", error))?;
                                        }
                                        pending_result = Some(Value::Int(if position.is_none() { 1 } else { 0 }));
                                    }
                                    "remove" => {
                                        if let Some(index) = position {
                                            for next in index + 1..size {
                                                let from = format!("{}{}", entry_prefix, next);
                                                let to = format!("{}{}", entry_prefix, next - 1);
                                                let value = self.heap.get_instance_field(receiver, &from)
                                                    .map_err(|error| format!("CopyOnWriteArraySet remove read failed: {:?}", error))?;
                                                self.heap.set_instance_field(receiver, &to, value)
                                                    .map_err(|error| format!("CopyOnWriteArraySet remove shift failed: {:?}", error))?;
                                            }
                                            self.heap.remove_instance_field(receiver, &format!("{}{}", entry_prefix, size - 1))
                                                .map_err(|error| format!("CopyOnWriteArraySet remove cleanup failed: {:?}", error))?;
                                            self.heap.set_instance_field(receiver, size_field, Value::Int((size - 1) as i32))
                                                .map_err(|error| format!("CopyOnWriteArraySet size update failed: {:?}", error))?;
                                        }
                                        pending_result = Some(Value::Int(if position.is_some() { 1 } else { 0 }));
                                    }
                                    _ => unreachable!(),
                                }
                            }
                            "clear" => {
                                for index in 0..size {
                                    self.heap.remove_instance_field(receiver, &format!("{}{}", entry_prefix, index))
                                        .map_err(|error| format!("CopyOnWriteArraySet clear failed: {:?}", error))?;
                                }
                                self.heap.set_instance_field(receiver, size_field, Value::Int(0))
                                    .map_err(|error| format!("CopyOnWriteArraySet clear size update failed: {:?}", error))?;
                                pending_result = None;
                            }
                            "iterator" => {
                                let iterator = self.heap.allocate_instance(
                                    "Ljava/util/concurrent/CopyOnWriteArraySet$StrideSnapshotIterator;"
                                ).map_err(|error| format!("CopyOnWriteArraySet iterator allocation failed: {:?}", error))?;
                                self.heap.set_instance_field(iterator, "__stride_snapshot_cursor", Value::Int(0))
                                    .map_err(|error| format!("CopyOnWriteArraySet iterator cursor init failed: {:?}", error))?;
                                self.heap.set_instance_field(iterator, "__stride_snapshot_size", Value::Int(size as i32))
                                    .map_err(|error| format!("CopyOnWriteArraySet iterator size init failed: {:?}", error))?;
                                for (index, value) in entries.iter().enumerate() {
                                    self.heap.set_instance_field(iterator, &format!("__stride_snapshot_entry_{}", index), *value)
                                        .map_err(|error| format!("CopyOnWriteArraySet iterator snapshot failed: {:?}", error))?;
                                }
                                pending_result = Some(Value::Object(iterator));
                            }
                            _ => unreachable!(),
                        }
                        pc += 3;
                        continue;
                    }

                    // Managed CopyOnWriteArrayList operations used by AndroidX lifecycle
                    // and menu-host helpers. Entries are stored as managed object references;
                    // iterators receive an immutable snapshot, matching copy-on-write traversal.
                    if target_method.is_none()
                        && target_class == "Ljava/util/concurrent/CopyOnWriteArrayList;"
                        && matches!(
                            (target_name, target_proto),
                            ("add", "(Ljava/lang/Object;)Z")
                                | ("addIfAbsent", "(Ljava/lang/Object;)Z")
                                | ("remove", "(Ljava/lang/Object;)Z")
                                | ("contains", "(Ljava/lang/Object;)Z")
                                | ("size", "()I")
                                | ("isEmpty", "()Z")
                                | ("clear", "()V")
                                | ("iterator", "()Ljava/util/Iterator;")
                        )
                    {
                        let receiver = match args.first() {
                            Some(Value::Object(id)) if *id != 0 => *id,
                            _ => return Err(format!(
                                "Invalid null receiver for CopyOnWriteArrayList.{}{} at PC {}",
                                target_name, target_proto, pc
                            )),
                        };
                        self.heap.get(receiver).map_err(|error| format!(
                            "Invalid CopyOnWriteArrayList receiver at PC {}: {:?}", pc, error
                        ))?;
                        let size_field = "__stride_copy_on_write_array_list_size";
                        let entry_prefix = "__stride_copy_on_write_array_list_entry_";
                        let size = match self.heap.get_instance_field(receiver, size_field)
                            .map_err(|error| format!("CopyOnWriteArrayList size read failed: {:?}", error))? {
                            Value::Int(value) if value >= 0 => value as usize,
                            _ => 0,
                        };
                        let mut entries = Vec::with_capacity(size);
                        for index in 0..size {
                            let value = self.heap.get_instance_field(receiver, &format!("{}{}", entry_prefix, index))
                                .map_err(|error| format!("CopyOnWriteArrayList entry read failed: {:?}", error))?;
                            entries.push(value);
                        }
                        match target_name {
                            "size" => pending_result = Some(Value::Int(size.min(i32::MAX as usize) as i32)),
                            "isEmpty" => pending_result = Some(Value::Int(if size == 0 { 1 } else { 0 })),
                            "contains" | "add" | "addIfAbsent" | "remove" => {
                                let candidate = match args.get(1) {
                                    Some(Value::Object(id)) if *id != 0 => {
                                        self.heap.get(*id).map_err(|error| format!(
                                            "Invalid CopyOnWriteArrayList element at PC {}: {:?}", pc, error
                                        ))?;
                                        Value::Object(*id)
                                    }
                                    Some(Value::Object(0)) | Some(Value::Null) => Value::Null,
                                    Some(other) => return Err(format!(
                                        "Unsupported CopyOnWriteArrayList element {:?} at PC {}", other, pc
                                    )),
                                    None => return Err(format!(
                                        "Missing CopyOnWriteArrayList element for {} at PC {}", target_name, pc
                                    )),
                                };
                                let position = entries.iter().position(|value| {
                                    let normalized = if *value == Value::Object(0) { Value::Null } else { *value };
                                    normalized == candidate
                                });
                                match target_name {
                                    "contains" => pending_result = Some(Value::Int(if position.is_some() { 1 } else { 0 })),
                                    "add" | "addIfAbsent" => {
                                        let should_add = target_name == "add" || position.is_none();
                                        if should_add {
                                            self.heap.set_instance_field(
                                                receiver, &format!("{}{}", entry_prefix, size), candidate
                                            ).map_err(|error| format!("CopyOnWriteArrayList add failed: {:?}", error))?;
                                            self.heap.set_instance_field(
                                                receiver, size_field, Value::Int((size + 1) as i32)
                                            ).map_err(|error| format!("CopyOnWriteArrayList size update failed: {:?}", error))?;
                                        }
                                        pending_result = Some(Value::Int(if should_add { 1 } else { 0 }));
                                    }
                                    "remove" => {
                                        if let Some(index) = position {
                                            for next in index + 1..size {
                                                let value = self.heap.get_instance_field(
                                                    receiver, &format!("{}{}", entry_prefix, next)
                                                ).map_err(|error| format!("CopyOnWriteArrayList remove read failed: {:?}", error))?;
                                                self.heap.set_instance_field(
                                                    receiver, &format!("{}{}", entry_prefix, next - 1), value
                                                ).map_err(|error| format!("CopyOnWriteArrayList remove shift failed: {:?}", error))?;
                                            }
                                            self.heap.remove_instance_field(
                                                receiver, &format!("{}{}", entry_prefix, size - 1)
                                            ).map_err(|error| format!("CopyOnWriteArrayList remove cleanup failed: {:?}", error))?;
                                            self.heap.set_instance_field(
                                                receiver, size_field, Value::Int((size - 1) as i32)
                                            ).map_err(|error| format!("CopyOnWriteArrayList size update failed: {:?}", error))?;
                                        }
                                        pending_result = Some(Value::Int(if position.is_some() { 1 } else { 0 }));
                                    }
                                    _ => unreachable!(),
                                }
                            }
                            "clear" => {
                                for index in 0..size {
                                    self.heap.remove_instance_field(receiver, &format!("{}{}", entry_prefix, index))
                                        .map_err(|error| format!("CopyOnWriteArrayList clear failed: {:?}", error))?;
                                }
                                self.heap.set_instance_field(receiver, size_field, Value::Int(0))
                                    .map_err(|error| format!("CopyOnWriteArrayList clear size update failed: {:?}", error))?;
                                pending_result = None;
                            }
                            "iterator" => {
                                let iterator = self.heap.allocate_instance(
                                    "Ljava/util/concurrent/CopyOnWriteArrayList$StrideSnapshotIterator;"
                                ).map_err(|error| format!("CopyOnWriteArrayList iterator allocation failed: {:?}", error))?;
                                self.heap.set_instance_field(iterator, "__stride_snapshot_cursor", Value::Int(0))
                                    .map_err(|error| format!("CopyOnWriteArrayList iterator cursor init failed: {:?}", error))?;
                                self.heap.set_instance_field(iterator, "__stride_snapshot_size", Value::Int(size as i32))
                                    .map_err(|error| format!("CopyOnWriteArrayList iterator size init failed: {:?}", error))?;
                                for (index, value) in entries.iter().enumerate() {
                                    self.heap.set_instance_field(iterator, &format!("__stride_snapshot_entry_{}", index), *value)
                                        .map_err(|error| format!("CopyOnWriteArrayList iterator snapshot failed: {:?}", error))?;
                                }
                                pending_result = Some(Value::Object(iterator));
                            }
                            _ => unreachable!(),
                        }
                        pc += 3;
                        continue;
                    }

                    // Snapshot iterator returned by the managed CopyOnWriteArraySet bridge.
                    if target_method.is_none()
                        && target_class == "Ljava/util/Iterator;"
                        && matches!(
                            (target_name, target_proto),
                            ("hasNext", "()Z") | ("next", "()Ljava/lang/Object;")
                        )
                    {
                        let iterator = match args.first() {
                            Some(Value::Object(id)) if *id != 0 => *id,
                            _ => return Err(format!("Invalid null snapshot iterator receiver at PC {}", pc)),
                        };
                        let iterator_object = self.heap.get(iterator).map_err(|error| format!(
                            "Invalid snapshot iterator at PC {}: {:?}", pc, error
                        ))?;
                        let (cursor_field, size_field, entry_prefix) = match iterator_object.class_descriptor() {
                            "Ljava/util/concurrent/CopyOnWriteArraySet$StrideSnapshotIterator;"
                            | "Ljava/util/concurrent/CopyOnWriteArrayList$StrideSnapshotIterator;" =>
                                ("__stride_snapshot_cursor", "__stride_snapshot_size", "__stride_snapshot_entry_"),
                            "Ljava/util/ArrayList$StrideIterator;" =>
                                ("__stride_arraylist_iterator_cursor", "__stride_arraylist_iterator_size", "__stride_arraylist_iterator_entry_"),
                            other => return Err(format!(
                                "Iterator receiver {} is not a supported Stride iterator at PC {}", other, pc
                            )),
                        };
                        let cursor = match self.heap.get_instance_field(iterator, cursor_field)
                            .map_err(|error| format!("Snapshot iterator cursor read failed: {:?}", error))? {
                            Value::Int(value) if value >= 0 => value as usize,
                            _ => 0,
                        };
                        let size = match self.heap.get_instance_field(iterator, size_field)
                            .map_err(|error| format!("Snapshot iterator size read failed: {:?}", error))? {
                            Value::Int(value) if value >= 0 => value as usize,
                            _ => 0,
                        };
                        if target_name == "hasNext" {
                            pending_result = Some(Value::Int(if cursor < size { 1 } else { 0 }));
                        } else if cursor >= size {
                            return Err(format!("CopyOnWriteArraySet iterator exhausted at PC {}", pc));
                        } else {
                            let value = self.heap.get_instance_field(
                                iterator, &format!("{}{}", entry_prefix, cursor)
                            ).map_err(|error| format!("Snapshot iterator element read failed: {:?}", error))?;
                            self.heap.set_instance_field(iterator, cursor_field, Value::Int((cursor + 1) as i32))
                                .map_err(|error| format!("Snapshot iterator cursor update failed: {:?}", error))?;
                            pending_result = Some(if value == Value::Object(0) { Value::Null } else { value });
                        }
                        pc += 3;
                        continue;
                    }

                    // AtomicReference state operations. The no-argument constructor
                    // leaves the managed "value" field null; the (Object) constructor,
                    // get/set/getAndSet/compareAndSet are used by AndroidX and app
                    // launch paths (e.g. Open Sudoku's launcher chain). The value
                    // lives in the managed "value" field, so every operation is real.
                    if target_method.is_none()
                        && target_class == "Ljava/util/concurrent/atomic/AtomicReference;"
                    {
                        let known = matches!(
                            (target_name, target_proto),
                            ("<init>", "()V")
                                | ("<init>", "(Ljava/lang/Object;)V")
                                | ("get", "()Ljava/lang/Object;")
                                | ("set", "(Ljava/lang/Object;)V")
                                | ("lazySet", "(Ljava/lang/Object;)V")
                                | ("getAndSet", "(Ljava/lang/Object;)Ljava/lang/Object;")
                                | ("compareAndSet", "(Ljava/lang/Object;Ljava/lang/Object;)Z")
                        );
                        if known {
                            let receiver = args.first().and_then(Value::as_object)
                                .filter(|id| *id != 0)
                                .ok_or_else(|| format!(
                                    "Invalid null receiver for intrinsic AtomicReference.{}{} at PC {}",
                                    target_name, target_proto, pc
                                ))?;
                            let current = self.heap.get_instance_field(receiver, "value")
                                .map_err(|error| format!("AtomicReference state read failed: {:?}", error))?;
                            let arg1 = args.get(1).copied().unwrap_or(Value::Null);
                            let arg2 = args.get(2).copied().unwrap_or(Value::Null);
                            let (new_value, result): (Option<Value>, Option<Value>) = match target_name {
                                "<init>" | "set" | "lazySet" => {
                                    (Some(if arg1 == Value::Object(0) { Value::Null } else { arg1 }), None)
                                }
                                "get" => (None, Some(if current == Value::Object(0) { Value::Null } else { current })),
                                "getAndSet" => {
                                    let previous = if current == Value::Object(0) { Value::Null } else { current };
                                    (Some(if arg1 == Value::Object(0) { Value::Null } else { arg1 }), Some(previous))
                                }
                                "compareAndSet" => {
                                    let expect = if arg1 == Value::Object(0) { Value::Null } else { arg1 };
                                    let same = current == expect;
                                    (if same { Some(if arg2 == Value::Object(0) { Value::Null } else { arg2 }) } else { None },
                                     Some(Value::Int(i32::from(same))))
                                }
                                _ => unreachable!("AtomicReference signature checked above"),
                            };
                            if let Some(value) = new_value {
                                self.heap.set_instance_field(receiver, "value", value)
                                    .map_err(|error| format!(
                                        "AtomicReference state write failed: {:?}", error
                                    ))?;
                            }
                            pending_result = result;
                            pc += 3;
                            continue;
                        }
                    }

                    // AtomicInteger's no-argument constructor initializes its value to 0.
                    // Managed allocations are zero-initialized, so this exact signature can
                    // safely complete without a Java method body. Other constructors/methods
                    // still require their own implementation.
                    if target_method.is_none()
                        && target_class == "Ljava/util/concurrent/atomic/AtomicInteger;"
                        && target_name == "<init>"
                        && target_proto == "()V"
                    {
                        match args.first() {
                            Some(Value::Object(receiver)) if *receiver != 0 => {
                                self.heap.get(*receiver).map_err(|error| format!(
                                    "Invalid receiver for AtomicInteger.<init>()V at PC {}: {:?}",
                                    pc, error
                                ))?;
                                self.heap.set_instance_field(*receiver, "value", Value::Int(0))
                                    .map_err(|error| format!(
                                        "AtomicInteger default value initialization failed: {:?}",
                                        error
                                    ))?;
                                pending_result = None;
                                pc += 3;
                                continue;
                            }
                            _ => return Err(format!(
                                "Invalid null receiver for intrinsic AtomicInteger.<init>()V at PC {}",
                                pc
                            )),
                        }
                    }


                    // AtomicInteger state operations. AtomicInteger.<init>(I)V (and the usual
                    // get/set/add/compareAndSet family) is used by AndroidX lifecycle code and
                    // by many games during Activity construction; the value lives in the
                    // managed "value" field so every operation is real, not stubbed.
                    if target_method.is_none() && target_class == "Ljava/util/concurrent/atomic/AtomicInteger;" {
                        let known = matches!(
                            (target_name, target_proto),
                            ("<init>", "(I)V") | ("get", "()I") | ("intValue", "()I") | ("set", "(I)V")
                                | ("lazySet", "(I)V") | ("getAndSet", "(I)I") | ("incrementAndGet", "()I")
                                | ("decrementAndGet", "()I") | ("getAndIncrement", "()I")
                                | ("getAndDecrement", "()I") | ("addAndGet", "(I)I") | ("getAndAdd", "(I)I")
                                | ("compareAndSet", "(II)Z")
                        );
                        if known {
                            let receiver = args.first().and_then(Value::as_object)
                                .filter(|id| *id != 0)
                                .ok_or_else(|| format!(
                                    "Invalid null receiver for intrinsic AtomicInteger.{}{} at PC {}",
                                    target_name, target_proto, pc
                                ))?;
                            let current = self.heap.get_instance_field(receiver, "value")
                                .map_err(|error| format!("AtomicInteger state read failed: {:?}", error))?
                                .as_int();
                            let arg1 = args.get(1).map(Value::as_int).unwrap_or(0);
                            let arg2 = args.get(2).map(Value::as_int).unwrap_or(0);
                            let (new_value, result): (Option<i32>, Option<Value>) = match target_name {
                                "<init>" | "set" | "lazySet" => (Some(arg1), None),
                                "get" | "intValue" => (None, Some(Value::Int(current))),
                                "getAndSet" => (Some(arg1), Some(Value::Int(current))),
                                "incrementAndGet" => {
                                    let n = current.wrapping_add(1);
                                    (Some(n), Some(Value::Int(n)))
                                }
                                "decrementAndGet" => {
                                    let n = current.wrapping_sub(1);
                                    (Some(n), Some(Value::Int(n)))
                                }
                                "getAndIncrement" => (Some(current.wrapping_add(1)), Some(Value::Int(current))),
                                "getAndDecrement" => (Some(current.wrapping_sub(1)), Some(Value::Int(current))),
                                "addAndGet" => {
                                    let n = current.wrapping_add(arg1);
                                    (Some(n), Some(Value::Int(n)))
                                }
                                "getAndAdd" => (Some(current.wrapping_add(arg1)), Some(Value::Int(current))),
                                _ => {
                                    // compareAndSet(expected, update)
                                    if current == arg1 {
                                        (Some(arg2), Some(Value::Int(1)))
                                    } else {
                                        (None, Some(Value::Int(0)))
                                    }
                                }
                            };
                            if let Some(value) = new_value {
                                self.heap.set_instance_field(receiver, "value", Value::Int(value))
                                    .map_err(|error| format!("AtomicInteger state write failed: {:?}", error))?;
                            }
                            pending_result = result;
                            pc += 3;
                            continue;
                        }
                    }

                    // Thread naming/priority/daemon flags are bookkeeping only: the managed
                    // runtime has no preemptive scheduler to configure. The name is stored so
                    // Thread.getName can return it.
                    if target_method.is_none() && target_class == "Ljava/lang/Thread;" {
                        let handled = match (target_name, target_proto) {
                            ("setName", "(Ljava/lang/String;)V") => Some("name"),
                            ("setPriority", "(I)V") => Some("priority"),
                            ("setDaemon", "(Z)V") => Some("daemon"),
                            _ => None,
                        };
                        if let Some(field) = handled {
                            let receiver = args.first().and_then(Value::as_object)
                                .filter(|id| *id != 0 && self.heap.contains(*id))
                                .ok_or_else(|| format!(
                                    "Thread.{} receiver is null or invalid at PC {}", target_name, pc
                                ))?;
                            let value = args.get(1).copied().unwrap_or(Value::Int(0));
                            self.heap.set_instance_field(receiver, field, value)
                                .map_err(|error| format!("Thread.{} failed: {:?}", target_name, error))?;
                            pending_result = None;
                            pc += 3;
                            continue;
                        }
                    }

                    // Empty Android Bundle instances are created by AndroidX while
                    // constructing ActivityResultRegistry. The no-arg constructor has
                    // no payload to copy; validate the managed receiver and complete it.
                    // Other Bundle constructors and methods remain unresolved until
                    // their exact state semantics are implemented.
                    if target_method.is_none()
                        && target_class == "Landroid/os/Bundle;"
                        && target_name == "<init>"
                        && target_proto == "()V"
                    {
                        match args.first() {
                            Some(Value::Object(receiver)) if *receiver != 0 => {
                                self.heap.get(*receiver).map_err(|error| format!(
                                    "Invalid receiver for Bundle.<init>()V at PC {}: {:?}",
                                    pc, error
                                ))?;
                                pending_result = None;
                                pc += 3;
                                continue;
                            }
                            _ => return Err(format!(
                                "Invalid null receiver for intrinsic Bundle.<init>()V at PC {}",
                                pc
                            )),
                        }
                    }

                    // Hashed maps and sets, including calls made through their
                    // Map, Set, Collection and Iterable interfaces.
                    if target_method.is_none() {
                        if let Some(result) = crate::deque::invoke(
                            self.heap, self.hierarchy, target_class, target_name, target_proto, &args,
                        ).map_err(|error| format!("{} at PC {}", error, pc))? {
                            pending_result = result;
                            pc += 3;
                            continue;
                        }
                        if let Some(result) = crate::collections::invoke(
                            self.heap, self.hierarchy, target_class, target_name, target_proto, &args,
                        ).map_err(|error| format!("{} at PC {}", error, pc))? {
                            pending_result = result;
                            pc += 3;
                            continue;
                        }
                    }

                    // java.util.Collections.reverse is used by 2048 to order
                    // traversal coordinates before sliding tiles. Operate on the
                    // same managed ArrayList backing fields as the ArrayList intrinsic.
                    if target_method.is_none()
                        && target_class == "Ljava/util/Collections;"
                        && target_name == "reverse"
                        && target_proto == "(Ljava/util/List;)V"
                    {
                        let list = args.first().and_then(Value::as_object)
                            .filter(|id| *id != 0)
                            .ok_or_else(|| format!("Collections.reverse received null List at PC {}", pc))?;
                        let descriptor = self.heap.get(list)
                            .map_err(|error| format!("Collections.reverse List lookup failed: {:?}", error))?
                            .class_descriptor().to_owned();
                        if descriptor != "Ljava/util/ArrayList;" {
                            return Err(format!(
                                "Collections.reverse currently requires managed ArrayList, received {} at PC {}",
                                descriptor, pc
                            ));
                        }
                        let size = match self.heap.get_instance_field(list, "__stride_arraylist_size")
                            .map_err(|error| format!("Collections.reverse size lookup failed: {:?}", error))? {
                            Value::Int(value) if value >= 0 => value as usize,
                            other => return Err(format!("Collections.reverse invalid List size {:?} at PC {}", other, pc)),
                        };
                        for left in 0..(size / 2) {
                            let right = size - 1 - left;
                            let left_field = format!("__stride_arraylist_entry_{left}");
                            let right_field = format!("__stride_arraylist_entry_{right}");
                            let left_value = self.heap.get_instance_field(list, &left_field)
                                .map_err(|error| format!("Collections.reverse read failed: {:?}", error))?;
                            let right_value = self.heap.get_instance_field(list, &right_field)
                                .map_err(|error| format!("Collections.reverse read failed: {:?}", error))?;
                            self.heap.set_instance_field(list, &left_field, right_value)
                                .map_err(|error| format!("Collections.reverse write failed: {:?}", error))?;
                            self.heap.set_instance_field(list, &right_field, left_value)
                                .map_err(|error| format!("Collections.reverse write failed: {:?}", error))?;
                        }
                        pending_result = None;
                        pc += 3;
                        continue;
                    }

                    // java.util.Collections synchronized/unmodifiable wrapper family.
                    // The runtime executes one managed thread, so the synchronized
                    // views can be the backing collection itself; androidx
                    // FragmentManagerViewModel (Collections.synchronizedMap(new
                    // HashMap())) is the notable launcher-path caller.
                    if target_method.is_none()
                        && target_class == "Ljava/util/Collections;"
                        && matches!(
                            (target_name, target_proto),
                            ("synchronizedMap", "(Ljava/util/Map;)Ljava/util/Map;")
                                | ("synchronizedList", "(Ljava/util/List;)Ljava/util/List;")
                                | ("synchronizedSet", "(Ljava/util/Set;)Ljava/util/Set;")
                                | ("synchronizedCollection", "(Ljava/util/Collection;)Ljava/util/Collection;")
                                | ("unmodifiableMap", "(Ljava/util/Map;)Ljava/util/Map;")
                                | ("unmodifiableList", "(Ljava/util/List;)Ljava/util/List;")
                                | ("unmodifiableSet", "(Ljava/util/Set;)Ljava/util/Set;")
                                | ("unmodifiableCollection", "(Ljava/util/Collection;)Ljava/util/Collection;")
                        )
                    {
                        let wrapped = *args.first().ok_or_else(|| format!(
                            "Collections.{} received no argument at PC {}",
                            target_name, pc
                        ))?;
                        pending_result = Some(if matches!(wrapped, Value::Null | Value::Object(0)) {
                            Value::Null
                        } else {
                            wrapped
                        });
                        pc += 3;
                        continue;
                    }

                    // Managed ArrayList subset used by AndroidX lifecycle state
                    // stacks. Entries are indexed by position and shifted/compacted
                    // on insertion/removal; all signatures are exact and bounds-checked.
                    if target_method.is_none()
                        && matches!(target_class, "Ljava/util/ArrayList;" | "Ljava/util/List;"
                            | "Ljava/util/Collection;" | "Ljava/lang/Iterable;")
                        && matches!(
                            (target_name, target_proto),
                            ("add", "(Ljava/lang/Object;)Z")
                                | ("add", "(ILjava/lang/Object;)V")
                                | ("get", "(I)Ljava/lang/Object;")
                                | ("set", "(ILjava/lang/Object;)Ljava/lang/Object;")
                                | ("remove", "(I)Ljava/lang/Object;")
                                | ("remove", "(Ljava/lang/Object;)Z")
                                | ("contains", "(Ljava/lang/Object;)Z")
                                | ("size", "()I")
                                | ("isEmpty", "()Z")
                                | ("clear", "()V")
                                | ("iterator", "()Ljava/util/Iterator;")
                        )
                    {
                        let receiver = match args.first() {
                            Some(Value::Object(id)) if *id != 0 => *id,
                            _ => return Err(format!("Invalid null receiver for ArrayList.{}{} at PC {}", target_name, target_proto, pc)),
                        };
                        let receiver_descriptor = self.heap.get(receiver).map_err(|error| format!(
                            "Invalid ArrayList receiver for {}{} at PC {}: {:?}", target_name, target_proto, pc, error
                        ))?.class_descriptor().to_owned();
                        if receiver_descriptor != "Ljava/util/ArrayList;" {
                            return Err(format!(
                                "List/ArrayList intrinsic received unsupported implementation {} at PC {}",
                                receiver_descriptor, pc
                            ));
                        }
                        let prefix = "__stride_arraylist_entry_";
                        let size_field = "__stride_arraylist_size";
                        let size = match self.heap.get_instance_field(receiver, size_field)
                            .map_err(|e| format!("ArrayList size read failed: {:?}", e))? {
                            Value::Int(n) if n >= 0 => n as usize,
                            _ => 0,
                        };
                        let read_at = |heap: &crate::heap::ManagedHeap, index: usize| -> Result<Value, String> {
                            heap.get_instance_field(receiver, &format!("{}{}", prefix, index))
                                .map_err(|e| format!("ArrayList entry read failed: {:?}", e))
                        };
                        let write_at = |heap: &mut crate::heap::ManagedHeap, index: usize, value: Value| -> Result<(), String> {
                            heap.set_instance_field(receiver, &format!("{}{}", prefix, index), value)
                                .map_err(|e| format!("ArrayList entry write failed: {:?}", e))
                        };
                        match (target_name, target_proto) {
                            ("add", "(Ljava/lang/Object;)Z") => {
                                let value = *args.get(1).ok_or_else(|| "Missing ArrayList.add value".to_string())?;
                                write_at(self.heap, size, value)?;
                                self.heap.set_instance_field(receiver, size_field, Value::Int((size + 1) as i32))
                                    .map_err(|e| format!("ArrayList size update failed: {:?}", e))?;
                                pending_result = Some(Value::Int(1));
                            }
                            ("add", "(ILjava/lang/Object;)V") => {
                                let index = match args.get(1) {
                                    Some(Value::Int(i)) if *i >= 0 && (*i as usize) <= size => *i as usize,
                                    Some(other) => return Err(format!("Invalid ArrayList insertion index {:?} at PC {}", other, pc)),
                                    None => return Err("Missing ArrayList insertion index".into()),
                                };
                                let value = *args.get(2).ok_or_else(|| "Missing ArrayList insertion value".to_string())?;
                                for position in (index..size).rev() {
                                    let existing = read_at(self.heap, position)?;
                                    write_at(self.heap, position + 1, existing)?;
                                }
                                write_at(self.heap, index, value)?;
                                self.heap.set_instance_field(receiver, size_field, Value::Int((size + 1) as i32))
                                    .map_err(|e| format!("ArrayList size update failed: {:?}", e))?;
                                pending_result = None;
                            }
                            ("get", "(I)Ljava/lang/Object;") => {
                                let index = match args.get(1) {
                                    Some(Value::Int(i)) if *i >= 0 && (*i as usize) < size => *i as usize,
                                    Some(other) => return Err(format!("ArrayList index out of bounds: {:?}, size={}", other, size)),
                                    None => return Err("Missing ArrayList index".into()),
                                };
                                pending_result = Some(read_at(self.heap, index)?);
                            }
                            ("set", "(ILjava/lang/Object;)Ljava/lang/Object;") => {
                                let index = match args.get(1) {
                                    Some(Value::Int(i)) if *i >= 0 && (*i as usize) < size => *i as usize,
                                    Some(other) => return Err(format!("ArrayList index out of bounds: {:?}, size={}", other, size)),
                                    None => return Err("Missing ArrayList index".into()),
                                };
                                let value = *args.get(2).ok_or_else(|| "Missing ArrayList replacement value".to_string())?;
                                let previous = read_at(self.heap, index)?;
                                write_at(self.heap, index, value)?;
                                pending_result = Some(previous);
                            }
                            ("remove", "(I)Ljava/lang/Object;") => {
                                let index = match args.get(1) {
                                    Some(Value::Int(i)) if *i >= 0 && (*i as usize) < size => *i as usize,
                                    Some(other) => return Err(format!("ArrayList index out of bounds: {:?}, size={}", other, size)),
                                    None => return Err("Missing ArrayList removal index".into()),
                                };
                                let removed = read_at(self.heap, index)?;
                                for position in index..(size - 1) {
                                    let next = read_at(self.heap, position + 1)?;
                                    write_at(self.heap, position, next)?;
                                }
                                self.heap.remove_instance_field(receiver, &format!("{}{}", prefix, size - 1))
                                    .map_err(|e| format!("ArrayList tail removal failed: {:?}", e))?;
                                self.heap.set_instance_field(receiver, size_field, Value::Int((size - 1) as i32))
                                    .map_err(|e| format!("ArrayList size update failed: {:?}", e))?;
                                pending_result = Some(removed);
                            }
                            ("remove", "(Ljava/lang/Object;)Z") | ("contains", "(Ljava/lang/Object;)Z") => {
                                let needle = *args.get(1).ok_or_else(|| "Missing ArrayList object argument".to_string())?;
                                let mut found = None;
                                for index in 0..size {
                                    let entry = read_at(self.heap, index)?;
                                    if entry == needle || crate::collections::equality_key(self.heap, entry)?
                                        == crate::collections::equality_key(self.heap, needle)? {
                                        found = Some(index);
                                        break;
                                    }
                                }
                                if target_name == "contains" {
                                    pending_result = Some(Value::Int(i32::from(found.is_some())));
                                } else if let Some(index) = found {
                                    for position in index..(size - 1) {
                                        let next = read_at(self.heap, position + 1)?;
                                        write_at(self.heap, position, next)?;
                                    }
                                    self.heap.remove_instance_field(receiver, &format!("{}{}", prefix, size - 1))
                                        .map_err(|e| format!("ArrayList tail removal failed: {:?}", e))?;
                                    self.heap.set_instance_field(receiver, size_field, Value::Int((size - 1) as i32))
                                        .map_err(|e| format!("ArrayList size update failed: {:?}", e))?;
                                    pending_result = Some(Value::Int(1));
                                } else {
                                    pending_result = Some(Value::Int(0));
                                }
                            }
                            ("iterator", "()Ljava/util/Iterator;") => {
                                let iterator = self.heap.allocate_instance("Ljava/util/ArrayList$StrideIterator;")
                                    .map_err(|error| format!("ArrayList iterator allocation failed: {:?}", error))?;
                                self.heap.set_instance_field(iterator, "__stride_arraylist_iterator_cursor", Value::Int(0))
                                    .map_err(|error| format!("ArrayList iterator cursor initialization failed: {:?}", error))?;
                                self.heap.set_instance_field(iterator, "__stride_arraylist_iterator_size", Value::Int(size as i32))
                                    .map_err(|error| format!("ArrayList iterator size initialization failed: {:?}", error))?;
                                for index in 0..size {
                                    let value = read_at(self.heap, index)?;
                                    self.heap.set_instance_field(
                                        iterator, &format!("__stride_arraylist_iterator_entry_{index}"), value,
                                    ).map_err(|error| format!("ArrayList iterator snapshot failed: {:?}", error))?;
                                }
                                pending_result = Some(Value::Object(iterator));
                            }
                            ("size", "()I") => pending_result = Some(Value::Int(size as i32)),
                            ("isEmpty", "()Z") => pending_result = Some(Value::Int(i32::from(size == 0))),
                            ("clear", "()V") => {
                                let fields = self.heap.instance_field_names(receiver)
                                    .map_err(|e| format!("ArrayList field enumeration failed: {:?}", e))?;
                                for field in fields.into_iter().filter(|name| name.starts_with(prefix)) {
                                    self.heap.remove_instance_field(receiver, &field)
                                        .map_err(|e| format!("ArrayList entry clear failed: {:?}", e))?;
                                }
                                self.heap.set_instance_field(receiver, size_field, Value::Int(0))
                                    .map_err(|e| format!("ArrayList size reset failed: {:?}", e))?;
                                pending_result = None;
                            }
                            _ => unreachable!(),
                        }
                        pc += 3;
                        continue;
                    }

                    if target_method.is_none() {
                        if let Some(handler) = native_handler {
                            if trace_calls_enabled() {
                                // Resolve java.lang.String arguments inline: the logcat-style
                                // calls the triage needs most (Log.e tag/message, dialog text)
                                // would otherwise be opaque heap ids.
                                let rendered: Vec<String> = args.iter().map(|value| match value {
                                    Value::Object(id) => match self.heap.get_string(*id) {
                                        Ok(text) => format!("String({:?})", text),
                                        Err(_) => format!("Object({})", id),
                                    },
                                    other => format!("{:?}", other),
                                }).collect();
                                eprintln!("CALL {}{}{} args=[{}]", target_class, target_name, target_proto, rendered.join(", "));
                            }
                            let mut env = self.jni.env(self.heap);
                            let bridge_result = handler(&mut env, &args)
                                .map_err(|e| format!("{}{}{} failed: {}", target_class, target_name, target_proto, e))?;
                            drop(env);
                            if target_class == "Landroid/view/MotionEvent;"
                                && matches!(target_name, "getAction" | "getActionMasked")
                                // MOVE (2) arrives dozens of times a second; logging it cost frames.
                                && !matches!(bridge_result, Some(Value::Int(2)))
                            {
                                if let Some(diagnostics) = self.diagnostics {
                                    diagnostics.record_detailed(
                                        DiagnosticSeverity::Info,
                                        "Input",
                                        "MOTION_EVENT_ACCESSOR",
                                        "Guest MotionEvent accessor returned a host-queued event value",
                                        Some(&format!(
                                            "method={}{} result={:?}",
                                            target_name, target_proto, bridge_result
                                        )),
                                        None,
                                    );
                                }
                            }
                            pending_result = bridge_result;
                            pc += 3;
                            continue;
                        }
                        // DEX→native bridge: app-declared native/abstract methods
                        // whose implementation lives in a guest .so (registered
                        // natives or JNI-mangled exports) run in the shared native
                        // process before any compatibility fallback.
                        if let Some(bridge) = self.native_bridge.as_deref_mut() {
                            match bridge.invoke(target_class, target_name, target_proto, is_static_invoke, &args, self.heap) {
                                Ok(Some(value)) => {
                                    pending_result = Some(value);
                                    pc += 3;
                                    continue;
                                }
                                Ok(None) => {}
                                Err(error) => {
                                    if let Some(diagnostics) = self.diagnostics {
                                        diagnostics.record_detailed(
                                            DiagnosticSeverity::RuntimeError, "NativeExecution", "DEX_NATIVE_BRIDGE_FAILED",
                                            "A guest native method invocation failed inside the shared native process",
                                            Some(&format!("target={}->{}{} error={}", target_class, target_name, target_proto, error)),
                                            Some("The native fault report names the failing instruction and recent native calls"),
                                        );
                                    }
                                    return Err(format!(
                                        "Guest native {}->{}{} failed: {}",
                                        target_class, target_name, target_proto, error
                                    ));
                                }
                            }
                        }
                        // Last-resort compatibility shim: an unresolved void method whose
                        // receiver inherits from an unresolvable class. Real Android never
                        // reaches this state — the method exists in the app's own DEX — so
                        // here resolution lost the declaring superclass. Two shapes exist:
                        // (a) the receiver chain reaches an Android Activity/Application/
                        // Service whose proguard-renamed support-v7 base lost a method, or
                        // (b) the receiver's chain contains the unresolved target class
                        // itself (a delegate whose base class was stripped, e.g. Simple
                        // Solitaire's `b.b` extending the removed `android.support.v7.app.g`
                        // and inheriting `g;->i()V` from it). A no-op keeps the app alive
                        // instead of crashing onCreate.
                        if native_handler.is_none()
                            && target_proto == "()V"
                        {
                            let mut compat = false;
                            let mut superclass_gap = false;
                            if let Some(receiver) = args.first().and_then(Value::as_object).filter(|id| *id != 0) {
                                if let Ok(receiver_object) = self.heap.get(receiver) {
                                    let mut owner: Option<String> =
                                        Some(receiver_object.class_descriptor().to_owned());
                                    for _ in 0..32 {
                                        let Some(current) = owner else { break };
                                        if current == "Landroid/app/Activity;"
                                            || current == "Landroid/app/Application;"
                                            || current == "Landroid/app/Service;" {
                                            compat = true;
                                            break;
                                        }
                                        if current == target_class && self.hierarchy.get_class(&current).is_none() {
                                            // The receiver's inheritance chain passes through
                                            // the very class we failed to resolve: the method
                                            // body was lost together with its declaring base.
                                            superclass_gap = true;
                                            break;
                                        }
                                        owner = self.hierarchy.get_class(&current)
                                            .and_then(|class| class.superclass_descriptor.as_deref())
                                            .map(str::to_owned)
                                            .or_else(|| crate::framework_core::framework_superclass(&current)
                                                .map(str::to_owned));
                                    }
                                }
                            }
                            if compat || superclass_gap {
                                if let Some(diagnostics) = self.diagnostics {
                                    diagnostics.record_detailed(
                                        DiagnosticSeverity::Warning,
                                        "Compatibility",
                                        "COMPAT_VOID_NOOP",
                                        if superclass_gap {
                                            "Unresolved no-arg void method inherited from a stripped superclass completed as a no-op"
                                        } else {
                                            "Unresolved no-arg void method on an Activity-derived receiver completed as a no-op"
                                        },
                                        Some(&format!(
                                            "target={}->{}{} caller={}->{}{} pc={}",
                                            target_class, target_name, target_proto,
                                            method_class, method_name, method_proto, pc
                                        )),
                                        Some("The declaring superclass was lost during resolution (typical for obfuscated support-v7 bases); guest execution continues"),
                                    );
                                }
                                pending_result = None;
                                pc += 3;
                                continue;
                            }
                            // Final compatibility fallback: an unresolved no-arg void
                            // method with no matching declaration anywhere in the
                            // receiver's chain. R8 keeps dangling `()V` references for
                            // call sites it proved unreachable on real Android (Simple
                            // Solitaire's `Landroid/support/v7/app/g;->i()V`); when the
                            // emulated path reaches one, the only honest options are a
                            // NoSuchMethodError crash or a warned no-op. Keep the app
                            // alive and record the divergence.
                            if args.first().and_then(Value::as_object).filter(|id| *id != 0).is_some() {
                                if let Some(diagnostics) = self.diagnostics {
                                    diagnostics.record_detailed(
                                        DiagnosticSeverity::Warning,
                                        "Compatibility",
                                        "COMPAT_VOID_NOOP",
                                        "Unresolved no-arg void method with no declaration in the receiver's chain completed as a no-op",
                                        Some(&format!(
                                            "target={}->{}{} caller={}->{}{} pc={}",
                                            target_class, target_name, target_proto,
                                            method_class, method_name, method_proto, pc
                                        )),
                                        Some("Typical for R8 dead-code references that real Android never executes; guest execution continues"),
                                    );
                                }
                                pending_result = None;
                                pc += 3;
                                continue;
                            }
                        }
                        if let Some(diagnostics) = self.diagnostics {
                            diagnostics.record_missing_method(target_class, target_name, target_proto);
                            diagnostics.record_detailed(
                                DiagnosticSeverity::MissingApi, "MethodResolver", "INVOKE_TARGET_UNRESOLVED",
                                "DEX method reference could not be resolved to app code or a registered framework/JNI bridge",
                                Some(&format!(
                                    "dex_method_index={} target={}->{}{} caller={}->{}{} pc={}",
                                    dex_method_index, target_class, target_name, target_proto,
                                    method_class, method_name, method_proto, pc
                                )),
                                Some("Resolve the DEX method_ids entry to a loaded class method or implement the exact framework/JNI signature"),
                            );
                        }
                        return Err(format!(
                            "Unresolved DEX method reference #{}: {}->{}{} (receiver {})",
                            dex_method_index, target_class, target_name, target_proto,
                            match args.first().and_then(Value::as_object) {
                                Some(0) | None => "null".to_owned(),
                                Some(id) => self.heap.get(id)
                                    .map(|object| object.class_descriptor().to_owned())
                                    .unwrap_or_else(|_| "invalid".to_owned()),
                            }
                        ));
                    }

                    let runtime_method_id = dispatched_method_id.expect("target method implies runtime ID");
                    let remaining = step_limit.saturating_sub(steps);
                    // A child call may append frames while unwinding an exception.
                    // Remember the caller's trace boundary so a handled exception
                    // cannot leak its frames into a later, unrelated exception.
                    let trace_depth_before_call = trace.frames.len();
                    let sub_report = self.execute_internal(runtime_method_id, &args, remaining, call_depth + 1, trace)
                        .map_err(|error| format!(
                            "Call site {}->{}{} at PC {}: {}",
                            method_class, method_name, method_proto, pc, error
                        ))?;
                    steps += sub_report.steps_executed;

                    match sub_report.stop_reason {
                        ExecutionStopReason::ReturnedValue(returned_val) => {
                            pending_result = Some(returned_val);
                        }
                        ExecutionStopReason::ReturnedVoid => {
                            pending_result = None;
                        }
                        ExecutionStopReason::UncaughtException(mut uncaught_ex) => {
                            let mut caught_pc = None;
                            for block in try_blocks.iter() {
                                if block.covers(pc) {
                                    if let Some(target) = block.find_handler(&uncaught_ex.class_descriptor, |t, s| self.hierarchy.is_assignable_from(t, s)) {
                                        caught_pc = Some(target);
                                        break;
                                    }
                                }
                            }
                            if let Some(target) = caught_pc {
                                // This exception is handled here. Discard only the
                                // frames appended by this child call; retain any
                                // frames belonging to an outer, still-unwinding call.
                                trace.frames.truncate(trace_depth_before_call);
                                pending_exception = Some(uncaught_ex.exception_object);
                                pc = target;
                                continue;
                            } else {
                                trace.push_frame(&method_class, &method_name, &method_proto, pc);
                                uncaught_ex.stack_trace = trace.clone();
                                return Ok(InterpreterReport {
                                    stop_reason: ExecutionStopReason::UncaughtException(uncaught_ex),
                                    steps_executed: steps,
                                });
                            }
                        }
                        ExecutionStopReason::StepLimitExceeded => {
                            return Ok(InterpreterReport {
                                stop_reason: ExecutionStopReason::StepLimitExceeded,
                                steps_executed: steps,
                            });
                        }
                    }
                    pc += 3;
                }
                _ => {
                    if let Some(diagnostics) = self.diagnostics {
                        diagnostics.record_detailed(
                            DiagnosticSeverity::RuntimeError, "ART", "UNSUPPORTED_DEX_OPCODE",
                            "Interpreter encountered an unsupported DEX opcode",
                            Some(&format!(
                                "opcode=0x{:02x} pc={} method={}->{}{}",
                                op, pc, method_class, method_name, method_proto
                            )),
                            Some("Check the DEX version and opcode format; add a verified implementation before retrying execution"),
                        );
                    }
                    return Err(format!("Unsupported opcode 0x{:02x} at PC {}", op, pc));
                },
            }
        }

        Ok(InterpreterReport {
            stop_reason: ExecutionStopReason::ReturnedVoid,
            steps_executed: steps,
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn anonymous_class_descriptor_uses_java_simple_name_rules() {
        assert!(class_descriptor_is_anonymous("Lpkg/Outer$1;"));
        assert!(!class_descriptor_is_anonymous("Lpkg/Outer$1Named;"));
        assert!(!class_descriptor_is_anonymous("Lpkg/Outer$Named;"));
        assert_eq!(class_descriptor_to_simple_name("Lpkg/Outer$1;"), "");
        assert_eq!(class_descriptor_to_simple_name("Lpkg/Outer$1Named;"), "Outer$1Named");
    }

    #[test]
    fn framework_static_constants_are_visible_to_reflection() {
        let field = reflected_framework_static_field("Landroid/os/Build$VERSION;", "SDK_INT")
            .expect("SDK_INT framework field");
        assert_eq!(field.0, "Landroid/os/Build$VERSION;");
        assert_eq!(field.1, "I");
        assert_eq!(field.2, 0x0019);
        assert!(field.3);
    }

    #[test]
    fn framework_enum_constants_are_stable_named_objects() {
        assert!(ArtVm::looks_like_framework_enum_constant("Landroid/graphics/Paint$Align;", "CENTER"));
        assert!(!ArtVm::looks_like_framework_enum_constant("Landroid/os/Build;", "MODEL"));
        assert!(!ArtVm::looks_like_framework_enum_constant("Lcom/app/Mode$Kind;", "A"));
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        let key = ("Landroid/graphics/Paint$Align;".to_string(), "CENTER".to_string());
        let first = vm.framework_enum_constant(&key).unwrap();
        assert_eq!(vm.read_static_field(&key), Value::Object(first), "cached for identity comparisons");
        let name = vm.heap.get_instance_field(first, "name").unwrap().as_object().unwrap();
        assert_eq!(vm.heap.get_string(name).unwrap(), "CENTER");
    }

    #[test]
    fn enum_constants_are_found_by_name_through_static_state() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::new();
        let red = heap.allocate_instance("Ltest/Color;").unwrap();
        let name = heap.allocate_string("RED").unwrap();
        heap.set_instance_field(red, "name", Value::Object(name)).unwrap();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.static_fields.insert(("Ltest/Color;".into(), "RED".into()), Value::Object(red));
        vm.static_fields.insert(("Ltest/Other;".into(), "RED".into()), Value::Object(red));
        assert_eq!(vm.find_enum_constant("Ltest/Color;", "RED"), Some(red));
        assert_eq!(vm.find_enum_constant("Ltest/Color;", "BLUE"), None);
        assert_eq!(vm.find_enum_constant("Ltest/Missing;", "RED"), None);
    }

    #[test]
    fn object_constructor_intrinsic_accepts_non_null_receiver() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(1u32, MethodCode {
            class_descriptor: "Ltest/Child;".into(),
            name: "callObjectCtor".into(),
            prototype: "()V".into(),
            // invoke-direct {v0}, method@0; return-void
            code_units: vec![0x1070, 0x0000, 0x0000, 0x000e],
            registers_size: 1, ins_size: 1, try_blocks: vec![],
        })]);
        let inventories = vec![ClassInventory {
            classes: vec![],
            method_references: vec![MethodReference {
                method_index: 0,
                class_descriptor: "Ljava/lang/Object;".into(),
                name: "<init>".into(),
                prototype: "()V".into(),
            }],
            field_references: vec![],
            strings: vec![],
            type_descriptors: vec![],
        proto_references: Vec::new(), method_handles: Vec::new(), call_sites: Vec::new(),
}];
        let method_owners = HashMap::from([(1u32, 0usize)]);
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        let shared: Vec<Arc<ClassInventory>> = inventories.iter().cloned().map(Arc::new).collect();
        vm.attach_multi_dex_metadata(&shared, &method_owners);
        let report = vm.execute_method(1, &[Value::Object(7)], 16)
            .expect("Object constructor intrinsic should accept a non-null receiver");
        assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedVoid);
    }

    #[test]
    fn object_constructor_intrinsic_rejects_null_receiver() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(1u32, MethodCode {
            class_descriptor: "Ltest/Child;".into(),
            name: "callObjectCtor".into(),
            prototype: "()V".into(),
            code_units: vec![0x1070, 0x0000, 0x0000, 0x000e],
            registers_size: 1, ins_size: 1, try_blocks: vec![],
        })]);
        let inventories = vec![ClassInventory {
            classes: vec![],
            method_references: vec![MethodReference {
                method_index: 0,
                class_descriptor: "Ljava/lang/Object;".into(),
                name: "<init>".into(),
                prototype: "()V".into(),
            }],
            field_references: vec![],
            strings: vec![],
            type_descriptors: vec![],
        proto_references: Vec::new(), method_handles: Vec::new(), call_sites: Vec::new(),
}];
        let method_owners = HashMap::from([(1u32, 0usize)]);
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        let shared: Vec<Arc<ClassInventory>> = inventories.iter().cloned().map(Arc::new).collect();
        vm.attach_multi_dex_metadata(&shared, &method_owners);
        let error = vm.execute_method(1, &[Value::Object(0)], 16)
            .expect_err("null receiver must not pass Object constructor intrinsic");
        assert!(error.contains("Invalid null receiver for intrinsic Object.<init>()V"));
    }

    #[test]
    fn bundle_no_arg_constructor_intrinsic_accepts_non_null_receiver() {
        let mut heap = ManagedHeap::default();
        let receiver = heap.allocate_instance("Landroid/os/Bundle;").unwrap();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(1u32, MethodCode {
            class_descriptor: "Ltest/Caller;".into(),
            name: "constructBundle".into(),
            prototype: "()V".into(),
            code_units: vec![0x1070, 0x0000, 0x0000, 0x000e],
            registers_size: 1, ins_size: 1, try_blocks: vec![],
        })]);
        let inventories = vec![ClassInventory {
            classes: vec![],
            method_references: vec![MethodReference {
                method_index: 0,
                class_descriptor: "Landroid/os/Bundle;".into(),
                name: "<init>".into(),
                prototype: "()V".into(),
            }],
            field_references: vec![],
            strings: vec![],
            type_descriptors: vec![],
        proto_references: Vec::new(), method_handles: Vec::new(), call_sites: Vec::new(),
}];
        let method_owners = HashMap::from([(1u32, 0usize)]);
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        let shared: Vec<Arc<ClassInventory>> = inventories.iter().cloned().map(Arc::new).collect();
        vm.attach_multi_dex_metadata(&shared, &method_owners);
        let report = vm.execute_method(1, &[Value::Object(receiver)], 16)
            .expect("Bundle no-arg constructor should execute");
        assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedVoid);
    }

    #[test]
    fn bundle_no_arg_constructor_intrinsic_rejects_null_receiver() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(1u32, MethodCode {
            class_descriptor: "Ltest/Caller;".into(),
            name: "constructBundle".into(),
            prototype: "()V".into(),
            code_units: vec![0x1070, 0x0000, 0x0000, 0x000e],
            registers_size: 1, ins_size: 1, try_blocks: vec![],
        })]);
        let inventories = vec![ClassInventory {
            classes: vec![],
            method_references: vec![MethodReference {
                method_index: 0,
                class_descriptor: "Landroid/os/Bundle;".into(),
                name: "<init>".into(),
                prototype: "()V".into(),
            }],
            field_references: vec![],
            strings: vec![],
            type_descriptors: vec![],
        proto_references: Vec::new(), method_handles: Vec::new(), call_sites: Vec::new(),
}];
        let method_owners = HashMap::from([(1u32, 0usize)]);
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        let shared: Vec<Arc<ClassInventory>> = inventories.iter().cloned().map(Arc::new).collect();
        vm.attach_multi_dex_metadata(&shared, &method_owners);
        let error = vm.execute_method(1, &[Value::Object(0)], 16)
            .expect_err("null Bundle receiver must be rejected");
        assert!(error.contains("Invalid null receiver for intrinsic Bundle.<init>()V"));
    }

    #[test]
    fn each_method_uses_its_own_dex_string_table() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([
            (1u32, MethodCode {
                class_descriptor: "Ltest/Primary;".into(),
                name: "read".into(),
                prototype: "()Ljava/lang/String;".into(),
                code_units: vec![0x001a, 0x0000, 0x0011],
                registers_size: 1, ins_size: 0, try_blocks: vec![],
            }),
            (2u32, MethodCode {
                class_descriptor: "Ltest/Secondary;".into(),
                name: "read".into(),
                prototype: "()Ljava/lang/String;".into(),
                code_units: vec![0x001a, 0x0000, 0x0011],
                registers_size: 1, ins_size: 0, try_blocks: vec![],
            }),
        ]);
        let inventories = vec![
            ClassInventory {
                classes: vec![], method_references: vec![], field_references: vec![],
                strings: vec!["primary-dex".into()], type_descriptors: vec![],
                proto_references: Vec::new(), method_handles: Vec::new(), call_sites: Vec::new(),
            },
            ClassInventory {
                classes: vec![], method_references: vec![], field_references: vec![],
                strings: vec!["secondary-dex".into()], type_descriptors: vec![],
                proto_references: Vec::new(), method_handles: Vec::new(), call_sites: Vec::new(),
            },
        ];
        let method_owners = HashMap::from([(1u32, 0usize), (2u32, 1usize)]);
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        let shared: Vec<Arc<ClassInventory>> = inventories.iter().cloned().map(Arc::new).collect();
        vm.attach_multi_dex_metadata(&shared, &method_owners);

        for (method_id, expected) in [(1u32, "primary-dex"), (2u32, "secondary-dex")] {
            let report = vm.execute_method(method_id, &[], 16).unwrap();
            let ExecutionStopReason::ReturnedValue(Value::Object(string_id)) = report.stop_reason else {
                panic!("const-string method must return a String object");
            };
            assert_eq!(vm.heap.get_string(string_id).unwrap(), expected);
        }
    }

    /// Throughput probe for the pure-integer hot loop. Run with:
    /// `cargo test --release -p stride-dex-runtime bench_integer_loop -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_integer_loop() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let iterations: u32 = 5_000_000;
        let methods = HashMap::from([(1u32, MethodCode {
            class_descriptor: "LBench;".into(), name: "loop".into(), prototype: "()I".into(),
            code_units: vec![
                0x0013, 0x0000,
                0x0114, (iterations & 0xffff) as u16, (iterations >> 16) as u16,
                0x00d8, 0x0100,
                0x1034, 0xfffe,
                0x000f,
            ],
            registers_size: 2, ins_size: 0, try_blocks: vec![],
        })]);
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        let started = std::time::Instant::now();
        let report = vm.execute_method(1, &[], usize::MAX).unwrap();
        let elapsed = started.elapsed();
        assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(iterations as i32)));
        println!("integer loop: {} steps in {:?} = {:.1} M steps/s",
            report.steps_executed, elapsed, report.steps_executed as f64 / elapsed.as_secs_f64() / 1e6);
    }

    #[test]
    fn application_static_fields_survive_interpreter_recreation() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let strings = vec!["counter".to_string()];
        let methods = HashMap::from([
            (1u32, MethodCode {
                class_descriptor: "LTest;".into(), name: "writeCounter".into(), prototype: "()V".into(),
                code_units: vec![0x7012, 0x0067, 0x0000, 0x000e],
                registers_size: 1, ins_size: 0, try_blocks: vec![],
            }),
            (2u32, MethodCode {
                class_descriptor: "LTest;".into(), name: "readCounter".into(), prototype: "()I".into(),
                code_units: vec![0x0060, 0x0000, 0x000f],
                registers_size: 1, ins_size: 0, try_blocks: vec![],
            }),
        ]);
        let mut app_static_fields = HashMap::new();

        {
            let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &strings);
            vm.attach_static_fields(&mut app_static_fields);
            let report = vm.execute_method(1, &[], 32).expect("writer method should execute");
            assert_eq!(report.steps_executed, 3);
        }

        {
            let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &strings);
            vm.attach_static_fields(&mut app_static_fields);
            let report = vm.execute_method(2, &[], 32).expect("reader method should execute");
            assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(7)));
        }
    }


    use super::*;

    #[test]
    fn invoke_kind_validation_rejects_static_instance_and_dispatch_mismatches() {
        let mut hierarchy = ClassHierarchy::new();

        let mut owner = crate::hierarchy::RuntimeClass::new(
            "Ltest/Owner;", Some("Ljava/lang/Object;"),
        );
        owner.register_method_with_flags("staticCall", "()V", 10, true, 0x0009);
        owner.register_method_with_flags("instanceCall", "()V", 11, false, 0x0001);
        owner.register_method_with_flags("privateCall", "()V", 12, true, 0x0002);
        owner.register_method_with_flags("<init>", "()V", 13, true, 0x0001);
        hierarchy.register_class(owner);

        assert!(validate_invoke_kind(&hierarchy, 0x6e, "Ltest/Owner;", "staticCall", "()V").is_err());
        assert!(validate_invoke_kind(&hierarchy, 0x71, "Ltest/Owner;", "instanceCall", "()V").is_err());
        assert!(validate_invoke_kind(&hierarchy, 0x6e, "Ltest/Owner;", "privateCall", "()V").is_err());
        assert!(validate_invoke_kind(&hierarchy, 0x70, "Ltest/Owner;", "privateCall", "()V").is_ok());
        assert!(validate_invoke_kind(&hierarchy, 0x70, "Ltest/Owner;", "<init>", "()V").is_ok());
    }

    #[test]
    fn invoke_interface_requires_interface_declaration_and_virtual_requires_class() {
        let mut hierarchy = ClassHierarchy::new();

        let mut interface = crate::hierarchy::RuntimeClass::new(
            "Ltest/Callable;", Some("Ljava/lang/Object;"),
        );
        interface.access_flags = 0x0601;
        // Non-abstract: a Java 8 default method. javac/d8 call these with
        // invoke-virtual, so the virtual form must validate against the interface.
        interface.register_method_with_flags("call", "()V", 20, false, 0x0001);
        // Abstract declaration: no default body, virtual dispatch is invalid.
        interface.register_method_with_flags("abstractCall", "()V", 22, false, 0x0401);
        hierarchy.register_class(interface);

        let mut class = crate::hierarchy::RuntimeClass::new(
            "Ltest/Worker;", Some("Ljava/lang/Object;"),
        );
        class.register_method_with_flags("call", "()V", 21, false, 0x0001);
        hierarchy.register_class(class);

        assert!(validate_invoke_kind(&hierarchy, 0x72, "Ltest/Callable;", "call", "()V").is_ok());
        assert!(validate_invoke_kind(&hierarchy, 0x6e, "Ltest/Callable;", "call", "()V").is_ok());
        assert!(validate_invoke_kind(&hierarchy, 0x6e, "Ltest/Callable;", "abstractCall", "()V").is_err());
        assert!(validate_invoke_kind(&hierarchy, 0x6e, "Ltest/Worker;", "call", "()V").is_ok());
        assert!(validate_invoke_kind(&hierarchy, 0x72, "Ltest/Worker;", "call", "()V").is_err());
    }

    #[test]
    fn art_vm_executes_wide_const_and_arithmetic() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let mut methods = HashMap::new();

        // Method 1: const-wide/16 v0, 50; const-wide/16 v2, 25; return-wide v0
        // code: [0x0016, 50, 0x0216, 25, 0x0010]
        methods.insert(
            1,
            MethodCode {
                class_descriptor: "Ltest/Math;".into(),
                name: "calc".into(),
                prototype: "()J".into(),
                code_units: vec![0x0016, 50, 0x0216, 25, 0x0010],
                registers_size: 4,
                ins_size: 0,
                try_blocks: Vec::new(),
            },
        );

        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        let report = vm.execute_method(1, &[], 20).unwrap();
        assert_eq!(
            report.stop_reason,
            ExecutionStopReason::ReturnedValue(Value::Long(50))
        );
    }

    #[test]
    fn art_vm_allocates_and_reads_array() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let mut methods = HashMap::new();
        let strings = vec!["[I".to_string()];

        // Method 2: const/4 v1, 3; new-array v0, v1, type@0; array-length v2, v0; return v2
        // code: [0x3112, 0x1023, 0, 0x0221, 0x020f]
        methods.insert(
            2,
            MethodCode {
                class_descriptor: "Ltest/ArrayTest;".into(),
                name: "testArray".into(),
                prototype: "()I".into(),
                code_units: vec![0x3112, 0x1023, 0, 0x0221, 0x020f],
                registers_size: 3,
                ins_size: 0,
                try_blocks: Vec::new(),
            },
        );

        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &strings);
        let report = vm.execute_method(2, &[], 20).unwrap();
        assert_eq!(
            report.stop_reason,
            ExecutionStopReason::ReturnedValue(Value::Int(3))
        );
    }

    #[test]
    fn art_vm_executes_packed_switch() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let mut methods = HashMap::new();

        // PC 0: const/4 v0, 2
        // PC 1: packed-switch v0, +4 -> payload at PC 5
        // PC 4: default return
        // PC 5..14: packed-switch payload (three keys: 1, 2, 3)
        // Case targets are executable instructions after the payload.
        let code = vec![
            0x2012, // PC 0: const/4 v0, 2
            0x002b, 0x0004, 0x0000, // PC 1: packed-switch v0, +4
            0x000f, // PC 4: return v0 (default)
            0x0100, // PC 5: packed-switch payload ident
            0x0003, // PC 6: size = 3
            0x0001, 0x0000, // PC 7..8: first_key = 1
            0x000e, 0x0000, // PC 9..10: key 1 -> PC 15
            0x0011, 0x0000, // PC 11..12: key 2 -> PC 18
            0x0014, 0x0000, // PC 13..14: key 3 -> PC 21
            0x0013, 111, // PC 15..16: const/16 v0, 111
            0x000f, // PC 17: return v0
            0x0013, 999, // PC 18..19: const/16 v0, 999
            0x000f, // PC 20: return v0
            0x0013, 333, // PC 21..22: const/16 v0, 333
            0x000f, // PC 23: return v0
        ];

        methods.insert(
            3,
            MethodCode {
                class_descriptor: "Ltest/Switch;".into(),
                name: "testSwitch".into(),
                prototype: "()I".into(),
                code_units: code,
                registers_size: 2,
                ins_size: 0,
                try_blocks: Vec::new(),
            },
        );

        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        let report = vm.execute_method(3, &[], 20).unwrap();
        assert_eq!(
            report.stop_reason,
            ExecutionStopReason::ReturnedValue(Value::Int(999))
        );
    }

    #[test]
    fn art_vm_executes_2addr_and_conversions() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let mut methods = HashMap::new();

        // v0 = 10, v1 = 5
        // add-int/2addr v0, v1 -> v0 = 15 (0x10b0)
        // int-to-long v2, v0 (0x0281)
        // return-wide v2 (0x0210)
        let code = vec![
            0x0013, 10, // const/16 v0, 10
            0x0113, 5,  // const/16 v1, 5
            0x10b0,     // add-int/2addr v0, v1
            0x0281,     // int-to-long v2, v0
            0x0210,     // return-wide v2
        ];

        methods.insert(
            4,
            MethodCode {
                class_descriptor: "Ltest/Math2Addr;".into(),
                name: "test2Addr".into(),
                prototype: "()J".into(),
                code_units: code,
                registers_size: 4,
                ins_size: 0,
                try_blocks: Vec::new(),
            },
        );

        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        let report = vm.execute_method(4, &[], 20).unwrap();
        assert_eq!(
            report.stop_reason,
            ExecutionStopReason::ReturnedValue(Value::Long(15))
        );
    }

    #[test]
    fn art_vm_executes_filled_new_array() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let mut methods = HashMap::new();
        let strings = vec!["[I".to_string()];

        // v0 = 42, v1 = 99
        // filled-new-array {v0, v1}, type@0 (0x2024, 0x0000, 0x0010)
        // move-result-object v2 (0x020c)
        // aget v3, v2, v1_idx(0) (0x0344, 0x0002) -> with v0 as index
        let code = vec![
            0x0013, 42, // const/16 v0, 42
            0x0113, 99, // const/16 v1, 99
            0x2024, 0x0000, 0x0010, // filled-new-array {v0, v1}, type@0
            0x020c, // move-result-object v2
            0x0012, // const/4 v0, 0 (index 0)
            0x0344, 0x0002, // aget v3, v2, v0
            0x030f, // return v3
        ];

        methods.insert(
            5,
            MethodCode {
                class_descriptor: "Ltest/FilledArray;".into(),
                name: "testFilledArray".into(),
                prototype: "()I".into(),
                code_units: code,
                registers_size: 4,
                ins_size: 0,
                try_blocks: Vec::new(),
            },
        );

        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &strings);
        let report = vm.execute_method(5, &[], 20).unwrap();
        assert_eq!(
            report.stop_reason,
            ExecutionStopReason::ReturnedValue(Value::Int(42))
        );
    }
    #[test]
    fn appcompat_lifecycle_is_skipped_and_content_view_routes_to_activity_host() {
        let mut heap = ManagedHeap::default();
        let mut jni = JniNativeRegistry::new();
        crate::view::register_core_view_methods(&mut jni);
        let activity = heap.allocate_instance("Lcom/tpcstld/twozerogame/MainActivity;").unwrap();
        let view = heap.allocate_instance("Lcom/tpcstld/twozerogame/MainView;").unwrap();
        let lifecycle = dispatch_appcompat_activity_shim(
            &mut heap, &jni, &ClassHierarchy::new(), "Landroidx/fragment/app/FragmentActivity;",
            "onCreate", "(Landroid/os/Bundle;)V",
            &[Value::Object(activity), Value::Null],
        ).unwrap();
        assert_eq!(lifecycle, Some(None));
        let content = dispatch_appcompat_activity_shim(
            &mut heap, &jni, &ClassHierarchy::new(), "Landroidx/activity/ComponentActivity;",
            "setContentView", "(Landroid/view/View;)V",
            &[Value::Object(activity), Value::Object(view)],
        ).unwrap();
        assert_eq!(content, Some(None));
        assert_eq!(
            heap.get_instance_field(activity, "mContentView").unwrap(),
            Value::Object(view),
        );
    }

    #[test]
    fn obfuscated_fragment_activity_lifecycle_is_detected_by_superclass_chain() {
        let mut hierarchy = ClassHierarchy::new();
        hierarchy.register_class(crate::hierarchy::RuntimeClass::new(
            "Landroidx/fragment/app/j;",
            Some("Landroidx/activity/ComponentActivity;"),
        ));
        hierarchy.register_class(crate::hierarchy::RuntimeClass::new(
            "Landroidx/fragment/app/SomeFragment;",
            Some("Ljava/lang/Object;"),
        ));

        assert!(is_obfuscated_fragment_activity(&hierarchy, "Landroidx/fragment/app/j;"));
        assert!(!is_obfuscated_fragment_activity(
            &hierarchy,
            "Landroidx/fragment/app/SomeFragment;",
        ));
        assert!(!is_obfuscated_fragment_activity(
            &hierarchy,
            "Landroidx/fragment/app/FragmentActivity;",
        ));

        let mut heap = ManagedHeap::default();
        let jni = JniNativeRegistry::new();
        let activity = heap.allocate_instance("Ltest/ChessActivity;").unwrap();
        let lifecycle = dispatch_appcompat_activity_shim(
            &mut heap,
            &jni,
            &hierarchy,
            "Landroidx/fragment/app/j;",
            "onCreate",
            "(Landroid/os/Bundle;)V",
            &[Value::Object(activity), Value::Null],
        ).unwrap();
        assert_eq!(lifecycle, Some(None));
    }

    #[test]
    fn android_framework_overrides_force_resources_and_signed_out_google_bridges() {
        assert!(should_force_registered_framework_bridge(
            "Landroidx/core/content/res/ResourcesCompat;", "getDrawable",
            "(Landroid/content/res/Resources;ILandroid/content/res/Resources$Theme;)Landroid/graphics/drawable/Drawable;"
        ));
        assert!(should_force_registered_framework_bridge(
            "Lcom/google/android/gms/auth/api/signin/GoogleSignIn;", "getLastSignedInAccount",
            "(Landroid/content/Context;)Lcom/google/android/gms/auth/api/signin/GoogleSignInAccount;"
        ));
        assert!(!should_force_registered_framework_bridge(
            "Landroidx/core/content/res/ResourcesCompat;", "getColor",
            "(Landroid/content/res/Resources;I)Landroid/content/res/ColorStateList;"
        ));
    }

    #[test]
    fn list_interface_add_iterator_and_next_support_2048_game_logic() {
        let mut heap = ManagedHeap::default();
        let list = heap.allocate_instance("Ljava/util/ArrayList;").unwrap();
        heap.set_instance_field(list, "__stride_arraylist_size", Value::Int(0)).unwrap();
        let first = heap.allocate_instance("Ltest/TileA;").unwrap();
        let second = heap.allocate_instance("Ltest/TileB;").unwrap();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([
            (1u32, MethodCode {
                class_descriptor: "Ltest/ListCaller;".into(),
                name: "add".into(),
                prototype: "(Ljava/util/List;Ljava/lang/Object;)V".into(),
                // invoke-interface {v0, v1}, List.add(Object); return-void.
                code_units: vec![0x2072, 0x0000, 0x0010, 0x000e],
                registers_size: 2, ins_size: 2, try_blocks: vec![],
            }),
            (2u32, MethodCode {
                class_descriptor: "Ltest/ListCaller;".into(),
                name: "iterator".into(),
                prototype: "(Ljava/util/List;)Ljava/util/Iterator;".into(),
                // invoke-interface {v0}, List.iterator; move-result-object v0; return-object v0.
                code_units: vec![0x1072, 0x0001, 0x0000, 0x000c, 0x0011],
                registers_size: 1, ins_size: 1, try_blocks: vec![],
            }),
            (3u32, MethodCode {
                class_descriptor: "Ltest/ListCaller;".into(),
                name: "hasNext".into(),
                prototype: "(Ljava/util/Iterator;)Z".into(),
                code_units: vec![0x1072, 0x0002, 0x0000, 0x000a, 0x000f],
                registers_size: 1, ins_size: 1, try_blocks: vec![],
            }),
            (4u32, MethodCode {
                class_descriptor: "Ltest/ListCaller;".into(),
                name: "next".into(),
                prototype: "(Ljava/util/Iterator;)Ljava/lang/Object;".into(),
                code_units: vec![0x1072, 0x0003, 0x0000, 0x000c, 0x0011],
                registers_size: 1, ins_size: 1, try_blocks: vec![],
            }),
        ]);
        let references = vec![
            MethodReference { method_index: 0, class_descriptor: "Ljava/util/List;".into(), name: "add".into(), prototype: "(Ljava/lang/Object;)Z".into() },
            MethodReference { method_index: 1, class_descriptor: "Ljava/util/List;".into(), name: "iterator".into(), prototype: "()Ljava/util/Iterator;".into() },
            MethodReference { method_index: 2, class_descriptor: "Ljava/util/Iterator;".into(), name: "hasNext".into(), prototype: "()Z".into() },
            MethodReference { method_index: 3, class_descriptor: "Ljava/util/Iterator;".into(), name: "next".into(), prototype: "()Ljava/lang/Object;".into() },
        ];
        let lookup = HashMap::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_method_resolver(&references, &lookup);
        vm.execute_method(1, &[Value::Object(list), Value::Object(first)], 16).unwrap();
        vm.execute_method(1, &[Value::Object(list), Value::Object(second)], 16).unwrap();
        let iterator_report = vm.execute_method(2, &[Value::Object(list)], 16).unwrap();
        let iterator = match iterator_report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => id,
            other => panic!("Expected List.iterator object, got {:?}", other),
        };
        assert_eq!(vm.execute_method(3, &[Value::Object(iterator)], 16).unwrap().stop_reason,
            ExecutionStopReason::ReturnedValue(Value::Int(1)));
        assert_eq!(vm.execute_method(4, &[Value::Object(iterator)], 16).unwrap().stop_reason,
            ExecutionStopReason::ReturnedValue(Value::Object(first)));
        assert_eq!(vm.execute_method(4, &[Value::Object(iterator)], 16).unwrap().stop_reason,
            ExecutionStopReason::ReturnedValue(Value::Object(second)));
        assert_eq!(vm.execute_method(3, &[Value::Object(iterator)], 16).unwrap().stop_reason,
            ExecutionStopReason::ReturnedValue(Value::Int(0)));
    }

    #[test]
    fn collections_reverse_reorders_managed_arraylist_for_game_traversal() {
        let mut heap = ManagedHeap::default();
        let list = heap.allocate_instance("Ljava/util/ArrayList;").unwrap();
        heap.set_instance_field(list, "__stride_arraylist_size", Value::Int(4)).unwrap();
        for (index, value) in [3, 5, 7, 9].into_iter().enumerate() {
            heap.set_instance_field(list, &format!("__stride_arraylist_entry_{index}"), Value::Int(value)).unwrap();
        }
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/TraversalCaller;".into(),
                name: "reverse".into(),
                prototype: "(Ljava/util/List;)V".into(),
                // invoke-static {v0}, Collections.reverse(List); return-void.
                code_units: vec![0x1071, 0x0000, 0x0000, 0x000e],
                registers_size: 1,
                ins_size: 1,
                try_blocks: vec![],
            },
        )]);
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "Ljava/util/Collections;".into(),
            name: "reverse".into(),
            prototype: "(Ljava/util/List;)V".into(),
        }];
        let lookup = HashMap::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_method_resolver(&references, &lookup);
        let report = vm.execute_method(1, &[Value::Object(list)], 16)
            .expect("Collections.reverse should execute");
        assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedVoid);
        assert_eq!(vm.heap.get_instance_field(list, "__stride_arraylist_entry_0").unwrap(), Value::Int(9));
        assert_eq!(vm.heap.get_instance_field(list, "__stride_arraylist_entry_1").unwrap(), Value::Int(7));
        assert_eq!(vm.heap.get_instance_field(list, "__stride_arraylist_entry_2").unwrap(), Value::Int(5));
        assert_eq!(vm.heap.get_instance_field(list, "__stride_arraylist_entry_3").unwrap(), Value::Int(3));
    }

    #[test]
    fn array_clone_intrinsic_returns_independent_array_with_same_contents() {
        let mut heap = ManagedHeap::default();
        let source = heap.allocate_array("[I", 3).unwrap();
        heap.set_array_element(source, 0, Value::Int(7)).unwrap();
        heap.set_array_element(source, 1, Value::Int(11)).unwrap();
        heap.set_array_element(source, 2, Value::Int(19)).unwrap();

        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/ArrayCloneCaller;".into(),
                name: "copy".into(),
                prototype: "([I)Ljava/lang/Object;".into(),
                // invoke-virtual {v1}, [I.clone(); move-result-object v0; return-object v0.
                code_units: vec![0x106e, 0x0000, 0x0001, 0x000c, 0x0011],
                registers_size: 2,
                ins_size: 1,
                try_blocks: vec![],
            },
        )]);
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "[I".into(),
            name: "clone".into(),
            prototype: "()Ljava/lang/Object;".into(),
        }];
        let lookup = HashMap::new();
        let types = Vec::new();
        let fields = Vec::new();

        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);
        let report = vm.execute_method(1, &[Value::Object(source)], 32)
            .expect("array clone should execute");
        let clone = match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => id,
            ExecutionStopReason::ReturnedValue(other) => {
                panic!("array clone should return an object, got {:?}", other)
            }
            other => panic!("expected cloned array result, got {:?}", other),
        };
        assert_ne!(clone, source, "clone must allocate an independent array");
        assert_eq!(vm.heap.get(clone).unwrap().class_descriptor(), "[I");
        assert_eq!(vm.heap.array_length(clone).unwrap(), 3);
        assert_eq!(vm.heap.get_array_element(clone, 0).unwrap(), Value::Int(7));
        assert_eq!(vm.heap.get_array_element(clone, 1).unwrap(), Value::Int(11));
        assert_eq!(vm.heap.get_array_element(clone, 2).unwrap(), Value::Int(19));
        vm.heap.set_array_element(source, 0, Value::Int(99)).unwrap();
        assert_eq!(vm.heap.get_array_element(clone, 0).unwrap(), Value::Int(7));
    }

    #[test]
    fn invoke_virtual_dispatches_to_the_receivers_most_specific_override() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();

        let mut base = crate::hierarchy::RuntimeClass::new(
            "Ltest/Base;", Some("Ljava/lang/Object;"),
        );
        base.register_method("value", "()I", 2, false);
        hierarchy.register_class(base);

        let mut child = crate::hierarchy::RuntimeClass::new(
            "Ltest/Child;", Some("Ltest/Base;"),
        );
        child.register_method("value", "()I", 3, false);
        hierarchy.register_class(child);

        let methods = HashMap::from([
            (1u32, MethodCode {
                class_descriptor: "Ltest/Caller;".into(),
                name: "run".into(),
                prototype: "()I".into(),
                // new Child; invoke-virtual Base.value(); move-result; return
                code_units: vec![0x0022, 0x0000, 0x106e, 0x0000, 0x0000, 0x010a, 0x010f],
                registers_size: 2,
                ins_size: 0,
                try_blocks: vec![],
            }),
            (2u32, MethodCode {
                class_descriptor: "Ltest/Base;".into(),
                name: "value".into(),
                prototype: "()I".into(),
                code_units: vec![0x1012, 0x000f], // return 1
                registers_size: 1,
                ins_size: 0,
                try_blocks: vec![],
            }),
            (3u32, MethodCode {
                class_descriptor: "Ltest/Child;".into(),
                name: "value".into(),
                prototype: "()I".into(),
                code_units: vec![0x2012, 0x000f], // return 2
                registers_size: 1,
                ins_size: 0,
                try_blocks: vec![],
            }),
        ]);
        let types = vec!["Ltest/Child;".to_string()];
        let fields = Vec::new();
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "Ltest/Base;".into(),
            name: "value".into(),
            prototype: "()I".into(),
        }];
        let lookup = HashMap::from([
            (("Ltest/Base;".into(), "value".into(), "()I".into()), 2u32),
            (("Ltest/Child;".into(), "value".into(), "()I".into()), 3u32),
        ]);

        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);
        let report = vm.execute_method(1, &[], 32).expect("caller method should execute");
        assert_eq!(
            report.stop_reason,
            ExecutionStopReason::ReturnedValue(Value::Int(2)),
            "invoke-virtual must call Child.value(), not Base.value()",
        );
    }

    /// Throughput probe for virtual calls into small app methods. Run with:
    /// `cargo test --release -p stride-dex-runtime bench_virtual_call_loop -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_virtual_call_loop() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let mut base = crate::hierarchy::RuntimeClass::new("Ltest/Base;", Some("Ljava/lang/Object;"));
        base.register_method("value", "()I", 2, false);
        hierarchy.register_class(base);
        let mut child = crate::hierarchy::RuntimeClass::new("Ltest/Child;", Some("Ltest/Base;"));
        child.register_method("value", "()I", 3, false);
        hierarchy.register_class(child);
        let iterations: u32 = 1_000_000;
        let methods = HashMap::from([
            (1u32, MethodCode {
                class_descriptor: "Ltest/Caller;".into(), name: "run".into(), prototype: "()I".into(),
                code_units: vec![
                    0x0022, 0x0000, 0x0213, 0x0000,
                    0x0314, (iterations & 0xffff) as u16, (iterations >> 16) as u16,
                    0x106e, 0x0000, 0x0000, 0x010a,
                    0x02d8, 0x0102, 0x3234, 0xfffa, 0x020f,
                ],
                registers_size: 4, ins_size: 0, try_blocks: vec![],
            }),
            (2u32, MethodCode {
                class_descriptor: "Ltest/Base;".into(), name: "value".into(), prototype: "()I".into(),
                code_units: vec![0x1012, 0x000f], registers_size: 1, ins_size: 0, try_blocks: vec![],
            }),
            (3u32, MethodCode {
                class_descriptor: "Ltest/Child;".into(), name: "value".into(), prototype: "()I".into(),
                code_units: vec![0x2012, 0x000f], registers_size: 1, ins_size: 0, try_blocks: vec![],
            }),
        ]);
        let types = vec!["Ltest/Child;".to_string()];
        let fields = Vec::new();
        let references = vec![MethodReference {
            method_index: 0, class_descriptor: "Ltest/Base;".into(), name: "value".into(), prototype: "()I".into(),
        }];
        let lookup = HashMap::from([
            (("Ltest/Base;".into(), "value".into(), "()I".into()), 2u32),
            (("Ltest/Child;".into(), "value".into(), "()I".into()), 3u32),
        ]);
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);
        let started = std::time::Instant::now();
        let report = vm.execute_method(1, &[], usize::MAX).unwrap();
        let elapsed = started.elapsed();
        assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(iterations as i32)));
        println!("virtual calls: {} calls in {:?} = {:.0} ns/call",
            iterations, elapsed, elapsed.as_nanos() as f64 / iterations as f64);
    }

    #[test]
    fn cached_virtual_dispatch_still_follows_each_receivers_class() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let mut base = crate::hierarchy::RuntimeClass::new("Ltest/Base;", Some("Ljava/lang/Object;"));
        base.register_method("value", "()I", 2, false);
        hierarchy.register_class(base);
        let mut child = crate::hierarchy::RuntimeClass::new("Ltest/Child;", Some("Ltest/Base;"));
        child.register_method("value", "()I", 3, false);
        hierarchy.register_class(child);
        let base_object = heap.allocate_instance("Ltest/Base;").unwrap();
        let child_object = heap.allocate_instance("Ltest/Child;").unwrap();
        let methods = HashMap::from([
            (1u32, MethodCode {
                class_descriptor: "Ltest/Caller;".into(), name: "call".into(), prototype: "(Ltest/Base;)I".into(),
                // invoke-virtual {p0}, Base.value(); move-result v0; return v0
                code_units: vec![0x106e, 0x0000, 0x0001, 0x000a, 0x000f],
                registers_size: 2, ins_size: 1, try_blocks: vec![],
            }),
            (2u32, MethodCode {
                class_descriptor: "Ltest/Base;".into(), name: "value".into(), prototype: "()I".into(),
                code_units: vec![0x1012, 0x000f], registers_size: 1, ins_size: 1, try_blocks: vec![],
            }),
            (3u32, MethodCode {
                class_descriptor: "Ltest/Child;".into(), name: "value".into(), prototype: "()I".into(),
                code_units: vec![0x2012, 0x000f], registers_size: 1, ins_size: 1, try_blocks: vec![],
            }),
        ]);
        let types = Vec::<String>::new();
        let fields = Vec::new();
        let references = vec![MethodReference {
            method_index: 0, class_descriptor: "Ltest/Base;".into(), name: "value".into(), prototype: "()I".into(),
        }];
        let lookup = HashMap::from([
            (("Ltest/Base;".into(), "value".into(), "()I".into()), 2u32),
            (("Ltest/Child;".into(), "value".into(), "()I".into()), 3u32),
        ]);
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);
        // The same call site runs repeatedly with alternating receivers; the cache must never
        // pin the first receiver's implementation.
        for (receiver, expected) in [(base_object, 1), (child_object, 2), (base_object, 1), (child_object, 2)] {
            let report = vm.execute_method(1, &[Value::Object(receiver)], 32).unwrap();
            assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(expected)));
        }
    }

    /// Throughput probe for instance field read/write. Run with:
    /// `cargo test --release -p stride-dex-runtime bench_field_loop -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_field_loop() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let object = heap.allocate_instance("Ltest/Base;").unwrap();
        let iterations: u32 = 2_000_000;
        let methods = HashMap::from([(1u32, MethodCode {
            class_descriptor: "Ltest/Caller;".into(), name: "run".into(), prototype: "(Ltest/Base;)I".into(),
            code_units: vec![
                0x0013, 0x0000,
                0x0114, (iterations & 0xffff) as u16, (iterations >> 16) as u16,
                0x3252, 0x0000, 0x02d8, 0x0102, 0x3259, 0x0000,
                0x00d8, 0x0100, 0x1034, 0xfff8, 0x020f,
            ],
            registers_size: 4, ins_size: 1, try_blocks: vec![],
        })]);
        let types = Vec::<String>::new();
        let fields = vec![FieldReference {
            field_index: 0, class_descriptor: "Ltest/Base;".into(), name: "counter".into(), field_type: "I".into(),
        }];
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        let started = std::time::Instant::now();
        let report = vm.execute_method(1, &[Value::Object(object)], usize::MAX).unwrap();
        let elapsed = started.elapsed();
        assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(iterations as i32)));
        println!("field loop: {} iterations (1 iget + 1 iput each) in {:?} = {:.0} ns/iteration",
            iterations, elapsed, elapsed.as_nanos() as f64 / iterations as f64);
    }

    /// Throughput probe for object allocation. Run with:
    /// `cargo test --release -p stride-dex-runtime bench_new_instance_loop -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_new_instance_loop() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let iterations: u32 = 200_000;
        let methods = HashMap::from([(1u32, MethodCode {
            class_descriptor: "Ltest/Caller;".into(), name: "run".into(), prototype: "()I".into(),
            code_units: vec![
                0x0013, 0x0000,
                0x0114, (iterations & 0xffff) as u16, (iterations >> 16) as u16,
                0x0222, 0x0000, 0x00d8, 0x0100, 0x1034, 0xfffd, 0x000f,
            ],
            registers_size: 3, ins_size: 0, try_blocks: vec![],
        })]);
        let types = vec!["Ltest/Base;".to_string()];
        let fields = Vec::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        let started = std::time::Instant::now();
        let report = vm.execute_method(1, &[], usize::MAX).unwrap();
        let elapsed = started.elapsed();
        assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(iterations as i32)));
        println!("new-instance loop: {} allocations in {:?} = {:.0} ns/iteration",
            iterations, elapsed, elapsed.as_nanos() as f64 / iterations as f64);
    }

    #[test]
    fn caught_child_exception_frames_do_not_leak_into_later_uncaught_trace() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut child = crate::hierarchy::RuntimeClass::new(
            "Ltest/Child;", Some("Ljava/lang/Object;"),
        );
        child.register_method_with_flags("fail", "()V", 2, true, 0x0009);
        hierarchy.register_class(child);
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([
            (1u32, MethodCode {
                class_descriptor: "Ltest/Caller;".into(),
                name: "run".into(),
                prototype: "()V".into(),
                // invoke-static Child.fail(); catch it; then throw a new exception.
                code_units: vec![
                    0x0071, 0x0000, 0x0000,
                    0x0022, 0x0000, 0x0027,
                    0x010d,
                    0x0022, 0x0000, 0x0027,
                ],
                registers_size: 2,
                ins_size: 0,
                try_blocks: vec![TryBlock {
                    start_pc: 0,
                    end_pc: 3,
                    handlers: vec![crate::exceptions::CatchHandler {
                        catch_type: None,
                        target_pc: 6,
                    }],
                }],
            }),
            (2u32, MethodCode {
                class_descriptor: "Ltest/Child;".into(),
                name: "fail".into(),
                prototype: "()V".into(),
                code_units: vec![0x0022, 0x0001, 0x0027],
                registers_size: 1,
                ins_size: 0,
                try_blocks: vec![],
            }),
        ]);
        let types = vec!["Ltest/SecondException;".to_string(), "Ltest/FirstException;".to_string()];
        let fields = Vec::new();
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "Ltest/Child;".into(),
            name: "fail".into(),
            prototype: "()V".into(),
        }];
        let lookup = HashMap::from([
            (("Ltest/Child;".into(), "fail".into(), "()V".into()), 2u32),
        ]);
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);

        let report = vm.execute_method(1, &[], 32).expect("caller should finish exception flow");
        let exception = match report.stop_reason {
            ExecutionStopReason::UncaughtException(exception) => exception,
            other => panic!("expected second exception to escape, got {:?}", other),
        };
        assert_eq!(exception.class_descriptor, "Ltest/SecondException;");
        assert_eq!(exception.stack_trace.frames.len(), 1);
        assert_eq!(exception.stack_trace.frames[0].class_descriptor, "Ltest/Caller;");
        assert_eq!(exception.stack_trace.frames[0].method_name, "run");
        assert_eq!(exception.stack_trace.frames[0].code_unit_offset, 9);
    }

    #[test]
    fn move_result_preserves_motion_event_float_coordinates() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let event = heap.allocate_instance("Landroid/view/MotionEvent;").unwrap();
        heap.set_instance_field(event, "x", Value::Float(318.75)).unwrap();
        heap.set_instance_field(event, "y", Value::Float(1287.5)).unwrap();

        let methods = HashMap::from([
            (1u32, MethodCode {
                class_descriptor: "Ltest/Touch;".into(),
                name: "readXAsInt".into(),
                prototype: "(Landroid/view/MotionEvent;)I".into(),
                // invoke-virtual {v1}, MotionEvent.getX()F; move-result v0;
                // float-to-int v0, v0; return v0
                code_units: vec![0x106e, 0x0000, 0x0001, 0x000a, 0x0087, 0x000f],
                registers_size: 2,
                ins_size: 1,
                try_blocks: vec![],
            }),
            (2u32, MethodCode {
                class_descriptor: "Ltest/Touch;".into(),
                name: "readYAsInt".into(),
                prototype: "(Landroid/view/MotionEvent;)I".into(),
                // Same DEX sequence for MotionEvent.getY()F.
                code_units: vec![0x106e, 0x0001, 0x0001, 0x000a, 0x0087, 0x000f],
                registers_size: 2,
                ins_size: 1,
                try_blocks: vec![],
            }),
        ]);
        let references = vec![
            MethodReference {
                method_index: 0,
                class_descriptor: "Landroid/view/MotionEvent;".into(),
                name: "getX".into(),
                prototype: "()F".into(),
            },
            MethodReference {
                method_index: 1,
                class_descriptor: "Landroid/view/MotionEvent;".into(),
                name: "getY".into(),
                prototype: "()F".into(),
            },
        ];
        let lookup = HashMap::new();
        let types = Vec::new();
        let fields = Vec::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);

        let x_report = vm.execute_method(1, &[Value::Object(event)], 32)
            .expect("MotionEvent.getX float result should execute");
        assert_eq!(x_report.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(318)));
        let y_report = vm.execute_method(2, &[Value::Object(event)], 32)
            .expect("MotionEvent.getY float result should execute");
        assert_eq!(y_report.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(1287)));
    }

    #[test]
    fn move_result_wide_preserves_double_values() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        jni.register("Ltest/Native;", "readDouble", "()D", |_env, _args| {
            Ok(Some(Value::Double(42.75)))
        });
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/Caller;".into(),
                name: "read".into(),
                prototype: "()I".into(),
                // invoke-static {}, Native.readDouble()D; move-result-wide v0;
                // double-to-int v0, v0; return v0
                code_units: vec![0x0071, 0x0000, 0x0000, 0x000b, 0x008a, 0x000f],
                registers_size: 2,
                ins_size: 0,
                try_blocks: vec![],
            },
        )]);
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "Ltest/Native;".into(),
            name: "readDouble".into(),
            prototype: "()D".into(),
        }];
        let lookup = HashMap::new();
        let types = Vec::new();
        let fields = Vec::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);

        let report = vm.execute_method(1, &[], 32)
            .expect("wide double result should execute");
        assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(42)));
    }

    #[test]
    fn records_missing_method_ids_in_attached_session_diagnostics() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::new();
        let diagnostics = RuntimeDiagnostics::new();
        let mut vm = ArtVm::new(
            &mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[],
        );
        vm.attach_diagnostics(&diagnostics);

        assert!(vm.execute_method(77, &[], 10).is_err());
        let report = diagnostics.export_text();
        assert!(report.contains("METHOD_ID_NOT_FOUND"), "{report}");
        assert!(report.contains("INTERPRETER_EXECUTION_FAILED"), "{report}");
    }

    #[test]
    fn resolves_new_instance_type_index_through_type_ids() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/Factory;".into(),
                name: "create".into(),
                prototype: "()Ljava/lang/Object;".into(),
                code_units: vec![0x0022, 0x0000, 0x0011],
                registers_size: 1,
                ins_size: 0,
                try_blocks: vec![],
            },
        )]);
        let types = vec!["Ltest/Allocated;".to_string()];
        let fields = Vec::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        let report = vm.execute_method(1, &[], 16).expect("new-instance should execute");
        let object_id = match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(object_id)) => object_id,
            other => panic!("new-instance returned an unexpected result: {:?}", other),
        };
        assert_eq!(heap.get(object_id).unwrap().class_descriptor(), "Ltest/Allocated;");
    }

    #[test]
    fn static_field_narrow_opcodes_apply_dalvik_sign_and_zero_extension() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([
            (1u32, MethodCode {
                class_descriptor: "Ltest/NarrowFields;".into(),
                name: "byteRoundTrip".into(),
                prototype: "()I".into(),
                // const/4 v0, -1; sput-byte v0, field@0; sget-byte v1, field@0; return v1
                code_units: vec![0xf012, 0x006b, 0x0000, 0x0164, 0x0000, 0x010f],
                registers_size: 2, ins_size: 0, try_blocks: vec![],
            }),
            (2u32, MethodCode {
                class_descriptor: "Ltest/NarrowFields;".into(),
                name: "charRoundTrip".into(),
                prototype: "()I".into(),
                // const/4 v0, -1; sput-char v0, field@1; sget-char v1, field@1; return v1
                code_units: vec![0xf012, 0x006c, 0x0001, 0x0165, 0x0001, 0x010f],
                registers_size: 2, ins_size: 0, try_blocks: vec![],
            }),
            (3u32, MethodCode {
                class_descriptor: "Ltest/NarrowFields;".into(),
                name: "shortRoundTrip".into(),
                prototype: "()I".into(),
                // const/4 v0, -1; sput-short v0, field@2; sget-short v1, field@2; return v1
                code_units: vec![0xf012, 0x006d, 0x0002, 0x0166, 0x0002, 0x010f],
                registers_size: 2, ins_size: 0, try_blocks: vec![],
            }),
            (4u32, MethodCode {
                class_descriptor: "Ltest/NarrowFields;".into(),
                name: "booleanRoundTrip".into(),
                prototype: "()I".into(),
                // const/4 v0, -1; sput-boolean v0, field@3; sget-boolean v1, field@3; return v1
                code_units: vec![0xf012, 0x006a, 0x0003, 0x0163, 0x0003, 0x010f],
                registers_size: 2, ins_size: 0, try_blocks: vec![],
            }),
        ]);
        let types = Vec::new();
        let fields = vec![
            FieldReference { field_index: 0, class_descriptor: "Ltest/NarrowFields;".into(), name: "byteValue".into(), field_type: "B".into() },
            FieldReference { field_index: 1, class_descriptor: "Ltest/NarrowFields;".into(), name: "charValue".into(), field_type: "C".into() },
            FieldReference { field_index: 2, class_descriptor: "Ltest/NarrowFields;".into(), name: "shortValue".into(), field_type: "S".into() },
            FieldReference { field_index: 3, class_descriptor: "Ltest/NarrowFields;".into(), name: "booleanValue".into(), field_type: "Z".into() },
        ];
        let mut static_fields = HashMap::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_static_fields(&mut static_fields);

        assert_eq!(vm.execute_method(1, &[], 32).unwrap().stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(-1)));
        assert_eq!(vm.execute_method(2, &[], 32).unwrap().stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(65535)));
        assert_eq!(vm.execute_method(3, &[], 32).unwrap().stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(-1)));
        assert_eq!(vm.execute_method(4, &[], 32).unwrap().stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(1)));
    }

    #[test]
    fn static_field_operands_resolve_owner_and_name_from_field_ids() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/Caller;".into(),
                name: "write".into(),
                prototype: "()V".into(),
                code_units: vec![0x7012, 0x0067, 0x0000, 0x000e],
                registers_size: 1,
                ins_size: 0,
                try_blocks: vec![],
            },
        )]);
        let types = Vec::new();
        let fields = vec![FieldReference {
            field_index: 0,
            class_descriptor: "Ltest/Owner;".into(),
            name: "score".into(),
            field_type: "I".into(),
        }];
        let mut static_fields = HashMap::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_static_fields(&mut static_fields);
        let report = vm.execute_method(1, &[], 16).expect("sput should execute");
        assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedVoid);
        drop(vm);
        assert_eq!(static_fields.get(&("Ltest/Owner;".into(), "score".into())), Some(&Value::Int(7)));
    }


    #[test]
    fn atomic_reference_no_arg_constructor_intrinsic_accepts_valid_receiver() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let receiver = heap.allocate_instance("Ljava/util/concurrent/atomic/AtomicReference;").unwrap();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/AtomicReferenceCaller;".into(),
                name: "construct".into(),
                prototype: "(Ljava/util/concurrent/atomic/AtomicReference;)V".into(),
                // invoke-direct {v0}, AtomicReference.<init>()V; return-void.
                code_units: vec![0x1070, 0x0000, 0x0000, 0x000e],
                registers_size: 1,
                ins_size: 1,
                try_blocks: vec![],
            },
        )]);
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "Ljava/util/concurrent/atomic/AtomicReference;".into(),
            name: "<init>".into(),
            prototype: "()V".into(),
        }];
        let lookup = HashMap::new();
        let types = Vec::new();
        let fields = Vec::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);

        let report = vm.execute_method(1, &[Value::Object(receiver)], 16)
            .expect("AtomicReference no-arg constructor should execute");
        assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedVoid);
    }

    #[test]
    fn atomic_reference_no_arg_constructor_intrinsic_rejects_null_receiver() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/AtomicReferenceCaller;".into(),
                name: "construct".into(),
                prototype: "()V".into(),
                // invoke-direct {v0}, AtomicReference.<init>()V; return-void.
                code_units: vec![0x1070, 0x0000, 0x0000, 0x000e],
                registers_size: 1,
                ins_size: 0,
                try_blocks: vec![],
            },
        )]);
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "Ljava/util/concurrent/atomic/AtomicReference;".into(),
            name: "<init>".into(),
            prototype: "()V".into(),
        }];
        let lookup = HashMap::new();
        let types = Vec::new();
        let fields = Vec::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);

        let error = vm.execute_method(1, &[], 16).expect_err("null constructor receiver must fail");
        assert!(error.contains("Invalid null receiver for intrinsic AtomicReference.<init>()V"));
    }

    #[test]
    fn atomic_integer_int_constructor_and_add_and_get_intrinsics() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let receiver = heap.allocate_instance("Ljava/util/concurrent/atomic/AtomicInteger;").unwrap();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/AtomicIntegerCaller;".into(),
                name: "construct".into(),
                prototype: "(Ljava/util/concurrent/atomic/AtomicInteger;I)I".into(),
                // invoke-direct {v0,v1}, <init>(I)V; invoke-virtual {v0,v1}, addAndGet(I)I;
                // move-result v1; return v1.
                code_units: vec![0x2070, 0x0000, 0x0010, 0x206e, 0x0001, 0x0010, 0x010a, 0x010f],
                registers_size: 2,
                ins_size: 2,
                try_blocks: vec![],
            },
        )]);
        let references = vec![
            MethodReference {
                method_index: 0,
                class_descriptor: "Ljava/util/concurrent/atomic/AtomicInteger;".into(),
                name: "<init>".into(),
                prototype: "(I)V".into(),
            },
            MethodReference {
                method_index: 1,
                class_descriptor: "Ljava/util/concurrent/atomic/AtomicInteger;".into(),
                name: "addAndGet".into(),
                prototype: "(I)I".into(),
            },
        ];
        let lookup = HashMap::new();
        let types = Vec::new();
        let fields = Vec::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);
        vm.execute_method(1, &[Value::Object(receiver), Value::Int(5)], 32)
            .expect("AtomicInteger int constructor and addAndGet should execute");
        drop(vm);
        assert_eq!(heap.get_instance_field(receiver, "value").unwrap(), Value::Int(10));
    }

    #[test]
    fn atomic_integer_no_arg_constructor_intrinsic_initializes_zero() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let receiver = heap.allocate_instance("Ljava/util/concurrent/atomic/AtomicInteger;").unwrap();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/AtomicIntegerCaller;".into(),
                name: "construct".into(),
                prototype: "(Ljava/util/concurrent/atomic/AtomicInteger;)V".into(),
                // invoke-direct {v0}, AtomicInteger.<init>()V; return-void.
                code_units: vec![0x1070, 0x0000, 0x0000, 0x000e],
                registers_size: 1,
                ins_size: 1,
                try_blocks: vec![],
            },
        )]);
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "Ljava/util/concurrent/atomic/AtomicInteger;".into(),
            name: "<init>".into(),
            prototype: "()V".into(),
        }];
        let lookup = HashMap::new();
        let types = Vec::new();
        let fields = Vec::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);

        let report = vm.execute_method(1, &[Value::Object(receiver)], 16)
            .expect("AtomicInteger no-arg constructor should execute");
        assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedVoid);
        drop(vm);
        assert_eq!(
            heap.get_instance_field(receiver, "value").unwrap(),
            Value::Int(0)
        );
    }

    #[test]
    fn atomic_integer_no_arg_constructor_intrinsic_rejects_null_receiver() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/AtomicIntegerCaller;".into(),
                name: "construct".into(),
                prototype: "()V".into(),
                // invoke-direct {v0}, AtomicInteger.<init>()V; return-void.
                code_units: vec![0x1070, 0x0000, 0x0000, 0x000e],
                registers_size: 1,
                ins_size: 0,
                try_blocks: vec![],
            },
        )]);
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "Ljava/util/concurrent/atomic/AtomicInteger;".into(),
            name: "<init>".into(),
            prototype: "()V".into(),
        }];
        let lookup = HashMap::new();
        let types = Vec::new();
        let fields = Vec::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);

        let error = vm.execute_method(1, &[], 16).expect_err("null constructor receiver must fail");
        assert!(error.contains("Invalid null receiver for intrinsic AtomicInteger.<init>()V"));
    }

    #[test]
    fn weak_reference_constructor_get_and_clear_use_managed_referent() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let reference = heap.allocate_instance("Ljava/lang/ref/WeakReference;").unwrap();
        let null_reference = heap.allocate_instance("Ljava/lang/ref/WeakReference;").unwrap();
        let referent = heap.allocate_instance("Ltest/LifecycleOwner;").unwrap();
        let methods = HashMap::from([
            (1u32, MethodCode {
                class_descriptor: "Ltest/WeakReferenceCaller;".into(),
                name: "construct".into(),
                prototype: "(Ljava/lang/ref/WeakReference;Ljava/lang/Object;)V".into(),
                // invoke-direct {v0, v1}, WeakReference.<init>(Object)V; return-void.
                code_units: vec![0x2070, 0x0000, 0x0010, 0x000e],
                registers_size: 2, ins_size: 2, try_blocks: vec![],
            }),
            (2u32, MethodCode {
                class_descriptor: "Ltest/WeakReferenceCaller;".into(),
                name: "get".into(),
                prototype: "(Ljava/lang/ref/WeakReference;)Ljava/lang/Object;".into(),
                // invoke-virtual {v1}, Reference.get(); move-result-object v0; return-object v0.
                code_units: vec![0x106e, 0x0001, 0x0001, 0x000c, 0x0011],
                registers_size: 2, ins_size: 1, try_blocks: vec![],
            }),
            (3u32, MethodCode {
                class_descriptor: "Ltest/WeakReferenceCaller;".into(),
                name: "clear".into(),
                prototype: "(Ljava/lang/ref/WeakReference;)V".into(),
                // invoke-virtual {v1}, Reference.clear(); return-void.
                code_units: vec![0x106e, 0x0002, 0x0001, 0x000e],
                registers_size: 2, ins_size: 1, try_blocks: vec![],
            }),
        ]);
        let references = vec![
            MethodReference {
                method_index: 0,
                class_descriptor: "Ljava/lang/ref/WeakReference;".into(),
                name: "<init>".into(),
                prototype: "(Ljava/lang/Object;)V".into(),
            },
            MethodReference {
                method_index: 1,
                class_descriptor: "Ljava/lang/ref/Reference;".into(),
                name: "get".into(),
                prototype: "()Ljava/lang/Object;".into(),
            },
            MethodReference {
                method_index: 2,
                class_descriptor: "Ljava/lang/ref/Reference;".into(),
                name: "clear".into(),
                prototype: "()V".into(),
            },
        ];
        let lookup = HashMap::new();
        let types = Vec::new();
        let fields = Vec::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);

        let constructed = vm.execute_method(
            1, &[Value::Object(reference), Value::Object(referent)], 16
        ).expect("WeakReference constructor should store referent");
        assert_eq!(constructed.stop_reason, ExecutionStopReason::ReturnedVoid);

        let fetched = vm.execute_method(2, &[Value::Object(reference)], 16).unwrap();
        assert_eq!(fetched.stop_reason, ExecutionStopReason::ReturnedValue(Value::Object(referent)));

        let cleared = vm.execute_method(3, &[Value::Object(reference)], 16).unwrap();
        assert_eq!(cleared.stop_reason, ExecutionStopReason::ReturnedVoid);
        let fetched_after_clear = vm.execute_method(2, &[Value::Object(reference)], 16).unwrap();
        assert!(matches!(fetched_after_clear.stop_reason, ExecutionStopReason::ReturnedValue(value) if value.is_null()));

        let null_constructed = vm.execute_method(
            1, &[Value::Object(null_reference), Value::Null], 16
        ).unwrap();
        assert_eq!(null_constructed.stop_reason, ExecutionStopReason::ReturnedVoid);
        let null_fetched = vm.execute_method(2, &[Value::Object(null_reference)], 16).unwrap();
        assert!(matches!(null_fetched.stop_reason, ExecutionStopReason::ReturnedValue(value) if value.is_null()));

        let invalid_receiver = vm.execute_method(
            1, &[Value::Object(0), Value::Object(referent)], 16
        ).expect_err("null WeakReference receiver must fail");
        assert!(invalid_receiver.contains("Invalid null receiver for intrinsic WeakReference"));

        drop(vm);
        assert_eq!(heap.get_instance_field(reference, "referent").unwrap(), Value::Null);
    }

    #[test]
    fn weak_hash_map_no_arg_constructor_intrinsic_accepts_valid_receiver() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let receiver = heap.allocate_instance("Ljava/util/WeakHashMap;").unwrap();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/WeakHashMapCaller;".into(),
                name: "construct".into(),
                prototype: "(Ljava/util/WeakHashMap;)V".into(),
                // invoke-direct {v0}, WeakHashMap.<init>()V; return-void.
                code_units: vec![0x1070, 0x0000, 0x0000, 0x000e],
                registers_size: 1,
                ins_size: 1,
                try_blocks: vec![],
            },
        )]);
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "Ljava/util/WeakHashMap;".into(),
            name: "<init>".into(),
            prototype: "()V".into(),
        }];
        let lookup = HashMap::new();
        let types = Vec::new();
        let fields = Vec::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);

        let report = vm.execute_method(1, &[Value::Object(receiver)], 16)
            .expect("WeakHashMap no-arg constructor should execute");
        assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedVoid);
        assert_eq!(heap.get_instance_field(receiver, "loadFactor").unwrap(), Value::Float(0.75));
        assert_eq!(heap.get_instance_field(receiver, "threshold").unwrap(), Value::Int(0));
    }

    #[test]
    fn weak_hash_map_no_arg_constructor_intrinsic_rejects_null_receiver() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/WeakHashMapCaller;".into(),
                name: "construct".into(),
                prototype: "()V".into(),
                // invoke-direct {v0}, WeakHashMap.<init>()V; return-void.
                code_units: vec![0x1070, 0x0000, 0x0000, 0x000e],
                registers_size: 1,
                ins_size: 0,
                try_blocks: vec![],
            },
        )]);
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "Ljava/util/WeakHashMap;".into(),
            name: "<init>".into(),
            prototype: "()V".into(),
        }];
        let lookup = HashMap::new();
        let types = Vec::new();
        let fields = Vec::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);

        let error = vm.execute_method(1, &[], 16).expect_err("null constructor receiver must fail");
        assert!(error.contains("Invalid null receiver for intrinsic WeakHashMap.<init>()V"));
    }

    #[test]
    fn hash_map_no_arg_constructor_intrinsic_initializes_defaults() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let receiver = heap.allocate_instance("Ljava/util/HashMap;").unwrap();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/HashMapCaller;".into(),
                name: "construct".into(),
                prototype: "(Ljava/util/HashMap;)V".into(),
                code_units: vec![0x1070, 0x0000, 0x0000, 0x000e],
                registers_size: 1,
                ins_size: 1,
                try_blocks: vec![],
            },
        )]);
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "Ljava/util/HashMap;".into(),
            name: "<init>".into(),
            prototype: "()V".into(),
        }];
        let lookup = HashMap::new();
        let types = Vec::new();
        let fields = Vec::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);

        let report = vm.execute_method(1, &[Value::Object(receiver)], 16)
            .expect("HashMap no-arg constructor should execute");
        assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedVoid);
        assert_eq!(heap.get_instance_field(receiver, "loadFactor").unwrap(), Value::Float(0.75));
        assert_eq!(heap.get_instance_field(receiver, "threshold").unwrap(), Value::Int(0));
    }

    #[test]
    fn hash_map_no_arg_constructor_intrinsic_rejects_null_receiver() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/HashMapCaller;".into(),
                name: "construct".into(),
                prototype: "()V".into(),
                code_units: vec![0x1070, 0x0000, 0x0000, 0x000e],
                registers_size: 1,
                ins_size: 0,
                try_blocks: vec![],
            },
        )]);
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "Ljava/util/HashMap;".into(),
            name: "<init>".into(),
            prototype: "()V".into(),
        }];
        let lookup = HashMap::new();
        let types = Vec::new();
        let fields = Vec::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);

        let error = vm.execute_method(1, &[], 16).expect_err("null constructor receiver must fail");
        assert!(error.contains("Invalid null receiver for intrinsic HashMap.<init>()V"));
    }

    #[test]
    fn hashmap_intrinsic_put_get_contains_remove_and_size() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let map = heap.allocate_instance("Ljava/util/HashMap;").unwrap();
        let key = heap.allocate_instance("Ltest/Key;").unwrap();
        let value = heap.allocate_instance("Ltest/Value;").unwrap();
        let null_key = heap.allocate_instance("Ltest/NullValueKey;").unwrap();
        let new_key = heap.allocate_instance("Ltest/NewKey;").unwrap();
        let methods = HashMap::from([
            (1u32, MethodCode {
                class_descriptor: "Ltest/MapCaller;".into(),
                name: "put".into(),
                prototype: "(Ljava/util/HashMap;Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;".into(),
                // invoke-virtual {v0,v1,v2}, HashMap.put; move-result-object v3; return-object v3.
                code_units: vec![0x306e, 0x0000, 0x0321, 0x000c, 0x0011],
                registers_size: 4, ins_size: 3, try_blocks: vec![],
            }),
            (2u32, MethodCode {
                class_descriptor: "Ltest/MapCaller;".into(),
                name: "get".into(),
                prototype: "(Ljava/util/HashMap;Ljava/lang/Object;)Ljava/lang/Object;".into(),
                // invoke-virtual {v0,v1}, HashMap.get; move-result-object v2; return-object v2.
                code_units: vec![0x206e, 0x0001, 0x0021, 0x000c, 0x0011],
                registers_size: 3, ins_size: 2, try_blocks: vec![],
            }),
            (3u32, MethodCode {
                class_descriptor: "Ltest/MapCaller;".into(),
                name: "contains".into(),
                prototype: "(Ljava/util/HashMap;Ljava/lang/Object;)Z".into(),
                code_units: vec![0x206e, 0x0002, 0x0021, 0x000a, 0x000f],
                registers_size: 3, ins_size: 2, try_blocks: vec![],
            }),
            (4u32, MethodCode {
                class_descriptor: "Ltest/MapCaller;".into(),
                name: "size".into(),
                prototype: "(Ljava/util/HashMap;)I".into(),
                code_units: vec![0x106e, 0x0003, 0x0001, 0x000a, 0x000f],
                registers_size: 2, ins_size: 1, try_blocks: vec![],
            }),
            (6u32, MethodCode {
                class_descriptor: "Ltest/MapCaller;".into(),
                name: "putIfAbsent".into(),
                prototype: "(Ljava/util/HashMap;Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;".into(),
                code_units: vec![0x306e, 0x0005, 0x0321, 0x000c, 0x0011],
                registers_size: 4, ins_size: 3, try_blocks: vec![],
            }),
            (5u32, MethodCode {
                class_descriptor: "Ltest/MapCaller;".into(),
                name: "remove".into(),
                prototype: "(Ljava/util/HashMap;Ljava/lang/Object;)Ljava/lang/Object;".into(),
                code_units: vec![0x206e, 0x0004, 0x0021, 0x000c, 0x0011],
                registers_size: 3, ins_size: 2, try_blocks: vec![],
            }),
        ]);
        let references = vec![
            MethodReference { method_index: 0, class_descriptor: "Ljava/util/HashMap;".into(), name: "put".into(), prototype: "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;".into() },
            MethodReference { method_index: 1, class_descriptor: "Ljava/util/HashMap;".into(), name: "get".into(), prototype: "(Ljava/lang/Object;)Ljava/lang/Object;".into() },
            MethodReference { method_index: 2, class_descriptor: "Ljava/util/HashMap;".into(), name: "containsKey".into(), prototype: "(Ljava/lang/Object;)Z".into() },
            MethodReference { method_index: 3, class_descriptor: "Ljava/util/HashMap;".into(), name: "size".into(), prototype: "()I".into() },
            MethodReference { method_index: 4, class_descriptor: "Ljava/util/HashMap;".into(), name: "remove".into(), prototype: "(Ljava/lang/Object;)Ljava/lang/Object;".into() },
            MethodReference { method_index: 5, class_descriptor: "Ljava/util/HashMap;".into(), name: "putIfAbsent".into(), prototype: "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;".into() },
        ];
        let lookup = HashMap::new();
        let types = Vec::new();
        let fields = Vec::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);

        let inserted = vm.execute_method(1, &[Value::Object(map), Value::Object(key), Value::Object(value)], 32).unwrap();
        assert_eq!(inserted.stop_reason, ExecutionStopReason::ReturnedValue(Value::Object(0)));
        let fetched = vm.execute_method(2, &[Value::Object(map), Value::Object(key)], 32).unwrap();
        assert_eq!(fetched.stop_reason, ExecutionStopReason::ReturnedValue(Value::Object(value)));
        let contains = vm.execute_method(3, &[Value::Object(map), Value::Object(key)], 32).unwrap();
        assert_eq!(contains.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(1)));
        let size = vm.execute_method(4, &[Value::Object(map)], 32).unwrap();
        assert_eq!(size.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(1)));
        let ignored_insert = vm.execute_method(6, &[Value::Object(map), Value::Object(key), Value::Object(key)], 32).unwrap();
        assert_eq!(ignored_insert.stop_reason, ExecutionStopReason::ReturnedValue(Value::Object(value)));
        let still_original = vm.execute_method(2, &[Value::Object(map), Value::Object(key)], 32).unwrap();
        assert_eq!(still_original.stop_reason, ExecutionStopReason::ReturnedValue(Value::Object(value)));

        // A key explicitly mapped to null is present, but putIfAbsent must replace it.
        let put_null = vm.execute_method(1, &[Value::Object(map), Value::Object(null_key), Value::Object(0)], 32).unwrap();
        assert_eq!(put_null.stop_reason, ExecutionStopReason::ReturnedValue(Value::Object(0)));
        let contains_null_mapping = vm.execute_method(3, &[Value::Object(map), Value::Object(null_key)], 32).unwrap();
        assert_eq!(contains_null_mapping.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(1)));
        let replace_null = vm.execute_method(6, &[Value::Object(map), Value::Object(null_key), Value::Object(value)], 32).unwrap();
        assert_eq!(replace_null.stop_reason, ExecutionStopReason::ReturnedValue(Value::Object(0)));
        let replaced_value = vm.execute_method(2, &[Value::Object(map), Value::Object(null_key)], 32).unwrap();
        assert_eq!(replaced_value.stop_reason, ExecutionStopReason::ReturnedValue(Value::Object(value)));
        let size_with_null_key = vm.execute_method(4, &[Value::Object(map)], 32).unwrap();
        assert_eq!(size_with_null_key.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(2)));

        // A genuinely absent key is inserted by putIfAbsent and increments size once.
        let inserted_absent = vm.execute_method(6, &[Value::Object(map), Value::Object(new_key), Value::Object(value)], 32).unwrap();
        assert_eq!(inserted_absent.stop_reason, ExecutionStopReason::ReturnedValue(Value::Object(0)));
        let fetched_absent = vm.execute_method(2, &[Value::Object(map), Value::Object(new_key)], 32).unwrap();
        assert_eq!(fetched_absent.stop_reason, ExecutionStopReason::ReturnedValue(Value::Object(value)));
        let size_after_absent = vm.execute_method(4, &[Value::Object(map)], 32).unwrap();
        assert_eq!(size_after_absent.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(3)));

        let removed = vm.execute_method(5, &[Value::Object(map), Value::Object(key)], 32).unwrap();
        assert_eq!(removed.stop_reason, ExecutionStopReason::ReturnedValue(Value::Object(value)));
        let removed_null_key = vm.execute_method(5, &[Value::Object(map), Value::Object(null_key)], 32).unwrap();
        assert_eq!(removed_null_key.stop_reason, ExecutionStopReason::ReturnedValue(Value::Object(value)));
        let removed_new_key = vm.execute_method(5, &[Value::Object(map), Value::Object(new_key)], 32).unwrap();
        assert_eq!(removed_new_key.stop_reason, ExecutionStopReason::ReturnedValue(Value::Object(value)));
        let size_after = vm.execute_method(4, &[Value::Object(map)], 32).unwrap();
        assert_eq!(size_after.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(0)));
    }

    #[test]
    fn array_list_intrinsics_support_lifecycle_state_stack_operations() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let list = heap.allocate_instance("Ljava/util/ArrayList;").unwrap();
        let first = heap.allocate_instance("Ltest/FirstState;").unwrap();
        let second = heap.allocate_instance("Ltest/SecondState;").unwrap();
        let methods = HashMap::from([
            (1u32, MethodCode {
                class_descriptor: "Ltest/ArrayListCaller;".into(), name: "construct".into(),
                prototype: "(Ljava/util/ArrayList;)V".into(),
                code_units: vec![0x106e, 0x0000, 0x0000, 0x000e],
                registers_size: 1, ins_size: 1, try_blocks: vec![],
            }),
            (2u32, MethodCode {
                class_descriptor: "Ltest/ArrayListCaller;".into(), name: "add".into(),
                prototype: "(Ljava/util/ArrayList;Ljava/lang/Object;)Z".into(),
                code_units: vec![0x206e, 0x0001, 0x0021, 0x000a, 0x000f],
                registers_size: 3, ins_size: 2, try_blocks: vec![],
            }),
            (3u32, MethodCode {
                class_descriptor: "Ltest/ArrayListCaller;".into(), name: "get".into(),
                prototype: "(Ljava/util/ArrayList;I)Ljava/lang/Object;".into(),
                code_units: vec![0x206e, 0x0002, 0x0021, 0x000c, 0x0011],
                registers_size: 3, ins_size: 2, try_blocks: vec![],
            }),
            (4u32, MethodCode {
                class_descriptor: "Ltest/ArrayListCaller;".into(), name: "remove".into(),
                prototype: "(Ljava/util/ArrayList;I)Ljava/lang/Object;".into(),
                code_units: vec![0x206e, 0x0003, 0x0021, 0x000c, 0x0011],
                registers_size: 3, ins_size: 2, try_blocks: vec![],
            }),
            (5u32, MethodCode {
                class_descriptor: "Ltest/ArrayListCaller;".into(), name: "size".into(),
                prototype: "(Ljava/util/ArrayList;)I".into(),
                code_units: vec![0x106e, 0x0004, 0x0001, 0x000a, 0x000f],
                registers_size: 2, ins_size: 1, try_blocks: vec![],
            }),
        ]);
        let references = vec![
            MethodReference { method_index: 0, class_descriptor: "Ljava/util/ArrayList;".into(), name: "<init>".into(), prototype: "()V".into() },
            MethodReference { method_index: 1, class_descriptor: "Ljava/util/ArrayList;".into(), name: "add".into(), prototype: "(Ljava/lang/Object;)Z".into() },
            MethodReference { method_index: 2, class_descriptor: "Ljava/util/ArrayList;".into(), name: "get".into(), prototype: "(I)Ljava/lang/Object;".into() },
            MethodReference { method_index: 3, class_descriptor: "Ljava/util/ArrayList;".into(), name: "remove".into(), prototype: "(I)Ljava/lang/Object;".into() },
            MethodReference { method_index: 4, class_descriptor: "Ljava/util/ArrayList;".into(), name: "size".into(), prototype: "()I".into() },
        ];
        let lookup = HashMap::new();
        let types = Vec::new();
        let fields = Vec::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);

        let constructed = vm.execute_method(1, &[Value::Object(list)], 16).unwrap();
        assert_eq!(constructed.stop_reason, ExecutionStopReason::ReturnedVoid);
        let empty_size = vm.execute_method(5, &[Value::Object(list)], 16).unwrap();
        assert_eq!(empty_size.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(0)));
        let added_first = vm.execute_method(2, &[Value::Object(list), Value::Object(first)], 16).unwrap();
        assert_eq!(added_first.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(1)));
        let added_second = vm.execute_method(2, &[Value::Object(list), Value::Object(second)], 16).unwrap();
        assert_eq!(added_second.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(1)));
        let fetched_second = vm.execute_method(3, &[Value::Object(list), Value::Int(1)], 16).unwrap();
        assert_eq!(fetched_second.stop_reason, ExecutionStopReason::ReturnedValue(Value::Object(second)));
        let removed_first = vm.execute_method(4, &[Value::Object(list), Value::Int(0)], 16).unwrap();
        assert_eq!(removed_first.stop_reason, ExecutionStopReason::ReturnedValue(Value::Object(first)));
        let shifted_second = vm.execute_method(3, &[Value::Object(list), Value::Int(0)], 16).unwrap();
        assert_eq!(shifted_second.stop_reason, ExecutionStopReason::ReturnedValue(Value::Object(second)));
        let final_size = vm.execute_method(5, &[Value::Object(list)], 16).unwrap();
        assert_eq!(final_size.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(1)));
    }

    #[test]
    fn string_builder_supports_long_append_and_to_string() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let builder = heap.allocate_instance("Ljava/lang/StringBuilder;").unwrap();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/StringBuilderCaller;".into(),
                name: "drawScore".into(),
                prototype: "(J)Ljava/lang/String;".into(),
                // v0 is the builder receiver; v1/v2 contain the incoming long.
                // Invoke constructor, append(long), then toString.
                code_units: vec![
                    0x1070, 0x0000, 0x0000,
                    0x306e, 0x0001, 0x0210,
                    0x000c,
                    0x106e, 0x0002, 0x0000,
                    0x000c,
                    0x0011,
                ],
                registers_size: 3,
                ins_size: 3,
                try_blocks: vec![],
            },
        )]);
        let references = vec![
            MethodReference {
                method_index: 0,
                class_descriptor: "Ljava/lang/StringBuilder;".into(),
                name: "<init>".into(),
                prototype: "()V".into(),
            },
            MethodReference {
                method_index: 1,
                class_descriptor: "Ljava/lang/StringBuilder;".into(),
                name: "append".into(),
                prototype: "(J)Ljava/lang/StringBuilder;".into(),
            },
            MethodReference {
                method_index: 2,
                class_descriptor: "Ljava/lang/StringBuilder;".into(),
                name: "toString".into(),
                prototype: "()Ljava/lang/String;".into(),
            },
        ];
        let lookup = HashMap::new();
        let types = Vec::new();
        let fields = Vec::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);

        let report = vm.execute_method(1, &[Value::Object(builder), Value::Long(2048)], 32)
            .expect("StringBuilder long append should execute");
        let result = match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => id,
            other => panic!("expected String result, received {:?}", other),
        };
        assert_eq!(vm.heap.get_string(result).unwrap(), "2048");
    }

    #[test]
    fn long_shift_2addr_reads_narrow_int_shift_distance() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/LongShift;".into(),
                name: "shift".into(),
                prototype: "()J".into(),
                // v0/v1 = 8L; v2 = 1; shl-long/2addr v0, v2; return-wide v0.
                code_units: vec![0x0016, 8, 0x1212, 0x20c3, 0x0010],
                registers_size: 3,
                ins_size: 0,
                try_blocks: vec![],
            },
        )]);
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        let report = vm.execute_method(1, &[], 16).expect("long shift should execute");
        assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedValue(Value::Long(16)));
    }

    #[test]
    fn art_vm_executes_double_comparison_opcodes() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/DoubleCompare;".into(),
                name: "compare".into(),
                prototype: "()I".into(),
                code_units: vec![
                    0x0018, 0x0000, 0x0000, 0x0000, 0x3ff0, // v0 = 1.0
                    0x0218, 0x0000, 0x0000, 0x0000, 0x4000, // v2 = 2.0
                    0x042f, 0x0200, // cmpl-double v4, v0, v2
                    0x040f, // return v4
                ],
                registers_size: 5,
                ins_size: 0,
                try_blocks: vec![],
            },
        )]);
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        let report = vm.execute_method(1, &[], 32).expect("cmpl-double should execute");
        assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(-1)));
    }

    #[test]
    fn copy_on_write_array_set_operations_and_snapshot_iterator() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let set = heap.allocate_instance("Ljava/util/concurrent/CopyOnWriteArraySet;").unwrap();
        let first = heap.allocate_instance("Ltest/FirstListener;").unwrap();
        let second = heap.allocate_instance("Ltest/SecondListener;").unwrap();
        let methods = HashMap::from([
            (1u32, MethodCode {
                class_descriptor: "Ltest/SetCaller;".into(), name: "construct".into(),
                prototype: "(Ljava/util/concurrent/CopyOnWriteArraySet;)V".into(),
                code_units: vec![0x1070, 0x0000, 0x0000, 0x000e],
                registers_size: 1, ins_size: 1, try_blocks: vec![],
            }),
            (2u32, MethodCode {
                class_descriptor: "Ltest/SetCaller;".into(), name: "add".into(),
                prototype: "(Ljava/util/concurrent/CopyOnWriteArraySet;Ljava/lang/Object;)Z".into(),
                code_units: vec![0x206e, 0x0001, 0x0021, 0x000a, 0x000f],
                registers_size: 3, ins_size: 2, try_blocks: vec![],
            }),
            (3u32, MethodCode {
                class_descriptor: "Ltest/SetCaller;".into(), name: "contains".into(),
                prototype: "(Ljava/util/concurrent/CopyOnWriteArraySet;Ljava/lang/Object;)Z".into(),
                code_units: vec![0x206e, 0x0002, 0x0021, 0x000a, 0x000f],
                registers_size: 3, ins_size: 2, try_blocks: vec![],
            }),
            (4u32, MethodCode {
                class_descriptor: "Ltest/SetCaller;".into(), name: "remove".into(),
                prototype: "(Ljava/util/concurrent/CopyOnWriteArraySet;Ljava/lang/Object;)Z".into(),
                code_units: vec![0x206e, 0x0003, 0x0021, 0x000a, 0x000f],
                registers_size: 3, ins_size: 2, try_blocks: vec![],
            }),
            (5u32, MethodCode {
                class_descriptor: "Ltest/SetCaller;".into(), name: "iterator".into(),
                prototype: "(Ljava/util/concurrent/CopyOnWriteArraySet;)Ljava/util/Iterator;".into(),
                code_units: vec![0x106e, 0x0004, 0x0001, 0x000c, 0x0011],
                registers_size: 2, ins_size: 1, try_blocks: vec![],
            }),
            (6u32, MethodCode {
                class_descriptor: "Ltest/SetCaller;".into(), name: "hasNext".into(),
                prototype: "(Ljava/util/Iterator;)Z".into(),
                code_units: vec![0x106e, 0x0005, 0x0001, 0x000a, 0x000f],
                registers_size: 2, ins_size: 1, try_blocks: vec![],
            }),
            (7u32, MethodCode {
                class_descriptor: "Ltest/SetCaller;".into(), name: "next".into(),
                prototype: "(Ljava/util/Iterator;)Ljava/lang/Object;".into(),
                code_units: vec![0x106e, 0x0006, 0x0001, 0x000c, 0x0011],
                registers_size: 2, ins_size: 1, try_blocks: vec![],
            }),
        ]);
        let references = vec![
            MethodReference { method_index: 0, class_descriptor: "Ljava/util/concurrent/CopyOnWriteArraySet;".into(), name: "<init>".into(), prototype: "()V".into() },
            MethodReference { method_index: 1, class_descriptor: "Ljava/util/concurrent/CopyOnWriteArraySet;".into(), name: "add".into(), prototype: "(Ljava/lang/Object;)Z".into() },
            MethodReference { method_index: 2, class_descriptor: "Ljava/util/concurrent/CopyOnWriteArraySet;".into(), name: "contains".into(), prototype: "(Ljava/lang/Object;)Z".into() },
            MethodReference { method_index: 3, class_descriptor: "Ljava/util/concurrent/CopyOnWriteArraySet;".into(), name: "remove".into(), prototype: "(Ljava/lang/Object;)Z".into() },
            MethodReference { method_index: 4, class_descriptor: "Ljava/util/concurrent/CopyOnWriteArraySet;".into(), name: "iterator".into(), prototype: "()Ljava/util/Iterator;".into() },
            MethodReference { method_index: 5, class_descriptor: "Ljava/util/Iterator;".into(), name: "hasNext".into(), prototype: "()Z".into() },
            MethodReference { method_index: 6, class_descriptor: "Ljava/util/Iterator;".into(), name: "next".into(), prototype: "()Ljava/lang/Object;".into() },
        ];
        let lookup = HashMap::new();
        let types = Vec::new();
        let fields = Vec::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &fields);
        vm.attach_method_resolver(&references, &lookup);

        vm.execute_method(1, &[Value::Object(set)], 16).unwrap();
        assert_eq!(
            vm.execute_method(2, &[Value::Object(set), Value::Object(first)], 16).unwrap().stop_reason,
            ExecutionStopReason::ReturnedValue(Value::Int(1))
        );
        assert_eq!(
            vm.execute_method(2, &[Value::Object(set), Value::Object(first)], 16).unwrap().stop_reason,
            ExecutionStopReason::ReturnedValue(Value::Int(0))
        );
        vm.execute_method(2, &[Value::Object(set), Value::Object(second)], 16).unwrap();
        assert_eq!(
            vm.execute_method(3, &[Value::Object(set), Value::Object(second)], 16).unwrap().stop_reason,
            ExecutionStopReason::ReturnedValue(Value::Int(1))
        );

        let iterator_report = vm.execute_method(5, &[Value::Object(set)], 16).unwrap();
        let iterator = match iterator_report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => id,
            other => panic!("Expected snapshot iterator, got {:?}", other),
        };
        vm.execute_method(4, &[Value::Object(set), Value::Object(first)], 16).unwrap();
        assert_eq!(
            vm.execute_method(7, &[Value::Object(iterator)], 16).unwrap().stop_reason,
            ExecutionStopReason::ReturnedValue(Value::Object(first))
        );
        assert_eq!(
            vm.execute_method(7, &[Value::Object(iterator)], 16).unwrap().stop_reason,
            ExecutionStopReason::ReturnedValue(Value::Object(second))
        );
        assert_eq!(
            vm.execute_method(6, &[Value::Object(iterator)], 16).unwrap().stop_reason,
            ExecutionStopReason::ReturnedValue(Value::Int(0))
        );
        assert_eq!(
            vm.execute_method(3, &[Value::Object(set), Value::Object(first)], 16).unwrap().stop_reason,
            ExecutionStopReason::ReturnedValue(Value::Int(0))
        );
    }

    #[test]
    fn narrow_array_opcodes_apply_dalvik_sign_and_zero_extension() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let mut methods = HashMap::new();
        let types = vec!["[Z".to_string(), "[B".to_string(), "[C".to_string(), "[S".to_string()];
        let cases = [
            (0x4e_u16, 0x47_u16, 1_i32),       // boolean
            (0x4f, 0x48, -1),                  // byte
            (0x50, 0x49, 65_535),              // char
            (0x51, 0x4a, -1),                  // short
        ];

        for (index, (put_opcode, get_opcode, expected)) in cases.iter().enumerate() {
            let code = vec![
                0xf012,                         // const/4 v0, -1
                0x1112,                         // const/4 v1, 1
                0x1223, index as u16,           // new-array v2, v1, type@index
                0x0312,                         // const/4 v3, 0
                *put_opcode, 0x0302,            // aput-typed v0, v2, v3
                0x0447 + (*get_opcode - 0x47), 0x0302, // aget-typed v4, v2, v3
                0x040f,                         // return v4
            ];
            methods.insert(index as u32 + 1, MethodCode {
                class_descriptor: "Ltest/NarrowArray;".into(),
                name: "roundTrip".into(),
                prototype: "()I".into(),
                code_units: code,
                registers_size: 5,
                ins_size: 0,
                try_blocks: Vec::new(),
            });
            let _ = expected;
        }

        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &[]);
        for (index, (_, _, expected)) in cases.iter().enumerate() {
            let report = vm.execute_method(index as u32 + 1, &[], 32).unwrap();
            assert_eq!(
                report.stop_reason,
                ExecutionStopReason::ReturnedValue(Value::Int(*expected)),
                "narrow array roundtrip case {}",
                index
            );
        }
    }


    #[test]
    fn reflective_array_new_instance_builds_typed_multidimensional_arrays() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let class_mirror = heap.allocate_instance("Ljava/lang/Class;").unwrap();
        let descriptor = heap.allocate_string("I").unwrap();
        heap.set_instance_field(
            class_mirror, "__stride_represented_class_descriptor", Value::Object(descriptor)
        ).unwrap();
        let dimensions = heap.allocate_array("[I", 2).unwrap();
        heap.set_array_element(dimensions, 0, Value::Int(2)).unwrap();
        heap.set_array_element(dimensions, 1, Value::Int(3)).unwrap();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/ReflectiveArrayCaller;".into(),
                name: "create".into(),
                prototype: "(Ljava/lang/Class;[I)Ljava/lang/Object;".into(),
                // invoke-static {v1, v2}; move-result-object v0; return-object v0
                code_units: vec![0x2071, 0x0000, 0x0021, 0x000c, 0x0011],
                registers_size: 3,
                ins_size: 2,
                try_blocks: vec![],
            },
        )]);
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "Ljava/lang/reflect/Array;".into(),
            name: "newInstance".into(),
            prototype: "(Ljava/lang/Class;[I)Ljava/lang/Object;".into(),
        }];
        let lookup = HashMap::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_method_resolver(&references, &lookup);

        let report = vm.execute_method(
            1, &[Value::Object(class_mirror), Value::Object(dimensions)], 16
        ).expect("reflective array creation should execute");
        let outer = match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => id,
            other => panic!("Expected reflective array object, got {:?}", other),
        };
        assert_eq!(vm.heap.get(outer).unwrap().class_descriptor(), "[[I");
        assert_eq!(vm.heap.array_length(outer).unwrap(), 2);
        let first = vm.heap.get_array_element(outer, 0).unwrap().as_object().unwrap();
        let second = vm.heap.get_array_element(outer, 1).unwrap().as_object().unwrap();
        assert_ne!(first, second, "each nested array must have independent storage");
        assert_eq!(vm.heap.get(first).unwrap().class_descriptor(), "[I");
        assert_eq!(vm.heap.array_length(first).unwrap(), 3);
    }

    #[test]
    fn class_loader_load_class_returns_a_managed_class_mirror() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/Caller;".into(),
                name: "loadWidget".into(),
                prototype: "(Ljava/lang/ClassLoader;)Ljava/lang/Class;".into(),
                // const-string v0, "sample.Widget"; invoke-virtual {v1,v0}, ClassLoader.loadClass;
                // move-result-object v0; return-object v0
                code_units: vec![0x001a, 0x0000, 0x206e, 0x0000, 0x0001, 0x000c, 0x0011],
                registers_size: 2,
                ins_size: 1,
                try_blocks: vec![],
            },
        )]);
        let types = vec!["Lsample/Widget;".to_string()];
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "Ljava/lang/ClassLoader;".into(),
            name: "loadClass".into(),
            prototype: "(Ljava/lang/String;)Ljava/lang/Class;".into(),
        }];
        let lookup = HashMap::new();
        let strings = vec!["sample.Widget".to_string()];
        let loader = heap.allocate_instance("Ljava/lang/ClassLoader;").unwrap();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &strings);
        vm.attach_dex_metadata(&types, &[]);
        vm.attach_method_resolver(&references, &lookup);

        let report = vm.execute_method(1, &[Value::Object(loader)], 16)
            .expect("ClassLoader.loadClass should resolve a known DEX type");
        let mirror = match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => id,
            other => panic!("Expected Class mirror, got {:?}", other),
        };
        assert_eq!(vm.heap.get(mirror).unwrap().class_descriptor(), "Ljava/lang/Class;");
        assert_eq!(vm.represented_class_descriptor(mirror).unwrap(), "Lsample/Widget;");
    }

    #[test]
    fn class_get_component_type_returns_stable_component_mirror() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/Caller;".into(),
                name: "componentType".into(),
                prototype: "(Ljava/lang/Class;)Ljava/lang/Class;".into(),
                // invoke-virtual {v1}, Class.getComponentType; move-result-object v0; return-object v0
                code_units: vec![0x106e, 0x0000, 0x0001, 0x000c, 0x0011],
                registers_size: 2,
                ins_size: 1,
                try_blocks: vec![],
            },
        )]);
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "Ljava/lang/Class;".into(),
            name: "getComponentType".into(),
            prototype: "()Ljava/lang/Class;".into(),
        }];
        let lookup = HashMap::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        let array_mirror = vm.get_or_create_class_mirror("[Lsample/Widget;")
            .expect("array Class mirror should be allocated");
        vm.attach_method_resolver(&references, &lookup);

        let report = vm.execute_method(1, &[Value::Object(array_mirror)], 16)
            .expect("Class.getComponentType should execute");
        let component = match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => id,
            other => panic!("Expected component Class mirror, got {:?}", other),
        };
        assert_eq!(vm.represented_class_descriptor(component).unwrap(), "Lsample/Widget;");
    }

    #[test]
    fn const_class_materializes_and_reuses_managed_class_mirror() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/Caller;".into(),
                name: "getClassMirror".into(),
                prototype: "()Ljava/lang/Class;".into(),
                code_units: vec![0x001c, 0x0000, 0x0011],
                registers_size: 1,
                ins_size: 0,
                try_blocks: vec![],
            },
        )]);
        let types = vec!["Landroidx/arch/core/executor/ArchTaskExecutor;".to_string()];
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &[]);

        let first = vm.execute_method(1, &[], 8).expect("const-class should execute");
        let first_id = match first.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => id,
            other => panic!("Expected Class mirror, got {:?}", other),
        };
        assert_eq!(first.steps_executed, 2);
        assert_eq!(vm.heap.get(first_id).unwrap().class_descriptor(), "Ljava/lang/Class;");
        let descriptor_string = match vm.heap.get_instance_field(
            first_id, "__stride_represented_class_descriptor"
        ).unwrap() {
            Value::Object(id) => id,
            other => panic!("Expected managed descriptor string, got {:?}", other),
        };
        match vm.heap.get(descriptor_string).unwrap() {
            crate::heap::HeapObject::String(value) => {
                assert_eq!(value.content, "Landroidx/arch/core/executor/ArchTaskExecutor;");
            }
            other => panic!("Expected String object, got {:?}", other),
        }

        let second = vm.execute_method(1, &[], 8).expect("repeated const-class should execute");
        assert_eq!(
            second.stop_reason,
            ExecutionStopReason::ReturnedValue(Value::Object(first_id)),
            "the same descriptor must resolve to the same live Class mirror"
        );
    }

    #[test]
    fn const_class_rejects_out_of_range_type_index() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/Caller;".into(),
                name: "badTypeIndex".into(),
                prototype: "()Ljava/lang/Class;".into(),
                code_units: vec![0x001c, 0x0001, 0x0011],
                registers_size: 1,
                ins_size: 0,
                try_blocks: vec![],
            },
        )]);
        let types = vec!["Ltest/OnlyType;".to_string()];
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_dex_metadata(&types, &[]);
        let error = vm.execute_method(1, &[], 8).expect_err("invalid type index must fail");
        assert!(error.contains("Invalid const-class type index 1"), "{}", error);
    }

    #[test]
    fn class_for_name_resolves_dex_types_to_stable_class_mirrors() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/Caller;".into(),
                name: "loadClass".into(),
                prototype: "()Ljava/lang/Class;".into(),
                // const-string v0, "java.lang.String"; invoke-static {v0}, Class.forName;
                // move-result-object v0; return-object v0
                code_units: vec![0x001a, 0x0000, 0x1071, 0x0000, 0x0000, 0x000c, 0x0011],
                registers_size: 1,
                ins_size: 0,
                try_blocks: vec![],
            },
        )]);
        let strings = vec!["java.lang.String".to_string()];
        let types = vec!["Ljava/lang/String;".to_string()];
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "Ljava/lang/Class;".into(),
            name: "forName".into(),
            prototype: "(Ljava/lang/String;)Ljava/lang/Class;".into(),
        }];
        let lookup = HashMap::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &strings);
        vm.attach_dex_metadata(&types, &[]);
        vm.attach_method_resolver(&references, &lookup);

        let first = vm.execute_method(1, &[], 16).expect("Class.forName should resolve known DEX type");
        let first_id = match first.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => id,
            other => panic!("Expected Class mirror, got {:?}", other),
        };
        assert_eq!(vm.heap.get(first_id).unwrap().class_descriptor(), "Ljava/lang/Class;");
        let second = vm.execute_method(1, &[], 16).expect("repeated Class.forName should resolve");
        assert_eq!(second.stop_reason, ExecutionStopReason::ReturnedValue(Value::Object(first_id)));
    }

    #[test]
    fn thread_get_stack_trace_returns_current_guest_frame() {
        let mut heap = ManagedHeap::default();
        let thread = heap.allocate_instance("Ljava/lang/Thread;").unwrap();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(
            1u32,
            MethodCode {
                class_descriptor: "Ltest/Caller;".into(),
                name: "capture".into(),
                prototype: "(Ljava/lang/Thread;)[Ljava/lang/StackTraceElement;".into(),
                // invoke-virtual {v0}, Thread.getStackTrace; move-result-object v0; return-object v0
                code_units: vec![0x106e, 0x0000, 0x0000, 0x000c, 0x0011],
                registers_size: 1,
                ins_size: 1,
                try_blocks: vec![],
            },
        )]);
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "Ljava/lang/Thread;".into(),
            name: "getStackTrace".into(),
            prototype: "()[Ljava/lang/StackTraceElement;".into(),
        }];
        let lookup = HashMap::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_method_resolver(&references, &lookup);

        let report = vm.execute_method(1, &[Value::Object(thread)], 16)
            .expect("Thread.getStackTrace should return guest frames");
        let array = match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => id,
            other => panic!("Expected stack trace array, got {:?}", other),
        };
        // Real Android prepends the hidden VM entry frames (VMStack, Thread);
        // the guest caller frame is last. Kotlin's Intrinsics sanitizer walks
        // the trace assuming those leading frames exist.
        assert_eq!(vm.heap.array_length(array).unwrap(), 3);
        let frame = vm.heap.get_array_element(array, 2).unwrap().as_object().unwrap();
        assert_eq!(vm.heap.get(frame).unwrap().class_descriptor(), "Ljava/lang/StackTraceElement;");
        let declaring = match vm.heap.get_instance_field(frame, "declaringClass").unwrap() {
            Value::Object(id) => vm.heap.get_string(id).unwrap(),
            other => panic!("Expected declaring class string, got {:?}", other),
        };
        assert_eq!(declaring, "test.Caller");
        let method = match vm.heap.get_instance_field(frame, "methodName").unwrap() {
            Value::Object(id) => vm.heap.get_string(id).unwrap(),
            other => panic!("Expected method name string, got {:?}", other),
        };
        assert_eq!(method, "capture");
        let vm_frame = vm.heap.get_array_element(array, 0).unwrap().as_object().unwrap();
        let vm_declaring = match vm.heap.get_instance_field(vm_frame, "declaringClass").unwrap() {
            Value::Object(id) => vm.heap.get_string(id).unwrap(),
            other => panic!("Expected VM declaring class string, got {:?}", other),
        };
        assert_eq!(vm_declaring, "dalvik.system.VMStack");
        let thread_frame = vm.heap.get_array_element(array, 1).unwrap().as_object().unwrap();
        let thread_declaring = match vm.heap.get_instance_field(thread_frame, "declaringClass").unwrap() {
            Value::Object(id) => vm.heap.get_string(id).unwrap(),
            other => panic!("Expected Thread declaring class string, got {:?}", other),
        };
        assert_eq!(thread_declaring, "java.lang.Thread");
    }

    // ------------------------------------------------------------------
    // Java reflection: Class metadata, Method.invoke, Field.get/set.
    // ------------------------------------------------------------------

    /// Model target method ids used by the reflection fixtures.
    const REFLECT_ADD_METHOD: u32 = 100;
    const REFLECT_INIT_METHOD: u32 = 101;

    /// Builds a VM with caller methods plus a linked Model hierarchy entry
    /// whose `add(II)I` and `<init>()V` bodies are resolvable through the
    /// method lookup. Every fixture state is leaked for the VM's lifetime,
    /// which is fine for an isolated #[test].
    fn reflection_vm(callers: &[(u32, MethodCode, MethodReference)]) -> ArtVm<'static> {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut model = crate::hierarchy::RuntimeClass::new("Ltest/Model;", Some("Ljava/lang/Object;"));
        model.register_method_with_flags("add", "(II)I", REFLECT_ADD_METHOD, false, 0x0009);
        model.register_method_with_flags("<init>", "()V", REFLECT_INIT_METHOD, true, 0x0001);
        model.fields.insert("score".into(), stride_dex_inspector::classes::FieldDefinition {
            field_index: 0, name: "score".into(), field_type: "I".into(),
            access_flags: 0x0001, is_static: false, initial_int_value: None,
        });
        hierarchy.register_class(model);
        let mut methods = HashMap::new();
        let mut references = Vec::new();
        for (id, code, reference) in callers {
            methods.insert(*id, code.clone());
            references.push(reference.clone());
        }
        methods.insert(REFLECT_ADD_METHOD, MethodCode {
            class_descriptor: "Ltest/Model;".into(),
            name: "add".into(),
            prototype: "(II)I".into(),
            // add-int v0, v2, v3; return v0
            code_units: vec![0x0090, 0x0203, 0x000f, 0x0000],
            registers_size: 4,
            ins_size: 2,
            try_blocks: vec![],
        });
        methods.insert(REFLECT_INIT_METHOD, MethodCode {
            class_descriptor: "Ltest/Model;".into(),
            name: "<init>".into(),
            prototype: "()V".into(),
            // const/4 v0, #7; iput v0, v1, field@0; return-void
            code_units: vec![0x7012, 0x1059, 0x0000, 0x000e],
            registers_size: 2,
            ins_size: 1,
            try_blocks: vec![],
        });
        let lookup = HashMap::from([
            (("Ltest/Model;".to_string(), "add".to_string(), "(II)I".to_string()), REFLECT_ADD_METHOD),
            (("Ltest/Model;".to_string(), "<init>".to_string(), "()V".to_string()), REFLECT_INIT_METHOD),
        ]);
        let types = vec!["Ltest/Model;".to_string()];
        let fields = vec![FieldReference {
            field_index: 0,
            class_descriptor: "Ltest/Model;".into(),
            name: "constructed".into(),
            field_type: "I".into(),
        }];
        let heap = Box::leak(Box::new(heap));
        let hierarchy = Box::leak(Box::new(hierarchy));
        let monitors = Box::leak(Box::new(MonitorTable::new()));
        let jni = Box::leak(Box::new(JniNativeRegistry::new()));
        let methods = Box::leak(Box::new(methods));
        let references = Box::leak(Box::new(references));
        let lookup = Box::leak(Box::new(lookup));
        let types = Box::leak(Box::new(types));
        let fields = Box::leak(Box::new(fields));
        let mut vm = ArtVm::new(heap, hierarchy, monitors, jni, methods, &[]);
        vm.attach_dex_metadata(types, fields);
        vm.attach_method_resolver(references, lookup);
        vm
    }

    fn caller(code_units: Vec<u16>, registers: usize, ins: usize) -> MethodCode {
        MethodCode {
            class_descriptor: "Ltest/Caller;".into(),
            name: "reflect".into(),
            prototype: "()Ljava/lang/Object;".into(),
            code_units,
            registers_size: registers,
            ins_size: ins,
            try_blocks: vec![],
        }
    }

    fn reference(owner: &str, name: &str, prototype: &str) -> MethodReference {
        MethodReference {
            method_index: 0,
            class_descriptor: owner.into(),
            name: name.into(),
            prototype: prototype.into(),
        }
    }

    #[test]
    fn class_reflection_reports_java_names_and_simple_names() {
        let mut vm = reflection_vm(&[(
            1,
            // invoke-virtual {v1}, Class.getName; move-result-object v0; return-object v0
            caller(vec![0x106e, 0x0000, 0x0001, 0x000c, 0x0000, 0x0011], 2, 1),
            reference("Ljava/lang/Class;", "getName", "()Ljava/lang/String;"),
        ), (
            2,
            // invoke-virtual {v1}, Class.getSimpleName; move-result-object v0; return-object v0
            caller(vec![0x106e, 0x0001, 0x0001, 0x000c, 0x0000, 0x0011], 2, 1),
            reference("Ljava/lang/Class;", "getSimpleName", "()Ljava/lang/String;"),
        )]);
        for (descriptor, expected_name, expected_simple) in [
            ("Ltest/Model;", "test.Model", "Model"),
            ("[Ltest/Model;", "[Ltest.Model;", "Model[]"),
            ("[I", "[int", "int[]"),
            ("I", "int", "int"),
        ] {
            let mirror = vm.get_or_create_class_mirror(descriptor).unwrap();
            match vm.execute_method(1, &[Value::Object(mirror)], 16).unwrap().stop_reason {
                ExecutionStopReason::ReturnedValue(Value::Object(string)) => {
                    assert_eq!(vm.heap.get_string(string).unwrap(), expected_name);
                }
                other => panic!("Class.getName for {} failed: {:?}", descriptor, other),
            }
            match vm.execute_method(2, &[Value::Object(mirror)], 16).unwrap().stop_reason {
                ExecutionStopReason::ReturnedValue(Value::Object(string)) => {
                    assert_eq!(vm.heap.get_string(string).unwrap(), expected_simple);
                }
                other => panic!("Class.getSimpleName for {} failed: {:?}", descriptor, other),
            }
        }
    }

    #[test]
    fn class_reflection_reports_superclass_from_hierarchy() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        hierarchy.register_class(crate::hierarchy::RuntimeClass::new("Ltest/Model;", Some("Ltest/Base;")));
        hierarchy.register_class(crate::hierarchy::RuntimeClass::new("Ltest/Base;", Some("Ljava/lang/Object;")));
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([(
            1u32,
            caller(
                vec![0x106e, 0x0000, 0x0001, 0x000c, 0x0000, 0x0011],
                2,
                1,
            ),
        )]);
        let references = vec![reference("Ljava/lang/Class;", "getSuperclass", "()Ljava/lang/Class;")];
        let lookup = HashMap::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_method_resolver(&references, &lookup);
        let model_mirror = vm.get_or_create_class_mirror("Ltest/Model;").unwrap();
        let report = vm.execute_method(1, &[Value::Object(model_mirror)], 16).unwrap();
        match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(mirror)) => {
                assert_eq!(vm.represented_class_descriptor(mirror).unwrap(), "Ltest/Base;");
            }
            other => panic!("Class.getSuperclass failed: {:?}", other),
        }
        // java.lang.Object itself has no superclass: the intrinsic must return null.
        let object_mirror = vm.get_or_create_class_mirror("Ljava/lang/Object;").unwrap();
        let report = vm.execute_method(1, &[Value::Object(object_mirror)], 16).unwrap();
        match report.stop_reason {
            ExecutionStopReason::ReturnedValue(value) => {
                assert!(value.is_null(), "Object superclass must be null, got {:?}", value);
            }
            other => panic!("Expected null superclass, got {:?}", other),
        }
    }

    #[test]
    fn class_is_instance_and_is_assignable_from_follow_hierarchy() {
        let mut heap = ManagedHeap::default();
        let instance = heap.allocate_instance("Ltest/Model;").unwrap();
        let mut hierarchy = ClassHierarchy::new();
        hierarchy.register_class(crate::hierarchy::RuntimeClass::new("Ltest/Model;", Some("Ltest/Base;")));
        hierarchy.register_class(crate::hierarchy::RuntimeClass::new("Ltest/Base;", Some("Ljava/lang/Object;")));
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let methods = HashMap::from([
            (
                1u32,
                MethodCode {
                    class_descriptor: "Ltest/Caller;".into(),
                    name: "instanceCheck".into(),
                    prototype: "(Ljava/lang/Class;Ljava/lang/Object;)Z".into(),
                    // invoke-virtual {v1, v2}, Class.isInstance; move-result v0; return v0
                    code_units: vec![0x206e, 0x0000, 0x0021, 0x000a, 0x0000, 0x000f, 0x0000],
                    registers_size: 3,
                    ins_size: 2,
                    try_blocks: vec![],
                },
            ),
            (
                2u32,
                MethodCode {
                    class_descriptor: "Ltest/Caller;".into(),
                    name: "assignableCheck".into(),
                    prototype: "(Ljava/lang/Class;Ljava/lang/Class;)Z".into(),
                    // invoke-virtual {v1, v2}, Class.isAssignableFrom; move-result v0; return v0
                    code_units: vec![0x206e, 0x0001, 0x0021, 0x000a, 0x0000, 0x000f, 0x0000],
                    registers_size: 3,
                    ins_size: 2,
                    try_blocks: vec![],
                },
            ),
        ]);
        let references = vec![
            reference("Ljava/lang/Class;", "isInstance", "(Ljava/lang/Object;)Z"),
            MethodReference { method_index: 1, class_descriptor: "Ljava/lang/Class;".into(), name: "isAssignableFrom".into(), prototype: "(Ljava/lang/Class;)Z".into() },
        ];
        let lookup = HashMap::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &methods, &[]);
        vm.attach_method_resolver(&references, &lookup);
        let model_mirror = vm.get_or_create_class_mirror("Ltest/Model;").unwrap();
        let base_mirror = vm.get_or_create_class_mirror("Ltest/Base;").unwrap();
        let run = |vm: &mut ArtVm, method: u32, args: &[Value]| -> i32 {
            match vm.execute_method(method, args, 16).unwrap().stop_reason {
                ExecutionStopReason::ReturnedValue(Value::Int(value)) => value,
                other => panic!("reflection check failed: {:?}", other),
            }
        };
        assert_eq!(run(&mut vm, 1, &[Value::Object(model_mirror), Value::Object(instance)]), 1);
        assert_eq!(run(&mut vm, 1, &[Value::Object(base_mirror), Value::Object(instance)]), 1);
        assert_eq!(run(&mut vm, 1, &[Value::Object(model_mirror), Value::Null]), 0);
        assert_eq!(run(&mut vm, 2, &[Value::Object(base_mirror), Value::Object(model_mirror)]), 1);
        assert_eq!(run(&mut vm, 2, &[Value::Object(model_mirror), Value::Object(base_mirror)]), 0);
    }

    #[test]
    fn class_get_declared_method_and_method_invoke_execute_target() {
        let mut vm = reflection_vm(&[
            (
                1,
                // invoke-virtual {v1, v2, v3}, Class.getDeclaredMethod;
                // move-result-object v0; return-object v0
                caller(vec![0x306e, 0x0000, 0x0321, 0x000c, 0x0000, 0x0011], 4, 3),
                reference("Ljava/lang/Class;", "getDeclaredMethod", "(Ljava/lang/String;[Ljava/lang/Class;)Ljava/lang/reflect/Method;"),
            ),
            (
                2,
                // const/4 v0, #0; invoke-virtual {v1, v0, v2}, Method.invoke;
                // move-result-object v0; return-object v0
                caller(vec![0x0012, 0x306e, 0x0001, 0x0201, 0x000c, 0x0000, 0x0011], 3, 2),
                reference("Ljava/lang/reflect/Method;", "invoke", "(Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;"),
            ),
        ]);
        let model_mirror = vm.get_or_create_class_mirror("Ltest/Model;").unwrap();
        let name = vm.heap.allocate_string("add").unwrap();
        // Class[] { int.class, int.class } for add(int, int).
        let int_mirror = vm.get_or_create_class_mirror("I").unwrap();
        let params = vm.heap.allocate_array("[Ljava/lang/Class;", 2).unwrap();
        for index in 0..2 {
            vm.heap.set_array_element(params, index, Value::Object(int_mirror)).unwrap();
        }
        let report = vm.execute_method(
            1,
            &[Value::Object(model_mirror), Value::Object(name), Value::Object(params)],
            32,
        ).expect("getDeclaredMethod should resolve Model.add");
        let method_object = match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => id,
            other => panic!("Expected Method object, got {:?}", other),
        };
        assert_eq!(vm.reflect_string_field(method_object, "__stride_target_name").unwrap(), "add");
        assert_eq!(vm.reflect_string_field(method_object, "__stride_target_proto").unwrap(), "(II)I");
        assert_eq!(vm.reflect_modifiers(method_object).unwrap(), 0x0009);

        // Build the Object[] argument array with boxed Integers and invoke the
        // reflected Method through the second caller method.
        let arguments = vm.heap.allocate_array("[Ljava/lang/Object;", 2).unwrap();
        for (index, value) in [3, 4].into_iter().enumerate() {
            let boxed = vm.heap.allocate_instance("Ljava/lang/Integer;").unwrap();
            vm.heap.set_instance_field(boxed, "value", Value::Int(value)).unwrap();
            vm.heap.set_array_element(arguments, index as i32, Value::Object(boxed)).unwrap();
        }
        let report = vm.execute_method(2, &[Value::Object(method_object), Value::Object(arguments)], 64)
            .expect("Method.invoke should execute Model.add");
        match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(boxed)) => {
                assert_eq!(vm.heap.get(boxed).unwrap().class_descriptor(), "Ljava/lang/Integer;");
                assert_eq!(
                    vm.heap.get_instance_field(boxed, "value").unwrap(),
                    Value::Int(7),
                    "Method.invoke must unbox Integer arguments, execute add(3, 4) and box the result"
                );
            }
            other => panic!("Expected boxed result, got {:?}", other),
        }
    }

    #[test]
    fn method_invoke_rejects_wrong_argument_count_and_missing_targets() {
        let mut vm = reflection_vm(&[(
            1,
            // const/4 v0, #0; invoke-virtual {v1, v0, v2}, Method.invoke;
            // move-result-object v0; return-object v0
            caller(vec![0x0012, 0x306e, 0x0000, 0x0201, 0x000c, 0x0000, 0x0011], 3, 2),
            reference("Ljava/lang/reflect/Method;", "invoke", "(Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;"),
        )]);
        let missing_target = vm.allocate_reflect_method(
            "Ltest/Model;", "subtract", "(II)I", 0x0009,
        ).unwrap();
        let empty_arguments = vm.heap.allocate_array("[Ljava/lang/Object;", 0).unwrap();
        let error = vm.execute_method(1, &[Value::Object(missing_target), Value::Object(empty_arguments)], 32)
            .expect_err("invoking an unresolved reflect target must fail");
        assert!(error.contains("no executable body"), "unexpected error: {}", error);

        let real_target = vm.allocate_reflect_method(
            "Ltest/Model;", "add", "(II)I", 0x0009,
        ).unwrap();
        let too_few = vm.heap.allocate_array("[Ljava/lang/Object;", 1).unwrap();
        let boxed = vm.heap.allocate_instance("Ljava/lang/Integer;").unwrap();
        vm.heap.set_instance_field(boxed, "value", Value::Int(3)).unwrap();
        vm.heap.set_array_element(too_few, 0, Value::Object(boxed)).unwrap();
        let error = vm.execute_method(1, &[Value::Object(real_target), Value::Object(too_few)], 32)
            .expect_err("argument-count mismatch must fail");
        assert!(error.contains("expected 2 arguments"), "unexpected error: {}", error);
    }

    #[test]
    fn class_get_declared_field_and_field_get_set_round_trip() {
        let mut vm = reflection_vm(&[
            (
                1,
                // invoke-virtual {v1, v2}, Field.get;
                // move-result-object v0; return-object v0
                caller(vec![0x206e, 0x0000, 0x0021, 0x000c, 0x0000, 0x0011], 3, 2),
                reference("Ljava/lang/reflect/Field;", "get", "(Ljava/lang/Object;)Ljava/lang/Object;"),
            ),
            (
                2,
                // invoke-virtual {v1, v2, v3}, Field.set; return-void
                MethodCode {
                    class_descriptor: "Ltest/Caller;".into(),
                    name: "writeField".into(),
                    prototype: "(Ljava/lang/reflect/Field;Ljava/lang/Object;Ljava/lang/Object;)V".into(),
                    code_units: vec![0x306e, 0x0001, 0x0321, 0x000e],
                    registers_size: 4,
                    ins_size: 3,
                    try_blocks: vec![],
                },
                MethodReference {
                    method_index: 1,
                    class_descriptor: "Ljava/lang/reflect/Field;".into(),
                    name: "set".into(),
                    prototype: "(Ljava/lang/Object;Ljava/lang/Object;)V".into(),
                },
            ),
        ]);
        let instance = vm.heap.allocate_instance("Ltest/Model;").unwrap();
        vm.heap.set_instance_field(instance, "score", Value::Int(41)).unwrap();
        let field = vm.allocate_reflect_field("Ltest/Model;", "score", "I", 0x0001, false).unwrap();
        let report = vm.execute_method(1, &[Value::Object(field), Value::Object(instance)], 16)
            .expect("Field.get should read the instance field");
        match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(boxed)) => {
                assert_eq!(vm.heap.get_instance_field(boxed, "value").unwrap(), Value::Int(41));
            }
            other => panic!("Expected boxed field value, got {:?}", other),
        }

        // Field.set writes through the reflected metadata.
        let replacement = vm.heap.allocate_instance("Ljava/lang/Integer;").unwrap();
        vm.heap.set_instance_field(replacement, "value", Value::Int(99)).unwrap();
        vm.execute_method(2, &[Value::Object(field), Value::Object(instance), Value::Object(replacement)], 16)
            .expect("Field.set should write the instance field");
        assert_eq!(vm.heap.get_instance_field(instance, "score").unwrap(), Value::Int(99));
    }

    #[test]
    fn class_new_instance_allocates_and_runs_no_arg_constructor() {
        let mut vm = reflection_vm(&[(
            1,
            // invoke-virtual {v1}, Class.newInstance;
            // move-result-object v0; return-object v0
            caller(vec![0x106e, 0x0000, 0x0001, 0x000c, 0x0000, 0x0011], 2, 1),
            reference("Ljava/lang/Class;", "newInstance", "()Ljava/lang/Object;"),
        )]);
        let model_mirror = vm.get_or_create_class_mirror("Ltest/Model;").unwrap();
        let report = vm.execute_method(1, &[Value::Object(model_mirror)], 32)
            .expect("Class.newInstance should allocate Model and run <init>");
        match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(instance)) => {
                assert_eq!(vm.heap.get(instance).unwrap().class_descriptor(), "Ltest/Model;");
                assert_eq!(
                    vm.heap.get_instance_field(instance, "constructed").unwrap(),
                    Value::Int(7),
                    "the constructor body must have executed through the interpreter"
                );
            }
            other => panic!("Expected constructed instance, got {:?}", other),
        }
    }

    #[test]
    fn modifier_checks_decode_access_flag_bits() {
        let mut vm = reflection_vm(&[(
            1,
            // invoke-static {v1}, Modifier.isPublic; move-result v0; return v0
            caller(vec![0x1071, 0x0000, 0x0001, 0x000a, 0x0000, 0x000f, 0x0000], 2, 1),
            reference("Ljava/lang/reflect/Modifier;", "isPublic", "(I)Z"),
        )]);
        for (modifiers, expected) in [(0x0009i32, 1i32), (0x0002, 0), (0x0012, 0)] {
            let report = vm.execute_method(1, &[Value::Int(modifiers)], 16).unwrap();
            match report.stop_reason {
                ExecutionStopReason::ReturnedValue(Value::Int(value)) => assert_eq!(value, expected),
                other => panic!("Modifier.isPublic failed: {:?}", other),
            }
        }
    }

    #[test]
    fn reflect_missing_method_reports_nosuchmethod_exception() {
        let mut vm = reflection_vm(&[(
            1,
            // invoke-virtual {v1, v2, v3}, Class.getDeclaredMethod;
            // move-result-object v0; return-object v0
            caller(vec![0x306e, 0x0000, 0x0321, 0x000c, 0x0000, 0x0011], 4, 3),
            reference("Ljava/lang/Class;", "getDeclaredMethod", "(Ljava/lang/String;[Ljava/lang/Class;)Ljava/lang/reflect/Method;"),
        )]);
        let model_mirror = vm.get_or_create_class_mirror("Ltest/Model;").unwrap();
        let name = vm.heap.allocate_string("subtract").unwrap();
        let empty_params = vm.heap.allocate_array("[Ljava/lang/Class;", 0).unwrap();
        // Missing reflective methods fail as catchable guest NoSuchMethodException
        // reports (unwinding like a `throw`) so API-level compat shims can catch
        // them and pick fallback implementations.
        let report = vm.execute_method(
            1,
            &[Value::Object(model_mirror), Value::Object(name), Value::Object(empty_params)],
            32,
        ).expect("missing reflected methods must complete as a guest exception");
        match report.stop_reason {
            ExecutionStopReason::UncaughtException(exception) => {
                assert_eq!(exception.class_descriptor, "Ljava/lang/NoSuchMethodException;");
                assert!(exception.message.unwrap().contains("NoSuchMethodException"));
            }
            other => panic!("missing reflected method must raise NoSuchMethodException, got {:?}", other),
        }
    }

    #[test]
    fn dispatch_caches_survive_across_vm_instances() {
        // AndroidRuntime creates one short-lived VM per guest callback, and
        // every VM attaches the SAME Arc'd DEX inventory slices, so cache keys
        // (table pointer + method index) are stable across instances. This
        // fixture mimics two consecutive event dispatches over shared tables.
        let mut hierarchy_setup = || {
            let mut hierarchy = ClassHierarchy::new();
            let mut worker = crate::hierarchy::RuntimeClass::new("Ltest/Worker;", Some("Ljava/lang/Object;"));
            worker.register_method_with_flags("value", "()I", 2, false, 0x0001);
            hierarchy.register_class(worker);
            hierarchy
        };
        let methods = HashMap::from([
            (
                1u32,
                MethodCode {
                    class_descriptor: "Ltest/Caller;".into(),
                    name: "call".into(),
                    prototype: "(Ltest/Worker;)I".into(),
                    // invoke-virtual {v1}, Worker.value; move-result v0; return v0
                    code_units: vec![0x106e, 0x0000, 0x0001, 0x000a, 0x0000, 0x000f, 0x0000],
                    registers_size: 2,
                    ins_size: 1,
                    try_blocks: vec![],
                },
            ),
            (
                2u32,
                MethodCode {
                    class_descriptor: "Ltest/Worker;".into(),
                    name: "value".into(),
                    prototype: "()I".into(),
                    // const/4 v0, #7; return v0
                    code_units: vec![0x7012, 0x000f, 0x0000],
                    registers_size: 2,
                    ins_size: 1,
                    try_blocks: vec![],
                },
            ),
        ]);
        let references = vec![MethodReference {
            method_index: 0,
            class_descriptor: "Ltest/Worker;".into(),
            name: "value".into(),
            prototype: "()I".into(),
        }];
        let lookup = HashMap::from([(("Ltest/Worker;".to_string(), "value".to_string(), "()I".to_string()), 2u32)]);
        // Share the DEX tables across both VM instances exactly like the
        // launcher shares Arc'd inventory slices.
        let references: &'static [MethodReference] = Box::leak(references.into_boxed_slice());
        let lookup: &'static HashMap<(String, String, String), u32> = Box::leak(Box::new(lookup));
        let methods: &'static HashMap<u32, MethodCode> = Box::leak(Box::new(methods));
        let table_key = references.as_ptr() as usize;

        // First "event dispatch" VM.
        let mut heap = ManagedHeap::default();
        let mut hierarchy = hierarchy_setup();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let worker_object = heap.allocate_instance("Ltest/Worker;").unwrap();
        let mut first = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, methods, &[]);
        first.attach_method_resolver(references, lookup);
        let report = first.execute_method(1, &[Value::Object(worker_object)], 32).unwrap();
        assert!(matches!(report.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(7))));
        let caches = first.take_dispatch_caches();
        drop(first);
        assert!(
            caches.resolved_methods.contains_key(&(table_key, 0)),
            "the first VM must have cached the resolved method reference"
        );
        assert!(
            !caches.validated_invokes.is_empty(),
            "the first VM must have proven the invoke site against the linked class"
        );

        // Second "event dispatch" VM over the same shared tables.
        let mut heap = ManagedHeap::default();
        let mut hierarchy = hierarchy_setup();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let worker_object = heap.allocate_instance("Ltest/Worker;").unwrap();
        let mut second = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, methods, &[]);
        second.attach_method_resolver(references, lookup);
        second.restore_dispatch_caches(caches);
        let report = second.execute_method(1, &[Value::Object(worker_object)], 32).unwrap();
        assert!(matches!(report.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(7))));
        let taken = second.take_dispatch_caches();
        assert!(
            taken.resolved_methods.contains_key(&(table_key, 0)),
            "the second VM must keep the carried-over resolution under the shared table key"
        );
        assert!(
            !taken.validated_invokes.is_empty(),
            "the carried invoke-site validation must survive the round trip"
        );
    }
    #[test]
    fn class_for_name_failure_is_catchable_class_not_found() {
        // try { Class.forName("no.Such.Class") } catch (ClassNotFoundException) { return 1; } return 0;
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let body = MethodCode {
            class_descriptor: "Ltest/Reflective;".into(),
            name: "probe".into(),
            prototype: "(Ljava/lang/String;)I".into(),
            // pc0: invoke-static {v0}, Class.forName
            // pc3: move-result-object v1
            // pc4: const/4 v0, #0
            // pc5: return v0
            // pc6: const/4 v0, #1   <- catch handler
            // pc7: return v0
            code_units: vec![
                0x1071, 0x0000, 0x0001,
                0x010c,
                0x0012,
                0x000f,
                0x1012,
                0x000f,
            ],
            registers_size: 2,
            ins_size: 1,
            try_blocks: vec![TryBlock {
                start_pc: 0,
                end_pc: 3,
                handlers: vec![crate::exceptions::CatchHandler {
                    catch_type: Some("Ljava/lang/ClassNotFoundException;".into()),
                    target_pc: 6,
                }],
            }],
        };
        let method_map: HashMap<u32, MethodCode> = [(1u32, body)].into_iter().collect();
        let references = vec![reference("Ljava/lang/Class;", "forName", "(Ljava/lang/String;)Ljava/lang/Class;")];
        let lookup: HashMap<(String, String, String), u32> = HashMap::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &method_map, &[]);
        vm.attach_method_resolver(&references, &lookup);
        let name = vm.heap.allocate_string("no.Such.Class").unwrap();
        let report = vm.execute_method(1, &[Value::Object(name)], 64).expect("forName probe");
        match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Int(1)) => {}
            other => panic!("ClassNotFoundException should be caught by the handler, got {:?}", other),
        }
        // Without a covering handler the same failure unwinds as a guest
        // ClassNotFoundException instead of a hard interpreter error.
        let mut body_uncaught = MethodCode {
            try_blocks: vec![],
            ..method_map.get(&1).unwrap().clone()
        };
        body_uncaught.code_units = vec![0x1071, 0x0000, 0x0001, 0x010c, 0x000f];
        body_uncaught.prototype = "(Ljava/lang/String;)Ljava/lang/Class;".into();
        let method_map2: HashMap<u32, MethodCode> = [(2u32, body_uncaught)].into_iter().collect();
        let references2 = vec![reference("Ljava/lang/Class;", "forName", "(Ljava/lang/String;)Ljava/lang/Class;")];
        let mut vm2 = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &method_map2, &[]);
        let empty_lookup: HashMap<(String, String, String), u32> = HashMap::new();
        vm2.attach_method_resolver(&references2, &empty_lookup);
        let name2 = vm2.heap.allocate_string("also.Missing").unwrap();
        let report2 = vm2.execute_method(2, &[Value::Object(name2)], 64).expect("forName probe 2");
        match report2.stop_reason {
            ExecutionStopReason::UncaughtException(exception) => {
                assert_eq!(exception.class_descriptor, "Ljava/lang/ClassNotFoundException;");
            }
            other => panic!("expected an uncaught ClassNotFoundException, got {:?}", other),
        }
    }

    #[test]
    fn collections_synchronized_family_returns_backing_collection() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let body = MethodCode {
            class_descriptor: "Ltest/Collections;".into(),
            name: "wrap".into(),
            prototype: "(Ljava/util/Map;)Ljava/util/Map;".into(),
            // invoke-static {v1}, Collections.synchronizedMap; move-result-object v0; return-object v0
            code_units: vec![0x1071, 0x0000, 0x0001, 0x000c, 0x0011],
            registers_size: 2,
            ins_size: 1,
            try_blocks: vec![],
        };
        let method_map: HashMap<u32, MethodCode> = [(1u32, body)].into_iter().collect();
        let references = vec![reference(
            "Ljava/util/Collections;",
            "synchronizedMap",
            "(Ljava/util/Map;)Ljava/util/Map;",
        )];
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &method_map, &[]);
        let empty_lookup: HashMap<(String, String, String), u32> = HashMap::new();
        vm.attach_method_resolver(&references, &empty_lookup);
        let map = vm.heap.allocate_instance("Ljava/util/LinkedHashMap;").unwrap();
        let report = vm.execute_method(1, &[Value::Object(map)], 16).expect("synchronizedMap");
        match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(returned)) => {
                assert_eq!(returned, map, "single-threaded runtime returns the backing map itself");
            }
            other => panic!("synchronizedMap should pass the map through, got {:?}", other),
        }
    }

    #[test]
    fn unsafe_singleton_reflection_and_compare_and_swap_round_trip() {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut atom = crate::hierarchy::RuntimeClass::new("Ltest/Atom;", Some("Ljava/lang/Object;"));
        atom.fields.insert("_state$volatile".into(), stride_dex_inspector::classes::FieldDefinition {
            field_index: 0,
            name: "_state$volatile".into(),
            field_type: "Ljava/lang/Object;".into(),
            access_flags: 0x0002,
            is_static: false,
            initial_int_value: None,
        });
        hierarchy.register_class(atom);
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();

        // Caller 1: theUnsafe through reflection:
        //   Class.getDeclaredField("theUnsafe") -> Field.get(null) -> Unsafe instance.
        let reflective = MethodCode {
            class_descriptor: "Ltest/UnsafeUser;".into(),
            name: "acquire".into(),
            prototype: "(Ljava/lang/Class;Ljava/lang/String;)Ljava/lang/Object;".into(),
            // Incoming args land in the highest registers: v2 = Class mirror,
            // v3 = field-name string (registers_size 4, ins 2).
            // pc0: invoke-virtual {v2, v3}, Class.getDeclaredField
            // pc3: move-result-object v0
            // pc4: invoke-virtual {v0, v1}, Field.get(null)
            // pc7: move-result-object v0
            // pc8: return-object v0
            code_units: vec![
                0x206e, 0x0000, 0x0032,
                0x000c,
                0x206e, 0x0001, 0x0010,
                0x000c,
                0x0011,
            ],
            registers_size: 4,
            ins_size: 2,
            try_blocks: vec![],
        };
        // Caller 2: compareAndSwapObject {unsafe, atom, offset, expect, update}.
        let cas = MethodCode {
            class_descriptor: "Ltest/UnsafeUser;".into(),
            name: "cas".into(),
            prototype: "(Lsun/misc/Unsafe;Ltest/Atom;JLjava/lang/Object;Ljava/lang/Object;)Z".into(),
            // pc0: invoke-virtual/range {v0..v5}, Unsafe.compareAndSwapObject
            // pc3: move-result v0
            // pc4: return v0
            code_units: vec![0x0674, 0x0002, 0x0000, 0x000a, 0x000f],
            registers_size: 6,
            ins_size: 6,
            try_blocks: vec![],
        };
        let method_map: HashMap<u32, MethodCode> = [
            (1u32, reflective),
            (2u32, cas),
        ].into_iter().collect();
        let references = vec![
            reference("Ljava/lang/Class;", "getDeclaredField", "(Ljava/lang/String;)Ljava/lang/reflect/Field;"),
            reference("Ljava/lang/reflect/Field;", "get", "(Ljava/lang/Object;)Ljava/lang/Object;"),
            reference("Lsun/misc/Unsafe;", "compareAndSwapObject", "(Ljava/lang/Object;JLjava/lang/Object;Ljava/lang/Object;)Z"),
        ];
        let lookup: HashMap<(String, String, String), u32> = HashMap::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &method_map, &[]);
        vm.attach_method_resolver(&references, &lookup);

        // 1. Reflective theUnsafe read returns a stable Unsafe singleton.
        let unsafe_mirror = vm.get_or_create_class_mirror("Lsun/misc/Unsafe;").unwrap();
        let field_name = vm.heap.allocate_string("theUnsafe").unwrap();
        let report = vm.execute_method(1, &[Value::Object(unsafe_mirror), Value::Object(field_name)], 64)
            .expect("theUnsafe reflection");
        let unsafe_id = match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => id,
            other => panic!("theUnsafe reflection failed: {:?}", other),
        };
        assert_ne!(unsafe_id, 0);
        assert_eq!(
            vm.heap.get(unsafe_id).unwrap().class_descriptor(),
            "Lsun/misc/Unsafe;",
            "theUnsafe must be a sun.misc.Unsafe instance"
        );
        let report_again = vm.execute_method(1, &[Value::Object(unsafe_mirror), Value::Object(field_name)], 64)
            .expect("theUnsafe reflection again");
        match report_again.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => {
                assert_eq!(id, unsafe_id, "theUnsafe identity must be stable");
            }
            other => panic!("theUnsafe reflection retry failed: {:?}", other),
        }

        // 2. CAS round trip over the atom's _state$volatile field.
        let atom = vm.heap.allocate_instance("Ltest/Atom;").unwrap();
        let initial = vm.heap.allocate_string("initial").unwrap();
        vm.heap.set_instance_field(atom, "_state$volatile", Value::Object(initial)).unwrap();
        let expect = Value::Object(initial);
        let update = Value::Null;
        let offset = Value::Long(ArtVm::unsafe_instance_offset("_state$volatile"));
        let arguments = [Value::Object(unsafe_id), Value::Object(atom), offset, expect, update.clone()];
        let report = vm.execute_method(2, &arguments, 64).expect("compareAndSwapObject");
        match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Int(1)) => {}
            other => panic!("first CAS with the matching expect must succeed: {:?}", other),
        }
        assert!(matches!(
            vm.heap.get_instance_field(atom, "_state$volatile").unwrap(),
            Value::Null | Value::Object(0)
        ), "CAS must store the update value");
        // Second CAS with the stale expectation fails and leaves the field alone.
        let stale = Value::Object(initial);
        let arguments = [Value::Object(unsafe_id), Value::Object(atom), offset, stale, Value::Null];
        let report = vm.execute_method(2, &arguments, 64).expect("compareAndSwapObject retry");
        match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Int(0)) => {}
            other => panic!("stale CAS must fail: {:?}", other),
        }
    }

    #[test]
    fn dangling_void_method_completes_as_warned_noop() {
        // R8 leaves `()V` references that no class declares (dead-code calls).
        // Receiver chains: (a) through a stripped superclass named by the target,
        // (b) an unrelated delegate chain. Both must complete as no-ops.
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        hierarchy.register_class(crate::hierarchy::RuntimeClass::new(
            "Ltest/GapSub;",
            Some("Landroid/support/v7/app/g;"), // superclass stripped from the DEX
        ));
        hierarchy.register_class(crate::hierarchy::RuntimeClass::new(
            "Ltest/Delegate;",
            Some("Landroid/os/Handler;"),
        ));
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let body = MethodCode {
            class_descriptor: "Ltest/Compat;".into(),
            name: "call".into(),
            prototype: "(Ljava/lang/Object;)V".into(),
            // pc0: invoke-virtual {v0}, Landroid/support/v7/app/g;->i()V
            // pc3: return-void
            code_units: vec![0x106e, 0x0000, 0x0000, 0x000e],
            registers_size: 1,
            ins_size: 1,
            try_blocks: vec![],
        };
        let method_map: HashMap<u32, MethodCode> = [(1u32, body)].into_iter().collect();
        let references = vec![reference("Landroid/support/v7/app/g;", "i", "()V")];
        let empty_lookup: HashMap<(String, String, String), u32> = HashMap::new();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &method_map, &[]);
        vm.attach_method_resolver(&references, &empty_lookup);
        for receiver_class in ["Ltest/GapSub;", "Ltest/Delegate;"] {
            let receiver = vm.heap.allocate_instance(receiver_class).unwrap();
            let report = vm.execute_method(1, &[Value::Object(receiver)], 64)
                .unwrap_or_else(|error| panic!("{receiver_class} invoke must not fail: {error}"));
            match report.stop_reason {
                ExecutionStopReason::ReturnedVoid => {}
                other => panic!("{receiver_class} dangling invoke should no-op, got {:?}", other),
            }
        }
    }

}


/// B1 coverage: the DEX 038+ dynamic-linkage opcodes — const-method-handle,
/// const-method-type, invoke-polymorphic[/range], invoke-custom[/range] with the
/// two bridged bootstraps (StringConcatFactory, LambdaMetafactory) — plus the
/// fail-closed paths (field handles, unknown bootstraps).
#[cfg(test)]
mod dynamic_linkage_tests {
    use super::*;
    use std::collections::HashMap;
    use stride_dex_inspector::linkage::MethodHandleKind;

    fn handle(kind: MethodHandleKind, class: &str, name: &str, signature: &str) -> ResolvedMethodHandle {
        ResolvedMethodHandle { index: 0, kind, class: class.into(), name: name.into(), signature: signature.into() }
    }

    fn concat_bootstrap(make_concat_with_constants: bool) -> ResolvedMethodHandle {
        handle(
            MethodHandleKind::InvokeStatic,
            "Ljava/lang/invoke/StringConcatFactory;",
            if make_concat_with_constants { "makeConcatWithConstants" } else { "makeConcat" },
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/CallSite;",
        )
    }

    /// Runs `entry` in a VM built from the given methods, lookup, and linkage
    /// tables. `receiver_class` pre-allocates one instance on the same heap the
    /// VM uses, so tests can pass a receiver as the entry method's argument.
    fn run_with_linkage(
        methods: &[(u32, &str, &str, &str, Vec<u16>, usize, usize)],
        lookup: Vec<((String, String, String), u32)>,
        proto_references: Vec<String>,
        method_handles: Vec<ResolvedMethodHandle>,
        call_sites: Vec<ResolvedCallSite>,
        receiver_class: Option<&str>,
        entry: u32,
        args: &[Value],
        step_limit: usize,
    ) -> (ManagedHeap, Result<InterpreterReport, String>) {
        let extra_strings: Vec<String> = Vec::new();
        run_with_strings(
            methods, lookup, proto_references, method_handles, call_sites,
            receiver_class, entry, args, step_limit, extra_strings)
    }

    /// Same as `run_with_linkage` but with a DEX string table for const-string.
    #[allow(clippy::too_many_arguments)]
    fn run_with_strings(
        methods: &[(u32, &str, &str, &str, Vec<u16>, usize, usize)],
        lookup: Vec<((String, String, String), u32)>,
        proto_references: Vec<String>,
        method_handles: Vec<ResolvedMethodHandle>,
        call_sites: Vec<ResolvedCallSite>,
        receiver_class: Option<&str>,
        entry: u32,
        args: &[Value],
        step_limit: usize,
        extra_strings: Vec<String>,
    ) -> (ManagedHeap, Result<InterpreterReport, String>) {
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let receiver = receiver_class.map(|class| heap.allocate_instance(class).unwrap());
        let method_map: HashMap<u32, MethodCode> = methods.iter().map(|(id, class, name, proto, units, regs, ins)| (
            *id,
            MethodCode {
                class_descriptor: class.to_string(),
                name: name.to_string(),
                prototype: proto.to_string(),
                code_units: units.clone(),
                registers_size: *regs,
                ins_size: *ins,
                try_blocks: vec![],
            },
        )).collect();
        let references: Vec<MethodReference> = methods.iter().map(|(id, class, name, proto, _, _, _)| (
            MethodReference {
                method_index: *id,
                class_descriptor: class.to_string(),
                name: name.to_string(),
                prototype: proto.to_string(),
            })).collect();
        let _ = &mut hierarchy;
        let _ = &mut monitors;
        let _ = &mut jni;
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &method_map, &[]);
        let lookup_map: HashMap<(String, String, String), u32> = lookup.into_iter().collect();
        vm.attach_method_resolver(&references, &lookup_map);
        let inventory = ClassInventory {
            classes: vec![],
            method_references: references.clone(),
            field_references: vec![],
            strings: extra_strings,
            type_descriptors: vec![],
            proto_references,
            method_handles,
            call_sites,
        };
        let shared: Vec<Arc<ClassInventory>> = vec![Arc::new(inventory)];
        let method_dex_indices: HashMap<u32, usize> =
            methods.iter().map(|(id, _, _, _, _, _, _)| (*id, 0usize)).collect();
        vm.attach_multi_dex_metadata(&shared, &method_dex_indices);
        let arguments: Vec<Value> = match receiver {
            Some(id) => {
                assert_eq!(args.len(), 0, "receiver_class and args are mutually exclusive");
                vec![Value::Object(id)]
            }
            None => args.to_vec(),
        };
        let result = vm.execute_method(entry, &arguments, step_limit);
        (heap, result)
    }

    #[test]
    fn invoke_polymorphic_calls_a_static_target_through_a_method_handle() {
        // main (id 1): v1 = 6; v0 = handle; invoke-polymorphic {v0, v1}; move-result v0.
        let main_units = vec![
            0x6112, // const/4 v1, #6
            0x00fe, 0x0000, // const-method-handle v0, handle@0
            0x20fa, 0x0000, 0x0000, 0x0010, // invoke-polymorphic {v0, v1}, meth@0, proto@0
            0x000a, // move-result v0
            0x000f, // return v0
        ];
        let (_, result) = run_with_linkage(
            &[
                (1, "Lmain/Main;", "run", "()I", main_units, 3, 0),
                (2, "Lmain/Helper;", "square", "(I)I", vec![0x0192, 0x0101, 0x010f], 2, 1),
            ],
            vec![(("Lmain/Helper;".into(), "square".into(), "(I)I".into()), 2)],
            vec!["(I)I".into()],
            vec![handle(MethodHandleKind::InvokeStatic, "Lmain/Helper;", "square", "(I)I")],
            vec![],
            None,
            1,
            &[],
            64,
        );
        let report = result.expect("main runs");
        assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(36)), "{:?}", report);
    }

    #[test]
    fn invoke_polymorphic_range_dispatches_an_instance_target() {
        // The entry method receives the receiver as its own argument in v1.
        let main_units = vec![
            0x00fe, 0x0000, // const-method-handle v0, handle@0
            0x02fb, 0x0000, 0x0000, 0x0000, // invoke-polymorphic/range {v0, v1}, proto@0
            0x010c, // move-result-object v1
            0x0111, // return-object v1
        ];
        let (heap, result) = run_with_linkage(
            &[
                (1, "Lmain/Main;", "run", "(Lmain/Calc;)Lmain/Calc;", main_units, 2, 1),
                (2, "Lmain/Calc;", "same", "()Lmain/Calc;", vec![0x0011], 1, 1),
            ],
            vec![(("Lmain/Calc;".into(), "same".into(), "()Lmain/Calc;".into()), 2)],
            vec!["()Lmain/Calc;".into()],
            vec![handle(MethodHandleKind::InvokeInstance, "Lmain/Calc;", "same", "()Lmain/Calc;")],
            vec![],
            Some("Lmain/Calc;"),
            1,
            &[],
            64,
        );
        let report = result.expect("main runs");
        match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => {
                assert_eq!(heap.get(id).unwrap().class_descriptor(), "Lmain/Calc;",
                    "the instance handle returned the receiver itself");
            }
            other => panic!("expected the receiver object back, got {:?}", other),
        }
    }

    #[test]
    fn const_method_type_boxes_a_resolvable_method_type_object() {
        let main_units = vec![
            0x00ff, 0x0000, // const-method-type v0, proto@0
            0x0011, // return-object v0
        ];
        let (heap, result) = run_with_linkage(
            &[(1, "Lmain/Main;", "proto", "()Ljava/lang/invoke/MethodType;", main_units, 1, 0)],
            vec![],
            vec!["(Ljava/lang/String;I)V".into()],
            vec![],
            vec![],
            None,
            1,
            &[],
            32,
        );
        let report = result.expect("main runs");
        match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => {
                assert_eq!(heap.get(id).unwrap().class_descriptor(), "Ljava/lang/invoke/MethodType;");
                let proto_string = heap.get_instance_field(id, "__stride_target_proto").unwrap()
                    .as_object().filter(|id| *id != 0).expect("proto field boxed");
                assert_eq!(heap.get_string(proto_string).unwrap(), "(Ljava/lang/String;I)V");
            }
            other => panic!("expected a boxed MethodType, got {:?}", other),
        }
    }

    #[test]
    fn invoke_custom_string_concat_factory_builds_the_recipe() {
        let main_units = vec![
            0x0013, 42, // const/16 v0, #42
            0x011a, 0x0000, // const-string v1, string@0 (heap string id comes from strings[0])
            0x20fc, 0x0000, 0x0010, // invoke-custom {v0, v1}, site@0
            0x000c, // move-result-object v0
            0x0011, // return-object v0
        ];
        let (heap, result) = run_with_strings(
            &[(1, "Lmain/Main;", "build", "()Ljava/lang/String;", main_units, 2, 0)],
            vec![],
            vec![],
            vec![],
            vec![ResolvedCallSite {
                index: 0,
                bootstrap: concat_bootstrap(true),
                method_type: "(ILjava/lang/String;)Ljava/lang/String;".into(),
                arguments: vec![
                    BootstrapValue::String("A\u{1}\u{1}B\u{2}C".into()),
                    BootstrapValue::String("K".into()),
                ],
            }],
            None,
            1,
            &[],
            64,
            vec!["s-text".into()],
        );
        let report = result.expect("concat runs");
        match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => {
                assert_eq!(heap.get_string(id).unwrap(), "A42s-textBKC",
                    "recipe slots in order: int 42, String operand, then constant K");
            }
            other => panic!("expected the concatenated string, got {:?}", other),
        }
    }

    #[test]
    fn invoke_custom_lambda_metafactory_invokes_the_implementation_method() {
        let main_units = vec![
            0x3012, // const/4 v0, #3
            0x4112, // const/4 v1, #4
            0x20fc, 0x0000, 0x0010, // invoke-custom {v0, v1}, site@0
            0x000a, // move-result v0
            0x000f, // return v0
        ];
        let impl_handle = handle(MethodHandleKind::InvokeStatic, "Lmain/Math;", "add", "(II)I");
        let (_, result) = run_with_linkage(
            &[
                (1, "Lmain/Main;", "run", "()I", main_units, 2, 0),
                (2, "Lmain/Math;", "add", "(II)I", vec![0x0290, 0x0302, 0x020f], 4, 2),
            ],
            vec![(("Lmain/Math;".into(), "add".into(), "(II)I".into()), 2)],
            vec![],
            vec![],
            vec![ResolvedCallSite {
                index: 0,
                bootstrap: handle(
                    MethodHandleKind::InvokeStatic,
                    "Ljava/lang/invoke/LambdaMetafactory;",
                    "metafactory",
                    "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/CallSite;".into(),
                ),
                method_type: "(II)I".into(),
                arguments: vec![
                    BootstrapValue::MethodType("(II)I".into()),
                    BootstrapValue::MethodHandle(impl_handle),
                    BootstrapValue::MethodType("(II)I".into()),
                ],
            }],
            None,
            1,
            &[],
            64,
        );
        let report = result.expect("lambda runs");
        assert_eq!(report.stop_reason, ExecutionStopReason::ReturnedValue(Value::Int(7)), "{:?}", report);
    }

    #[test]
    fn unknown_bootstrap_and_field_handles_fail_closed_with_exact_diagnostics() {
        // Unknown bootstrap: the error must name owner, method and call site.
        let (_, result) = run_with_linkage(
            &[(1, "Lmain/Main;", "run", "()V", vec![0x10fc, 0x0000, 0x0000], 1, 0)],
            vec![],
            vec![],
            vec![],
            vec![ResolvedCallSite {
                index: 0,
                bootstrap: handle(MethodHandleKind::InvokeStatic, "Lcustom/Bridge;", "weave", "(Ljava/lang/Object;)Ljava/lang/Object;"),
                method_type: "(Ljava/lang/Object;)Ljava/lang/Object;".into(),
                arguments: vec![],
            }],
            None,
            1,
            &[],
            64,
        );
        let error = result.unwrap_err();
        assert!(error.contains("Unsupported invoke-custom bootstrap Lcustom/Bridge;->weave"), "{error}");
        assert!(error.contains("call site 0"), "{error}");

        // Field method handles now execute through the real stores (B2);
        // the fail-closed expectation moved to the getter/setter tests above.
    }

    #[test]
    fn invoke_custom_range_concats_dynamic_operands() {
        // invoke-custom/range {v0..v1} with two int constants through makeConcat.
        let main_units = vec![
            0x3012, // const/4 v0, #3
            0x4112, // const/4 v1, #4
            0x02fd, 0x0000, 0x0000, // invoke-custom/range {v0, v1}, site@0
            0x000c, // move-result-object v0
            0x0011, // return-object v0
        ];
        let (heap, result) = run_with_linkage(
            &[(1, "Lmain/Main;", "run", "()Ljava/lang/String;", main_units, 2, 0)],
            vec![],
            vec![],
            vec![],
            vec![ResolvedCallSite {
                index: 0,
                bootstrap: concat_bootstrap(false),
                method_type: "(II)Ljava/lang/String;".into(),
                arguments: vec![],
            }],
            None,
            1,
            &[],
            64,
        );
        let report = result.expect("range concat runs");
        match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => {
                assert_eq!(heap.get_string(id).unwrap(), "34", "makeConcat appends both dynamic operands");
            }
            other => panic!("expected the concatenated string, got {:?}", other),
        }
    }

    // ---- B2: dynamic-linkage follow-ups ----

    #[test]
    fn concat_renders_float_and_double_with_java_text() {
        // v1,v2 = 2.5 (const-wide); v3 = 0.5f bits; concat site \u0001\u0001.
        let double_bits = 2.5_f64.to_bits() as i64;
        let float_bits = 0.5_f32.to_bits() as i32;
        let main_units = vec![
            0x0118,
            (double_bits & 0xffff) as u16,
            ((double_bits >> 16) & 0xffff) as u16,
            ((double_bits >> 32) & 0xffff) as u16,
            ((double_bits >> 48) & 0xffff) as u16,
            0x0314, (float_bits & 0xffff) as u16, ((float_bits >> 16) & 0xffff) as u16,
            0x30fc, 0x0000, 0x0321, // invoke-custom {v1, v2, v3}: site@0; packed A=1,B=2,C=3
            0x040c, // move-result-object v4
            0x0411, // return-object v4
        ];
        let (heap, result) = run_with_strings(
            &[(1, "Lmain/Main;", "render", "()Ljava/lang/String;", main_units, 6, 0)],
            vec![],
            vec![],
            vec![],
            vec![ResolvedCallSite {
                index: 0,
                bootstrap: concat_bootstrap(true),
                method_type: "(DF)Ljava/lang/String;".into(),
                arguments: vec![BootstrapValue::String("\u{1}\u{1}".into())],
            }],
            None,
            1,
            &[],
            64,
            vec![],
        );
        let report = result.expect("concat runs");
        match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => {
                assert_eq!(heap.get_string(id).unwrap(), "2.50.5",
                    "Java Double.toString/Float.toString text for the floating operands");
            }
            other => panic!("expected the concatenated string, got {:?}", other),
        }
    }

    #[test]
    fn field_handle_static_get_reads_the_real_static_store() {
        // const-method-handle v0 <- StaticGet Base.LEVEL:I; polymorphic call
        // boxes like java.lang.reflect.Field.get does.
        let units = vec![
            0x00fe, 0x0000, // const-method-handle v0, handle@0 (StaticGet)
            0x10fa, 0x0000, 0x0000, 0x0000, // invoke-polymorphic {v0} (45cc 4 units)
            0x010c, // move-result-object v1
            0x0111, // return-object v1
        ];
        let (heap, result) = run_with_linkage(
            &[(1, "Lmain/Main;", "get", "()Ljava/lang/Object;", units, 2, 0)],
            vec![],
            vec!["()Ljava/lang/Object;".into()],
            vec![handle(MethodHandleKind::StaticGet, "Lmain/Base;", "LEVEL", "I")],
            vec![],
            None,
            1,
            &[],
            64,
        );
        let report = result.expect("static get runs");
        match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => {
                assert_eq!(heap.get(id).unwrap().class_descriptor(), "Ljava/lang/Integer;");
                assert_eq!(heap.get_instance_field(id, "value").unwrap().as_int(), 0,
                    "the static store starts at 0 and boxes through the handle");
            }
            other => panic!("expected the boxed static value, got {:?}", other),
        }
    }

    #[test]
    fn field_handle_instance_get_reads_the_real_field() {
        // InstanceGet on the receiver's "count" field through the same store
        // iget uses; boxed like Field.get.
        let get_units = vec![
            0x00fe, 0x0000, // const-method-handle v0, handle@0 (InstanceGet)
            0x20fa, 0x0000, 0x0000, 0x0010, // invoke-polymorphic {v0, v1}: packed A=0,B=1
            0x000c, // move-result-object v0
            0x0011, // return-object v0
        ];
        let (heap, result) = run_with_linkage(
            &[(1, "Lmain/Main;", "get", "(Lmain/Main;)Ljava/lang/Object;", get_units, 2, 1)],
            vec![],
            vec!["(Ljava/lang/Object;)Ljava/lang/Object;".into()],
            vec![handle(MethodHandleKind::InstanceGet, "Lmain/Main;", "count", "I")],
            vec![],
            Some("Lmain/Main;"),
            1,
            &[],
            64,
        );
        let report = result.expect("instance get runs");
        match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Object(id)) => {
                assert_eq!(heap.get(id).unwrap().class_descriptor(), "Ljava/lang/Integer;");
                assert_eq!(heap.get_instance_field(id, "value").unwrap().as_int(), 0,
                    "instance field starts at 0 through the handle");
            }
            other => panic!("expected the boxed instance value, got {:?}", other),
        }
    }

    #[test]
    fn as_type_narrows_and_widens_between_primitives() {
        // Handle target: Calc.double(I)I, called as (J)J: 7L -> 7I, 14I -> 14J.
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let calc = MethodCode {
            class_descriptor: "Lmain/Calc;".into(),
            name: "double".into(),
            prototype: "(I)I".into(),
            // add-int v1, v1, v1 ; return v1  (incoming arg sits in v1: ins_size 1 of 2)
            code_units: vec![0x0190, 0x0101, 0x010f],
            registers_size: 2,
            ins_size: 1,
            try_blocks: vec![],
        };
        let main = MethodCode {
            class_descriptor: "Lmain/Main;".into(),
            name: "run".into(),
            prototype: "()J".into(),
            code_units: vec![
                0x0116, 0x0007, // const-wide/16 v1, #7
                0x00fe, 0x0000, // const-method-handle v0, handle@0
                0x30fa, 0x0000, 0x0000, 0x0210, // invoke-polymorphic {v0, v1, v2}: handle v0, long v1..v2
                0x020b, // move-result-wide v2
                0x0210, // return-wide v2
            ],
            registers_size: 4,
            ins_size: 0,
            try_blocks: vec![],
        };
        let method_map: HashMap<u32, MethodCode> =
            [(1u32, main), (2u32, calc)].into_iter().collect();
        let references = vec![
            MethodReference { method_index: 1, class_descriptor: "Lmain/Main;".into(), name: "run".into(), prototype: "()J".into() },
            MethodReference { method_index: 2, class_descriptor: "Lmain/Calc;".into(), name: "double".into(), prototype: "(I)I".into() },
        ];
        let lookup: HashMap<(String, String, String), u32> = [
            (("Lmain/Main;".to_owned(), "run".to_owned(), "()J".to_owned()), 1u32),
            (("Lmain/Calc;".to_owned(), "double".to_owned(), "(I)I".to_owned()), 2u32),
        ].into_iter().collect();
        let mut vm = ArtVm::new(&mut heap, &mut hierarchy, &mut monitors, &mut jni, &method_map, &[]);
        vm.attach_method_resolver(&references, &lookup);
        let inventory = ClassInventory {
            classes: vec![],
            method_references: references.clone(),
            field_references: vec![],
            strings: vec![],
            type_descriptors: vec![],
            proto_references: vec!["(J)J".to_owned()],
            method_handles: vec![handle(MethodHandleKind::InvokeStatic, "Lmain/Calc;", "double", "(I)I")],
            call_sites: vec![],
        };
        let shared: Vec<Arc<ClassInventory>> = vec![Arc::new(inventory)];
        let method_dex_indices: HashMap<u32, usize> = [(1u32, 0usize), (2u32, 0usize)].into_iter().collect();
        vm.attach_multi_dex_metadata(&shared, &method_dex_indices);
        let report = vm.execute_method(1, &[], 128).expect("asType run");
        match report.stop_reason {
            ExecutionStopReason::ReturnedValue(Value::Long(value)) => {
                assert_eq!(value, 14, "7L narrows to 7I, doubles to 14I, widens back to 14J");
            }
            other => panic!("expected the widened long result, got {:?}", other),
        }
    }
}
