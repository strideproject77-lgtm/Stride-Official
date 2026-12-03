//! Static framework-API coverage analysis for APK DEX files.
//!
//! Counts every invoke call site that targets a class the app does not ship
//! itself, then classifies each target by how this runtime would serve it. The
//! result ranks missing APIs by how many call sites and apps need them, so work
//! is prioritised by evidence across many apps instead of one failing app.
//!
//! This is a static count of call sites present in the code, not of calls made at
//! runtime, and it does not prove a registered handler behaves correctly.
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use stride_dex_inspector::classes::inspect_classes;
use stride_dex_inspector::{decode_instructions, read_code_item, InstructionKind};

use crate::framework_core::framework_superclass;
use crate::jni::JniNativeRegistry;

/// Classes whose calls the interpreter serves inline, outside the registry, so a
/// missing registry entry here is not by itself a gap (the exact methods are not
/// enumerated; calls on these classes are reported as `Intrinsic`).
const INLINE_CLASSES: &[&str] = &[
    "Ljava/lang/Class;", "Ljava/lang/ClassLoader;", "[Ljava/lang/Object;", "Ljava/lang/Object;",
    "Ljava/lang/reflect/Array;", "Ljava/lang/ref/Reference;", "Ljava/lang/ref/WeakReference;",
    "Ljava/util/ArrayList;", "Ljava/util/HashMap;", "Ljava/util/WeakHashMap;", "Ljava/util/Collections;",
    "Ljava/util/Iterator;", "Ljava/util/LinkedHashMap;", "Ljava/util/HashSet;", "Ljava/util/LinkedHashSet;",
    "Ljava/util/concurrent/CopyOnWriteArrayList;", "Ljava/util/concurrent/CopyOnWriteArraySet;",
    "Ljava/util/concurrent/atomic/AtomicInteger;", "Ljava/util/concurrent/atomic/AtomicReference;",
    "Ljava/util/concurrent/Executors;", "Ljava/lang/Thread;", "Landroid/view/MotionEvent;", "Landroid/os/Bundle;",
];

