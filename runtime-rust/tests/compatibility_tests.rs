use std::sync::Arc;
use dex_runtime::launcher::AndroidRuntime;
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::jni::JniEnv;
use dex_runtime::framework::{Intent, Bundle, SharedPreferences};

#[test]
fn test_bionic_and_framework_integration() {
    let mut bionic = BionicEnvironment::new();
    let log_result = bionic.call_symbol("__android_log_print", &[1, 0, 0]);
    assert_eq!(log_result, 0);

    let sin_val = bionic.call_symbol("sin", &[0]);
    assert_eq!(sin_val, 0);

    let prefs = SharedPreferences::new();
    prefs.put_string("test_key", "stride_value");
    assert_eq!(prefs.get_string("test_key"), Some("stride_value".to_string()));

    let mut intent = Intent::new("android.intent.action.MAIN");
    intent.set_component("com.fingersoft.hillclimb", "com.fingersoft.hillclimb.MainActivity");
    assert_eq!(intent.action(), "android.intent.action.MAIN");
    assert_eq!(intent.component().unwrap().0, "com.fingersoft.hillclimb");
}

#[test]
fn test_jni_native_extension_bindings() {
    let jni_env = JniEnv::new();
    let abs_val = jni_env.call_built_in("java/lang/Math", "abs", &[-42]);
    assert_eq!(abs_val, 42);

    let sqrt_val = jni_env.call_built_in("java/lang/Math", "sqrt", &[81]);
    assert_eq!(sqrt_val, 9);
}