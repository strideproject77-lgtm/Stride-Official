//! Static framework-API coverage report over one or more extracted APK directories.
//!
//! Usage: `cargo run --release -p stride-dex-runtime --example api_coverage -- [--top N] <apk-dir> [<apk-dir> ...]`
//! Each directory is one app (its `classes*.dex` files are read). Pass many apps:
//! APIs needed by more apps rank first. The registry is the fully registered one a
//! real launch uses.
use std::path::{Path, PathBuf};
use stride_dex_runtime::{api_coverage, AndroidRuntime};

fn dex_files(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(directory) else { return Vec::new() };
    let mut files: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).filter(|path| {
        path.file_name().and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("classes") && name.ends_with(".dex"))
    }).collect();
    files.sort();
    files
}

fn main() {
    let mut top = 40usize;
    let mut roots = Vec::new();
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        if argument == "--top" {
            top = arguments.next().and_then(|value| value.parse().ok()).unwrap_or(top);
        } else {
            roots.push(PathBuf::from(argument));
        }
    }
    if roots.is_empty() {
        eprintln!("usage: api_coverage [--top N] <apk-dir> [<apk-dir> ...]");
        std::process::exit(2);
    }
    let apps: Vec<Vec<Vec<u8>>> = roots.iter().map(|root| {
        dex_files(root).iter().filter_map(|path| std::fs::read(path).ok()).collect()
    }).collect();
    let runtime = AndroidRuntime::new("stride.coverage.scan");
    print!("{}", api_coverage::analyze(&apps, &runtime.jni).render(top));
}
