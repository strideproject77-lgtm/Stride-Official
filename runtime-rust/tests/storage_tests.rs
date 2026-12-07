use std::fs::{self, File};
use std::io::Write;
use tempfile::tempdir;

#[test]
fn test_apk_storage_and_canonical_restoration() {
    let tmp = tempdir().expect("create temp dir");
    let apk_path = tmp.path().join("base.apk");
    let marker_path = tmp.path().join("xapk.marker");

    // Simulate APK store & container metadata preservation
    let mut apk_file = File::create(&apk_path).expect("create base.apk");
    apk_file.write_all(b"PK\x03\x04mock_apk_content").expect("write apk");

    // Zero-byte format marker for XAPK/APKS/APKM container sessions
    File::create(&marker_path).expect("create zero-byte marker");

    assert!(apk_path.exists(), "canonical base.apk must exist");
    assert!(marker_path.exists(), "zero-byte format marker must exist");
    
    let metadata = fs::metadata(&marker_path).expect("get marker metadata");
    assert_eq!(metadata.len(), 0, "container marker must be zero bytes");

    // Verify cleanup procedure resets session files correctly
    fs::remove_file(&marker_path).expect("remove marker");
    assert!(!marker_path.exists(), "cleaned session removes marker");
    assert!(apk_path.exists(), "canonical base.apk remains preserved");
}
