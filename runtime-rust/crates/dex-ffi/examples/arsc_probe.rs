//! arsc identifier sanity check: parse the real Privacy Friendly 2048
//! resources.arsc and verify style lookups resolve (AppTheme / Theme.AppCompat).
//!
//! Usage: cargo run --release --example arsc_probe -- <apk-path>

use std::io::Read;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let apk_path = args.get(1).expect("usage: arsc_probe <apk>");
    let file = std::fs::File::open(apk_path).expect("open apk");
    let mut zip = zip::ZipArchive::new(file).expect("open zip");
    let mut arsc = Vec::new();
    zip.by_name("resources.arsc").expect("arsc entry")
        .read_to_end(&mut arsc).expect("arsc bytes");

    let catalog = stride_dex_runtime::resources::ResourceCatalog::parse(&arsc)
        .expect("parse arsc");
    println!("resources: {} ids", catalog.len());
    // The drawable the 2048 AppCompat path requested before its
    // VectorDrawableCompat IllegalStateException.
    let probe_id: u32 = 0x7f080076;
    match catalog.resolve(probe_id) {
        Some((resolved, value)) => println!(
            "resolve(0x{:08x}) -> resolved=0x{:08x} type={:#04x} data=0x{:08x} text={:?}",
            probe_id, resolved, value.data_type, value.data, value.text
        ),
        None => println!("resolve(0x{:08x}) -> NOT FOUND", probe_id),
    }
    println!("file(0x{:08x}) = {:?}", probe_id, catalog.file(probe_id));
    if let Some((package, kind, entry)) = catalog.names(probe_id) {
        println!("names = package={:?} kind={:?} entry={:?}", package, kind, entry);
    }
    let package = "org.secuso.privacyfriendly2048";
    for candidate in ["AppTheme", "Theme.AppCompat.Light", "Theme.AppCompat", "Base.Theme.AppCompat"] {
        let id = catalog.identifier(candidate, "style", package);
        println!("identifier({candidate:?}, style) = {:#010x}", id);
        if id != 0 {
            let style = catalog.style(id);
            println!("  -> style entries: {}", style.as_ref().map(|s| s.len()).unwrap_or(0));
            if let Some(s) = style {
                for (attr, value) in s.iter().take(8) {
                    println!("    attr {:#010x} type={:#04x} data={:#010x}", attr, value.data_type, value.data);
                }
            }
        }
    }
}
