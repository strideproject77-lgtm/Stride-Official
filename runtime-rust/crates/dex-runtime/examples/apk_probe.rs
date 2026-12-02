//! Host-side real-APK milestone probe.
//!
//! Drives the same `AndroidRuntime` entry points the iOS app calls and prints which
//! execution milestones an APK actually reached. It runs on the development host,
//! so it is evidence about the shared Rust runtime only, never about an iPhone.
//!
//! Usage: extract the base APK and each configuration split into separate
//! directories, then pass the base directory first followed by split directories:
//! `cargo run --release -p stride-dex-runtime --example apk_probe -- <base-dir> [split-dir ...]`
//! Resource tables, DEX files, assets and native libraries are loaded across all roots.

use std::path::{Path, PathBuf};
use std::time::Instant;
use stride_dex_runtime::{AndroidRuntime, LaunchStatus};

fn files_under(directory: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(directory) else { return };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            files_under(&entry.path(), out);
        } else if kind.is_file() {
            out.push(entry.path());
        }
    }
}

fn dex_paths(roots: &[PathBuf], files: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = files.iter().filter(|path| {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else { return false };
        let Some(number) = name.strip_prefix("classes").and_then(|name| name.strip_suffix(".dex")) else {
            return false;
        };
        (path.parent().is_some_and(|parent| roots.iter().any(|root| parent == root))
            && (number.is_empty() || number.parse::<u32>().is_ok()))
    }).cloned().collect();
    paths.sort_by(|left, right| {
        let order = |path: &Path| path.file_name().and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("classes")).and_then(|name| name.strip_suffix(".dex"))
            .map(|number| if number.is_empty() { 1 } else { number.parse().unwrap_or(u32::MAX) })
            .unwrap_or(u32::MAX);
        order(left).cmp(&order(right)).then_with(|| left.cmp(right))
    });
    paths
}

fn arm64_libraries(roots: &[PathBuf], files: &[PathBuf]) -> Vec<PathBuf> {
    let mut libraries: Vec<PathBuf> = files.iter().filter(|path| {
        path.extension().is_some_and(|extension| extension == "so")
            && roots.iter().any(|root| path.starts_with(root.join("lib/arm64-v8a")))
    }).cloned().collect();
    libraries.sort();
    libraries
}

fn validate_package_names(base: &str, splits: &[(String, String)]) -> Result<(), String> {
    if base.is_empty() {
        return Err("base manifest has no package name".into());
    }
    for (root, package) in splits {
        if package != base {
            return Err(format!("{root}: package {package:?} does not match base package {base:?}"));
        }
    }
    Ok(())
}

fn milestone(name: &str, passed: bool, detail: &str) {
    println!("{:<5} {name}: {detail}", if passed { "PASS" } else { "FAIL" });
}

