//! `android.view.Display` / `WindowManager`, backed by the same display
//! description that `Resources.getDisplayMetrics` reports, so every route to the
//! screen size agrees. The display never rotates: rotation is always 0.
use crate::jni::{JniEnv, JniNativeRegistry};
use crate::resource_jni::SharedResourceCatalog;
use crate::types::Value;

const DISPLAY: &str = "Landroid/view/Display;";
const WINDOW_MANAGER: &str = "Landroid/view/WindowManager;";

fn fill_metrics(env: &mut JniEnv<'_>, metrics: u32, catalog: &SharedResourceCatalog) -> Result<(), String> {
    let display = catalog.lock().map_err(|_| "Resource catalog lock poisoned")?.display();
    env.set_object_field(metrics, "density", Value::Float(display.density))?;
    env.set_object_field(metrics, "scaledDensity", Value::Float(display.scaled_density))?;
    env.set_object_field(metrics, "densityDpi", Value::Int(display.density_dpi as i32))?;
    env.set_object_field(metrics, "widthPixels", Value::Int(display.width_pixels as i32))?;
    env.set_object_field(metrics, "heightPixels", Value::Int(display.height_pixels as i32))?;
    env.set_object_field(metrics, "xdpi", Value::Float(display.xdpi))?;
    env.set_object_field(metrics, "ydpi", Value::Float(display.ydpi))?;
    Ok(())
}

fn object_arg(args: &[Value], index: usize, what: &str) -> Result<u32, String> {
    args.get(index).and_then(Value::as_object).filter(|id| *id != 0)
        .ok_or_else(|| format!("java.lang.NullPointerException: {what}"))
}

