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
    // WindowMetrics (API 30+): the current and maximum window are the full
    // host display for this runtime (no insets / no decor). AndroidX
    // WindowMetricsCompatHelperApi30Impl reads them during Activity onCreate.
    const WINDOW_METRICS: &str = "Landroid/view/WindowMetrics;";
    const RECT: &str = "Landroid/graphics/Rect;";
    let metrics_catalog = catalog.clone();
    let make_window_metrics = move |env: &mut JniEnv<'_>| -> Result<u32, String> {
        let display = metrics_catalog.lock().map_err(|_| "Resource catalog lock poisoned")?.display();
        let bounds = env.heap.allocate_instance(RECT).map_err(|e| format!("{e:?}"))?;
        env.set_object_field(bounds, "left", Value::Int(0))?;
        env.set_object_field(bounds, "top", Value::Int(0))?;
        env.set_object_field(bounds, "right", Value::Int(display.width_pixels as i32))?;
        env.set_object_field(bounds, "bottom", Value::Int(display.height_pixels as i32))?;
        let metrics = env.heap.allocate_instance(WINDOW_METRICS).map_err(|e| format!("{e:?}"))?;
        env.set_object_field(metrics, "bounds", Value::Object(bounds))?;
        Ok(metrics)
    };
    for name in ["getCurrentWindowMetrics", "getMaximumWindowMetrics"] {
        let make = make_window_metrics.clone();
        jni.register(WINDOW_MANAGER, name, "()Landroid/view/WindowMetrics;", move |env, _args| {
            make(env).map(|id| Some(Value::Object(id)))
        });
    }
    jni.register(WINDOW_METRICS, "getBounds", "()Landroid/graphics/Rect;", |env, args| {
        env.get_object_field(object_arg(args, 0, "WindowMetrics")?, "bounds").map(Some)
    });
    let density_catalog = catalog.clone();
    jni.register(WINDOW_METRICS, "getDensity", "()F", move |env, args| {
        let _ = object_arg(args, 0, "WindowMetrics")?;
        let display = density_catalog.lock().map_err(|_| "Resource catalog lock poisoned")?.display();
        Ok(Some(Value::Float(display.density)))
    });
    // Window attributes (API 1+): Unity reads LayoutParams.flags to add
    // FLAG_FULLSCREEN/KEEP_SCREEN_ON during EarlyEnableFullScreenIfEnabled.
    const WINDOW: &str = "Landroid/view/Window;";
    const LAYOUT_PARAMS: &str = "Landroid/view/WindowManager$LayoutParams;";
    let new_layout_params = |env: &mut JniEnv<'_>| -> Result<u32, String> {
        let params = env.heap.allocate_instance(LAYOUT_PARAMS).map_err(|e| format!("{e:?}"))?;
        env.set_object_field(params, "flags", Value::Int(0))?;
        env.set_object_field(params, "gravity", Value::Int(0))?;
        env.set_object_field(params, "width", Value::Int(-1))?;
        env.set_object_field(params, "height", Value::Int(-1))?;
        env.set_object_field(params, "format", Value::Int(1))?;
        env.set_object_field(params, "type", Value::Int(2))?;
        env.set_object_field(params, "softInputMode", Value::Int(0))?;
        env.set_object_field(params, "screenBrightness", Value::Float(-1.0))?;
        Ok(params)
    };
    let getter_params = new_layout_params;
    jni.register(WINDOW, "getAttributes", "()Landroid/view/WindowManager$LayoutParams;", move |env, args| {
        let window = object_arg(args, 0, "Window")?;
        // Return the window's own attributes, creating them on first read.
        if let Ok(Value::Object(id)) = env.get_object_field(window, "mAttributes") {
            if id != 0 {
                return Ok(Some(Value::Object(id)));
            }
        }
        let params = getter_params(env)?;
        env.set_object_field(window, "mAttributes", Value::Object(params))?;
        Ok(Some(Value::Object(params)))
    });
    jni.register(WINDOW, "setAttributes", "(Landroid/view/WindowManager$LayoutParams;)V", |env, args| {
        let window = object_arg(args, 0, "Window")?;
        let params = object_arg(args, 1, "WindowManager.LayoutParams")?;
        env.set_object_field(window, "mAttributes", Value::Object(params))?;
        Ok(None)
    });
    jni.register(LAYOUT_PARAMS, "<init>", "()V", |env, args| {
        let params = object_arg(args, 0, "WindowManager.LayoutParams")?;
        env.set_object_field(params, "flags", Value::Int(0))?;
        env.set_object_field(params, "width", Value::Int(-1))?;
        env.set_object_field(params, "height", Value::Int(-1))?;
        env.set_object_field(params, "format", Value::Int(1))?;
        Ok(None)
    });
    // Rect geometry helpers over the left/top/right/bottom fields.
    fn fill_rect(env: &mut JniEnv<'_>, rect: u32, left: i32, top: i32, right: i32, bottom: i32) -> Result<(), String> {
        env.set_object_field(rect, "left", Value::Int(left))?;
        env.set_object_field(rect, "top", Value::Int(top))?;
        env.set_object_field(rect, "right", Value::Int(right))?;
        env.set_object_field(rect, "bottom", Value::Int(bottom))?;
        Ok(())
    }
    fn rect_fields(args: &[Value]) -> (i32, i32, i32, i32) {
        (
            args.get(1).map(Value::as_int).unwrap_or(0),
            args.get(2).map(Value::as_int).unwrap_or(0),
            args.get(3).map(Value::as_int).unwrap_or(0),
            args.get(4).map(Value::as_int).unwrap_or(0),
        )
    }
    jni.register(RECT, "<init>", "(IIII)V", |env, args| {
        let rect = object_arg(args, 0, "Rect")?;
        let (left, top, right, bottom) = rect_fields(args);
        fill_rect(env, rect, left, top, right, bottom)?;
        Ok(None)
    });
    jni.register(RECT, "<init>", "()V", |env, args| {
        let rect = object_arg(args, 0, "Rect")?;
        fill_rect(env, rect, 0, 0, 0, 0)?;
        Ok(None)
    });
    jni.register(RECT, "set", "(IIII)V", |env, args| {
        let rect = object_arg(args, 0, "Rect")?;
        let (left, top, right, bottom) = rect_fields(args);
        fill_rect(env, rect, left, top, right, bottom)?;
        Ok(None)
    });
    fn rect_width(l: i32, _t: i32, r: i32, _b: i32) -> i32 { r.wrapping_sub(l) }
    fn rect_height(_l: i32, t: i32, _r: i32, b: i32) -> i32 { b.wrapping_sub(t) }
    fn rect_center_x(l: i32, _t: i32, r: i32, _b: i32) -> i32 { l.wrapping_add(r) / 2 }
    fn rect_center_y(_l: i32, t: i32, _r: i32, b: i32) -> i32 { t.wrapping_add(b) / 2 }
    for (name, compute) in [
        ("width", rect_width as fn(i32, i32, i32, i32) -> i32),
        ("height", rect_height),
        ("centerX", rect_center_x),
        ("centerY", rect_center_y),
    ] {
        jni.register(RECT, name, "()I", move |env, args| {
            let rect = object_arg(args, 0, "Rect")?;
            let field = |name: &str| -> Result<i32, String> {
                Ok(env.get_object_field(rect, name)?.as_int())
            };
            Ok(Some(Value::Int(compute(field("left")?, field("top")?, field("right")?, field("bottom")?))))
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