fn main() {
    let roots: Vec<PathBuf> = std::env::args().skip(1).map(PathBuf::from).collect();
    let Some(root) = roots.first() else {
        eprintln!("usage: apk_probe <base-apk-directory> [split-apk-directory ...]");
        std::process::exit(2);
    };
    let missing: Vec<String> = roots.iter().filter(|root| !root.is_dir())
        .map(|root| root.display().to_string()).collect();
    if !missing.is_empty() {
        milestone("apk-roots", false, &format!("not directories: {}", missing.join(", ")));
        std::process::exit(2);
    }
    milestone("apk-roots", true, &format!("{} extracted APK root(s); first root is base", roots.len()));
    let mut manifest_packages = Vec::new();
    let mut base_manifest_bytes = None;
    for (root_index, manifest_root) in roots.iter().enumerate() {
        let bytes = match std::fs::read(manifest_root.join("AndroidManifest.xml")) {
            Ok(bytes) => bytes,
            Err(error) => {
                milestone("manifest-validation", false, &format!(
                    "{}: AndroidManifest.xml unreadable: {error}", manifest_root.display()));
                return;
            }
        };
        let metadata = match stride_axml::parse_manifest(&bytes) {
            Ok(metadata) => metadata,
            Err(error) => {
                milestone("manifest-validation", false, &format!(
                    "{}: manifest parse failed: {error:?}", manifest_root.display()));
                return;
            }
        };
        let Some(package) = metadata.package_name else {
            milestone("manifest-validation", false, &format!(
                "{}: manifest package name missing", manifest_root.display()));
            return;
        };
        if root_index == 0 {
            base_manifest_bytes = Some(bytes);
        }
        manifest_packages.push(package);
    }
    let Some(base_manifest_bytes) = base_manifest_bytes else {
        milestone("manifest-validation", false, "base manifest bytes were not retained");
        return;
    };
    let base_package = manifest_packages[0].clone();
    let split_packages: Vec<(String, String)> = roots.iter().skip(1)
        .zip(manifest_packages.iter().skip(1))
        .map(|(root, package)| (root.display().to_string(), package.clone()))
        .collect();
    if let Err(error) = validate_package_names(&base_package, &split_packages) {
        milestone("manifest-validation", false, &error);
        return;
    }
    milestone("manifest-validation", true, &format!(
        "package={base_package}; {} manifest(s) agree", manifest_packages.len()));
    let mut runtime = AndroidRuntime::new(&base_package);

    {
        let started = Instant::now();
        let mut tables = 0usize;
        let mut errors = Vec::new();
        for split_root in &roots {
            match std::fs::read(split_root.join("resources.arsc")) {
                Ok(table) => match runtime.load_resource_table(&table) {
                    Ok(()) => tables += 1,
                    Err(error) => errors.push(format!("{}: {error}", split_root.display())),
                },
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
                Err(error) => errors.push(format!("{}: {error}", split_root.display())),
            }
        }
        if tables == 0 && errors.is_empty() { errors.push("no resources.arsc found in any APK root".into()); }
        if errors.is_empty() {
            let load = started.elapsed();
            let (mut strings, mut non_ascii, mut colors, mut files) = (0u32, 0u32, 0u32, 0u32);
            for type_id in 1..=40u32 {
                for entry in 0..6000u32 {
                    let id = 0x7f00_0000 | (type_id << 16) | entry;
                    if let Some(text) = runtime.resources.string(id) {
                        strings += 1;
                        non_ascii += u32::from(text.chars().any(|c| c.is_alphabetic() && !c.is_ascii()));
                    }
                    colors += u32::from(runtime.resources.color(id).is_some());
                    files += u32::from(runtime.resources.file(id).is_some());
                }
            }
            milestone("resources-parsed", true, &format!(
                "merged {tables} resource table(s) in {:.1} ms; strings={strings} strings_with_non_ascii_letters={non_ascii} colors={colors} files={files}",
                load.as_secs_f64() * 1000.0));
        } else {
            milestone("resources-parsed", false, &errors.join("; "));
        }
    }

    let mut all = Vec::new();
    for split_root in &roots { files_under(split_root, &mut all); }
    all.sort();
    let mut assets = 0;
    for path in &all {
        let Some((_, relative)) = roots.iter().find_map(|split_root| {
            path.strip_prefix(split_root).ok().map(|relative| (split_root, relative))
        }) else { continue };
        let relative = relative.to_string_lossy();
        let key = if let Some(asset) = relative.strip_prefix("assets/") {
            asset.to_owned()
        } else if relative.starts_with("res/") && relative.ends_with(".xml") {
            relative.to_string()
        } else {
            continue;
        };
        if std::fs::read(path).ok().is_some_and(|data| runtime.add_package_asset(&key, &data).is_ok()) {
            assets += 1;
        }
    }
    println!("INFO  assets-registered: {assets}");

    let dex_paths = dex_paths(&roots, &all);
    let started = Instant::now();
    let (mut classes, mut dex_errors) = (0usize, Vec::new());
    for path in &dex_paths {
        match std::fs::read(path).map_err(|e| e.to_string()).and_then(|dex| runtime.load_dex(&dex)) {
            Ok(count) => classes += count,
            Err(error) => dex_errors.push(format!("{}: {error}", path.display())),
        }
    }
    milestone("dex-loaded", !dex_paths.is_empty() && dex_errors.is_empty(), &format!(
        "{}/{} files, {classes} classes in {:.0} ms {}",
        dex_paths.len() - dex_errors.len(), dex_paths.len(), started.elapsed().as_secs_f64() * 1000.0,
        dex_errors.first().cloned().unwrap_or_default()));

    let libraries = arm64_libraries(&roots, &all);
    if libraries.is_empty() {
        println!("INFO  native-libraries: none for arm64-v8a");
    } else {
        let mut errors = Vec::new();
        for path in &libraries {
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            if let Err(error) = std::fs::read(path).map_err(|e| e.to_string())
                .and_then(|data| runtime.load_native_library(&name, &data)) {
                errors.push(format!("{name}: {error}"));
            }
        }
        let unresolved = runtime.finish_native_loading();
        milestone("native-libraries", errors.is_empty() && unresolved == 0, &format!(
            "{}/{} accepted across {} APK root(s), {unresolved} unresolved module(s) {}",
            libraries.len() - errors.len(), libraries.len(), roots.len(), errors.first().cloned().unwrap_or_default()));
    }

    let started = Instant::now();
    let report = runtime.launch_application(&base_manifest_bytes, 200_000);
    let elapsed = started.elapsed().as_secs_f64() * 1000.0;
    println!("INFO  package={} activity={}", report.package_name, report.launcher_activity);
    let ready = matches!(report.status, LaunchStatus::LifecycleReady | LaunchStatus::FinishedNormally);
    let mut status = format!("{:?}", report.status);
    status.truncate(status.char_indices().nth(600).map_or(status.len(), |(i, _)| i));
    milestone("activity-launched", ready, &format!(
        "{status}; lifecycle={:?} instructions={} in {elapsed:.1} ms",
        report.lifecycle_state, report.instructions_executed));

    if ready {
        match runtime.render_active_activity_surface() {
            Ok(drawn) => {
                let first = runtime.surface.pixels.first().copied().unwrap_or(0);
                let varied = runtime.surface.pixels.iter().filter(|p| **p != first).count();
                milestone("first-frame", drawn && varied > 0, &format!("drawn={drawn} non-background pixels={varied}"));
            }
            Err(error) => milestone("first-frame", false, &error),
        }
    } else {
        println!("SKIP  first-frame: activity did not launch");
    }
    // Failures that did not abort the launch, e.g. static initializers.
    for record in runtime.diagnostics.snapshot().iter()
        .filter(|record| record.code.as_deref() == Some("STATIC_INITIALIZER_FAILED"))
        .take(5)
    {
        println!("WARN  {}", record.details.as_deref().unwrap_or(&record.message));
    }
    println!("NOTE  continuous rendering, input, gameplay and persistence are not exercised by this probe");
    println!("NOTE  configuration splits are merged only when their resources.arsc tables parse successfully; split manifests are not installed or merged");
}