pub(crate) fn register_display(jni: &mut JniNativeRegistry, catalog: SharedResourceCatalog) {
    let new_display = |env: &mut JniEnv<'_>| -> Result<Option<Value>, String> {
        let display = env.heap.allocate_instance(DISPLAY).map_err(|e| format!("Display allocation failed: {e:?}"))?;
        Ok(Some(Value::Object(display)))
    };
    jni.register("Landroid/app/Activity;", "getWindowManager", "()Landroid/view/WindowManager;", |env, _args| {
        let manager = env.heap.allocate_instance(WINDOW_MANAGER).map_err(|e| format!("{e:?}"))?;
        Ok(Some(Value::Object(manager)))
    });
    jni.register("Landroid/content/Context;", "getDisplay", "()Landroid/view/Display;", move |env, _args| new_display(env));
    jni.register("Landroid/app/Activity;", "getDisplay", "()Landroid/view/Display;", move |env, _args| new_display(env));
    jni.register(WINDOW_MANAGER, "getDefaultDisplay", "()Landroid/view/Display;", move |env, _args| new_display(env));
    jni.register(DISPLAY, "getDisplayId", "()I", |_env, _args| Ok(Some(Value::Int(0))));
    jni.register(DISPLAY, "getRotation", "()I", |_env, _args| Ok(Some(Value::Int(0))));
    jni.register(DISPLAY, "getRefreshRate", "()F", |_env, _args| Ok(Some(Value::Float(60.0))));
    for (name, field) in [("getWidth", "widthPixels"), ("getHeight", "heightPixels")] {
        let catalog = catalog.clone();
        jni.register(DISPLAY, name, "()I", move |env, _args| {
            let metrics = env.heap.allocate_instance("Landroid/util/DisplayMetrics;").map_err(|e| format!("{e:?}"))?;
            fill_metrics(env, metrics, &catalog)?;
            env.get_object_field(metrics, field).map(Some)
        });
    }
    // One mode: the current panel size at 60 Hz.
    const MODE: &str = "Landroid/view/Display$Mode;";
    let mode_catalog = catalog.clone();
    let make_mode = move |env: &mut JniEnv<'_>| -> Result<u32, String> {
        let display = mode_catalog.lock().map_err(|_| "Resource catalog lock poisoned")?.display();
        let mode = env.heap.allocate_instance(MODE).map_err(|e| format!("{e:?}"))?;
        env.set_object_field(mode, "mWidth", Value::Int(display.width_pixels as i32))?;
        env.set_object_field(mode, "mHeight", Value::Int(display.height_pixels as i32))?;
        env.set_object_field(mode, "mRefreshRate", Value::Float(60.0))?;
        env.set_object_field(mode, "mModeId", Value::Int(1))?;
        Ok(mode)
    };
    let modes = make_mode.clone();
    jni.register(DISPLAY, "getMode", "()Landroid/view/Display$Mode;", move |env, _args| modes(env).map(|id| Some(Value::Object(id))));
    jni.register(DISPLAY, "getSupportedModes", "()[Landroid/view/Display$Mode;", move |env, _args| {
        let mode = make_mode(env)?;
        let array = env.heap.allocate_array("[Landroid/view/Display$Mode;", 1).map_err(|e| format!("{e:?}"))?;
        env.heap.set_array_element(array, 0, Value::Object(mode)).map_err(|e| format!("{e:?}"))?;
        Ok(Some(Value::Object(array)))
    });
    for (name, field, proto) in [("getPhysicalWidth", "mWidth", "()I"), ("getPhysicalHeight", "mHeight", "()I"),
        ("getModeId", "mModeId", "()I"), ("getRefreshRate", "mRefreshRate", "()F")] {
        jni.register(MODE, name, proto, move |env, args| {
            env.get_object_field(object_arg(args, 0, "Display.Mode")?, field).map(Some)
        });
    }
    for name in ["getMetrics", "getRealMetrics"] {
        let catalog = catalog.clone();
        jni.register(DISPLAY, name, "(Landroid/util/DisplayMetrics;)V", move |env, args| {
            fill_metrics(env, object_arg(args, 1, "DisplayMetrics")?, &catalog)?;
            Ok(None)
        });
    }
    for name in ["getSize", "getRealSize"] {
        let catalog = catalog.clone();
        jni.register(DISPLAY, name, "(Landroid/graphics/Point;)V", move |env, args| {
            let point = object_arg(args, 1, "Point")?;
            let display = catalog.lock().map_err(|_| "Resource catalog lock poisoned")?.display();
            env.set_object_field(point, "x", Value::Int(display.width_pixels as i32))?;
            env.set_object_field(point, "y", Value::Int(display.height_pixels as i32))?;
            Ok(None)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap::ManagedHeap;
    use crate::resources::ResourceCatalog;
    use std::sync::{Arc, Mutex};

    #[test]
    fn display_size_matches_resource_metrics() {
        let catalog: SharedResourceCatalog = Arc::new(Mutex::new(ResourceCatalog::default()));
        let mut jni = JniNativeRegistry::new();
        register_display(&mut jni, catalog.clone());
        let mut heap = ManagedHeap::default();
        let expected = catalog.lock().unwrap().display();
        let mut env = JniEnv::new(&mut heap);
        let display = Value::Object(env.heap.allocate_instance(DISPLAY).unwrap());
        let point = Value::Object(env.heap.allocate_instance("Landroid/graphics/Point;").unwrap());
        let size = jni.find(DISPLAY, "getRealSize", "(Landroid/graphics/Point;)V").unwrap().clone();
        size(&mut env, &[display, point]).unwrap();
        let id = point.as_object().unwrap();
        assert_eq!(env.get_object_field(id, "x").unwrap(), Value::Int(expected.width_pixels as i32));
        assert_eq!(env.get_object_field(id, "y").unwrap(), Value::Int(expected.height_pixels as i32));
        let rotation = jni.find(DISPLAY, "getRotation", "()I").unwrap().clone();
        assert_eq!(rotation(&mut env, &[display]).unwrap(), Some(Value::Int(0)));
    }
}