/// Interfaces and abstract types: the target is chosen by the receiver's runtime
/// class, so a static scan cannot say whether the call works.
const RECEIVER_DISPATCHED: &[&str] = &[
    "Ljava/lang/Iterable;", "Ljava/util/Collection;", "Ljava/util/List;", "Ljava/util/Set;", "Ljava/util/Map;",
    "Ljava/util/Map$Entry;", "Ljava/util/Queue;", "Ljava/util/Deque;", "Ljava/util/SortedMap;",
    "Ljava/lang/CharSequence;", "Ljava/lang/Number;", "Ljava/lang/Comparable;", "Ljava/util/Comparator;",
    "Ljava/lang/Runnable;", "Ljava/util/concurrent/Callable;", "Ljava/lang/AutoCloseable;", "Ljava/io/Closeable;",
    "Ljava/util/AbstractMap;", "Ljava/util/AbstractList;", "Ljava/util/AbstractCollection;", "Ljava/io/OutputStream;",
    "Ljava/io/InputStream;", "Ljava/io/Writer;", "Ljava/io/Reader;", "Ljava/util/RandomAccess;",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Support {
    /// A handler is registered for exactly this class, name and prototype.
    Registered,
    /// A handler exists on a framework superclass of the named class.
    Inherited,
    /// The class is served by interpreter intrinsics; the method is not verified.
    Intrinsic,
    /// Interface/abstract target resolved by the receiver's concrete class at run
    /// time; coverage depends on the concrete classes, which a static scan cannot see.
    ReceiverDispatched,
    /// Only a handler on an unrelated framework class has the same name and
    /// prototype. The interpreter would use it, but it may be the wrong behaviour.
    FuzzyOnly,
    /// Nothing serves this call.
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageEntry {
    pub class: String,
    pub name: String,
    pub prototype: String,
    pub call_sites: u64,
    pub apps: usize,
    pub support: Support,
}

#[derive(Debug, Clone, Default)]
pub struct CoverageReport {
    pub entries: Vec<CoverageEntry>,
    pub apps: usize,
    pub dex_files: usize,
    pub unreadable_dex_files: usize,
    pub undecodable_methods: usize,
}

fn is_framework_class(descriptor: &str) -> bool {
    ["Ljava/", "Ljavax/", "Landroid/", "Ldalvik/", "Llibcore/", "Lsun/", "Lorg/json/", "Lorg/xml/", "Lorg/w3c/",
        "Lorg/apache/http/", "Ljunit/", "[Ljava/", "[Landroid/"]
        .iter().any(|prefix| descriptor.starts_with(prefix))
}

/// Call-site counts for one app: (class, name, prototype) -> invoke instructions.
fn scan_app(dexes: &[Vec<u8>], report: &mut CoverageReport) -> HashMap<(String, String, String), u64> {
    let mut inventories = Vec::new();
    for bytes in dexes {
        match inspect_classes(bytes) {
            Ok(inventory) => inventories.push((bytes, inventory)),
            Err(_) => report.unreadable_dex_files += 1,
        }
    }
    report.dex_files += dexes.len();
    let app_classes: HashSet<&str> = inventories.iter()
        .flat_map(|(_, inventory)| inventory.classes.iter().map(|class| class.descriptor.as_str())).collect();

    let mut counts: HashMap<(String, String, String), u64> = HashMap::new();
    for (bytes, inventory) in &inventories {
        for class in &inventory.classes {
            for method in class.methods.iter().filter(|method| method.code_offset != 0) {
                let Ok(code) = read_code_item(bytes, method.code_offset) else {
                    report.undecodable_methods += 1;
                    continue;
                };
                let Ok(decoded) = decode_instructions(code.instructions) else {
                    report.undecodable_methods += 1;
                    continue;
                };
                let units: Vec<u16> = code.instructions.chunks_exact(2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect();
                for instruction in decoded.iter().filter(|item| item.kind == InstructionKind::Opcode) {
                    // invoke-{virtual,super,direct,static,interface}[/range]
                    if !matches!(instruction.opcode, 0x6e..=0x72 | 0x74..=0x78) {
                        continue;
                    }
                    let Some(index) = units.get(instruction.code_unit_offset + 1) else { continue };
                    let Some(reference) = inventory.method_references.get(usize::from(*index)) else { continue };
                    if app_classes.contains(reference.class_descriptor.as_str())
                        || !is_framework_class(&reference.class_descriptor)
                    {
                        continue;
                    }
                    *counts.entry((reference.class_descriptor.clone(), reference.name.clone(),
                        reference.prototype.clone())).or_default() += 1;
                }
            }
        }
    }
    counts
}

/// How the given registry would serve a call to `class.name prototype`.
pub fn classify(jni: &JniNativeRegistry, class: &str, name: &str, prototype: &str) -> Support {
    if jni.find(class, name, prototype).is_some() {
        return Support::Registered;
    }
    let mut owner = class;
    for _ in 0..32 {
        let Some(superclass) = framework_superclass(owner) else { break };
        if jni.find(superclass, name, prototype).is_some() {
            return Support::Inherited;
        }
        owner = superclass;
    }
    if INLINE_CLASSES.contains(&class) {
        return Support::Intrinsic;
    }
    if RECEIVER_DISPATCHED.contains(&class) {
        return Support::ReceiverDispatched;
    }
    if jni.find_unique_framework_signature(name, prototype).is_some() {
        return Support::FuzzyOnly;
    }
    Support::Missing
}

/// Analyses apps given as lists of raw DEX files, against `jni`.
pub fn analyze(apps: &[Vec<Vec<u8>>], jni: &JniNativeRegistry) -> CoverageReport {
    let mut report = CoverageReport { apps: apps.len(), ..CoverageReport::default() };
    let mut merged: HashMap<(String, String, String), (u64, usize)> = HashMap::new();
    for dexes in apps {
        for (key, sites) in scan_app(dexes, &mut report) {
            let slot = merged.entry(key).or_default();
            slot.0 += sites;
            slot.1 += 1;
        }
    }
    report.entries = merged.into_iter().map(|((class, name, prototype), (call_sites, apps))| {
        let support = classify(jni, &class, &name, &prototype);
        CoverageEntry { class, name, prototype, call_sites, apps, support }
    }).collect();
    report.entries.sort_by(|left, right| right.apps.cmp(&left.apps)
        .then(right.call_sites.cmp(&left.call_sites))
        .then_with(|| (&left.class, &left.name, &left.prototype).cmp(&(&right.class, &right.name, &right.prototype))));
    report
}

impl CoverageReport {
    pub fn totals(&self) -> HashMap<Support, (usize, u64)> {
        let mut totals: HashMap<Support, (usize, u64)> = HashMap::new();
        for entry in &self.entries {
            let slot = totals.entry(entry.support).or_default();
            slot.0 += 1;
            slot.1 += entry.call_sites;
        }
        totals
    }

    /// Text report: totals per support class and the `limit` most needed gaps.
    pub fn render(&self, limit: usize) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "API COVERAGE (static call-site scan; not a runtime result)");
        let _ = writeln!(out, "apps={} dex_files={} unreadable_dex={} undecodable_methods={}",
            self.apps, self.dex_files, self.unreadable_dex_files, self.undecodable_methods);
        let totals = self.totals();
        for support in [Support::Registered, Support::Inherited, Support::Intrinsic, Support::ReceiverDispatched, Support::FuzzyOnly, Support::Missing] {
            let (methods, sites) = totals.get(&support).copied().unwrap_or_default();
            let _ = writeln!(out, "{support:?}: distinct_methods={methods} call_sites={sites}");
        }
        let _ = writeln!(out, "\nTOP GAPS (Missing, then FuzzyOnly), by apps needing them then call sites");
        for wanted in [Support::Missing, Support::FuzzyOnly] {
            for entry in self.entries.iter().filter(|entry| entry.support == wanted).take(limit) {
                let _ = writeln!(out, "{wanted:?}\tapps={}\tsites={}\t{}.{}{}", entry.apps, entry.call_sites,
                    entry.class, entry.name, entry.prototype);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_distinguishes_exact_inherited_inline_fuzzy_and_missing() {
        let mut jni = JniNativeRegistry::new();
        jni.register("Landroid/app/Activity;", "getTitle", "()Ljava/lang/CharSequence;", |_env, _args| Ok(None));
        jni.register("Landroid/widget/Toast;", "makeText", "(I)V", |_env, _args| Ok(None));
        // Exact class, name and prototype.
        assert_eq!(classify(&jni, "Landroid/app/Activity;", "getTitle", "()Ljava/lang/CharSequence;"), Support::Registered);
        // An app Activity subclass resolves through the framework superclass chain.
        assert_eq!(classify(&jni, "Landroid/app/NativeActivity;", "getTitle", "()Ljava/lang/CharSequence;"), Support::Inherited);
        // Interpreter-served class, method not registered.
        assert_eq!(classify(&jni, "Ljava/util/ArrayList;", "ensureWhatever", "()V"), Support::Intrinsic);
        // Same name+prototype exists on one unrelated framework class only.
        assert_eq!(classify(&jni, "Ljava/util/List;", "get", "(I)Ljava/lang/Object;"), Support::ReceiverDispatched);
        assert_eq!(classify(&jni, "Landroid/widget/Other;", "makeText", "(I)V"), Support::FuzzyOnly);
        assert_eq!(classify(&jni, "Landroid/widget/Other;", "definitelyAbsent", "()V"), Support::Missing);
    }

    #[test]
    fn framework_class_filter_excludes_app_and_library_packages() {
        assert!(is_framework_class("Landroid/app/Activity;"));
        assert!(is_framework_class("[Ljava/lang/String;"));
        assert!(!is_framework_class("Lcom/example/Game;"));
        assert!(!is_framework_class("Lkotlin/jvm/internal/Intrinsics;"));
    }

    #[test]
    fn unreadable_dex_files_are_counted_not_hidden() {
        let jni = JniNativeRegistry::new();
        let report = analyze(&[vec![b"not a dex".to_vec()]], &jni);
        assert_eq!((report.apps, report.dex_files, report.unreadable_dex_files), (1, 1, 1));
        assert!(report.entries.is_empty());
    }
}