#[cfg(test)]
mod tests {
    use super::{arm64_libraries, dex_paths, validate_package_names};
    use std::path::PathBuf;

    #[test]
    fn split_manifests_must_match_base_package_identity() {
        assert!(validate_package_names("com.example.game", &[]).is_ok());
        assert!(validate_package_names("com.example.game", &[
            ("split-en".into(), "com.example.game".into()),
            ("split-density".into(), "com.example.game".into()),
        ]).is_ok());
        assert!(validate_package_names("com.example.game", &[
            ("foreign-split".into(), "com.other.app".into()),
        ]).is_err());
        assert!(validate_package_names("", &[]).is_err());
        assert!(validate_package_names("com.example.game", &[
            ("empty-package-split".into(), String::new()),
        ]).is_err());
    }

    #[test]
    fn dex_discovery_includes_base_and_split_roots_in_numeric_order() {
        let roots = vec![PathBuf::from("base"), PathBuf::from("split")];
        let files = vec![
            PathBuf::from("split/classes2.dex"),
            PathBuf::from("base/classes.dex"),
            PathBuf::from("base/res/raw/classes3.dex"),
            PathBuf::from("split/classes10.dex"),
            PathBuf::from("base/not-classes.dex"),
        ];
        let found = dex_paths(&roots, &files);
        assert_eq!(found, vec![PathBuf::from("base/classes.dex"),
            PathBuf::from("split/classes2.dex"), PathBuf::from("split/classes10.dex")]);
    }

    #[test]
    fn arm64_library_discovery_includes_all_split_roots_only() {
        let roots = vec![PathBuf::from("base"), PathBuf::from("split")];
        let files = vec![
            PathBuf::from("split/lib/arm64-v8a/libsplit.so"),
            PathBuf::from("base/lib/armeabi-v7a/lib32.so"),
            PathBuf::from("base/lib/arm64-v8a/libbase.so"),
        ];
        assert_eq!(arm64_libraries(&roots, &files), vec![
            PathBuf::from("base/lib/arm64-v8a/libbase.so"),
            PathBuf::from("split/lib/arm64-v8a/libsplit.so"),
        ]);
    }
}
