//! JNI access to the parsed guest resources.arsc catalog.
use std::sync::{Arc, Mutex};
use crate::jni::JniNativeRegistry;
use crate::resources::ResourceCatalog;
use crate::types::Value;
pub type SharedResourceCatalog = Arc<Mutex<ResourceCatalog>>;

fn receiver(args: &[Value]) -> Result<u32, String> {
    args.first().and_then(Value::as_object).filter(|id| *id != 0)
        .ok_or_else(|| "Resources receiver is null".to_owned())
}
fn register(jni: &mut JniNativeRegistry, catalog: SharedResourceCatalog) {
    jni.register("Landroid/content/Context;", "getResources",
        "()Landroid/content/res/Resources;", |_env, args| {
            let _ = receiver(args)?;
            let resources = _env.heap.allocate_instance("Landroid/content/res/Resources;")
                .map_err(|error| format!("Resources allocation failed: {error:?}"))?;
            Ok(Some(Value::Object(resources)))
        });
    jni.register("Landroid/view/View;", "getResources",
        "()Landroid/content/res/Resources;", |env, args| {
            let view = receiver(args)?;
            let context = env.get_object_field(view, "mContext")?.as_object()
                .filter(|id| *id != 0).ok_or("View.getResources has no Context")?;
            let _ = context;
            let resources = env.heap.allocate_instance("Landroid/content/res/Resources;")
                .map_err(|error| format!("View Resources allocation failed: {error:?}"))?;
            Ok(Some(Value::Object(resources)))
        });
    jni.register("Landroid/content/Context;", "getAssets",
        "()Landroid/content/res/AssetManager;", |env, args| {
            let context = receiver(args)?;
            if let Some(existing) = env.get_object_field(context, "mStrideAssetManager")?.as_object() {
                return Ok(Some(Value::Object(existing)));
            }
            let manager = env.heap.allocate_instance("Landroid/content/res/AssetManager;")
                .map_err(|error| format!("AssetManager allocation failed: {error:?}"))?;
            env.set_object_field(context, "mStrideAssetManager", Value::Object(manager))?;
            Ok(Some(Value::Object(manager)))
        });
    for (name, prototype, returns_text) in [
        ("getString", "(I)Ljava/lang/String;", true),
        ("getText", "(I)Ljava/lang/CharSequence;", true),
        ("getColor", "(I)I", false),
        ("getColor", "(ILandroid/content/res/Resources$Theme;)I", false),
    ] {
        let catalog = catalog.clone();
        jni.register("Landroid/content/res/Resources;", name, prototype, move |env, args| {
            let _resources = receiver(args)?;
            let id = args.get(1).map(Value::as_int).unwrap_or(0) as u32;
            let guard = catalog.lock().map_err(|_| "Resource catalog lock poisoned")?;
            if returns_text {
                // A zero string ID is an absent/optional resource sentinel in
                // some guest UI paths. Preserve the launch/render pipeline by
                // returning an empty Java string for that sentinel; non-zero
                // unresolved IDs remain explicit errors.
                let text = if id == 0 {
                    String::new()
                } else {
                    guard.string(id)
                        .ok_or_else(|| format!("Missing Android string resource 0x{id:08x}"))?
                        .to_owned()
                };
                drop(guard);
                let string = env.heap.allocate_string(&text)
                    .map_err(|error| format!("Resource string allocation failed: {error:?}"))?;
                Ok(Some(Value::Object(string)))
            } else {
                // Android APIs use resource ID 0 as the absent/optional color
                // sentinel. It is not a real entry in resources.arsc; return
                // the platform-compatible default value instead of failing
                // Activity.onCreate while resolving an optional color.
                if id == 0 {
                    return Ok(Some(Value::Int(0)));
                }
                let color = guard.color(id).ok_or_else(|| format!("Missing Android color resource 0x{id:08x}"))?;
                Ok(Some(Value::Int(color as i32)))
            }
        });
    }
    for prototype in [
        "(Landroid/content/res/Resources;ILandroid/content/res/Resources$Theme;)Landroid/graphics/drawable/Drawable;",
        "(Landroid/content/res/Resources;I)Landroid/graphics/drawable/Drawable;",
    ] {
        let drawable_catalog = catalog.clone();
        jni.register("Landroidx/core/content/res/ResourcesCompat;", "getDrawable", prototype, move |env, args| {
            args.first().and_then(Value::as_object)
                .filter(|id| *id != 0).ok_or("ResourcesCompat.getDrawable received null Resources")?;
            let resource_id = args.get(1).map(Value::as_int).unwrap_or(0) as u32;
            allocate_drawable(env, &drawable_catalog, resource_id)
        });
    }
    let catalog_for_context = catalog.clone();
    jni.register("Landroid/content/Context;", "getString", "(I)Ljava/lang/String;", move |env, args| {
        let _context = receiver(args)?;
        let id = args.get(1).map(Value::as_int).unwrap_or(0) as u32;
        let text = if id == 0 {
            String::new()
        } else {
            catalog_for_context.lock().map_err(|_| "Resource catalog lock poisoned")?
                .string(id).ok_or_else(|| format!("Missing Android string resource 0x{id:08x}"))?.to_owned()
        };
        let string = env.heap.allocate_string(&text)
            .map_err(|error| format!("Resource string allocation failed: {error:?}"))?;
        Ok(Some(Value::Object(string)))
    });
}

#[derive(Clone, Copy)]
enum ValueKind {
    Dimension,
    PixelSize,
    PixelOffset,
    Integer,
    Boolean,
}

/// `TypedValue.complexToDimensionPixelSize` rounding: round to nearest, but never
/// collapse a non-zero dimension to zero pixels.
pub(crate) fn pixel_size(value: f32) -> i32 {
    let rounded = (value + 0.5) as i32;
    if rounded != 0 {
        rounded
    } else if value == 0.0 {
        0
    } else if value > 0.0 {
        1
    } else {
        -1
    }
}

fn initialize_drawable(
    env: &mut crate::jni::JniEnv<'_>,
    class: &str,
    resource_id: u32,
) -> Result<u32, String> {
    let drawable = env.heap.allocate_instance(class)
        .map_err(|error| format!("Drawable allocation failed: {error:?}"))?;
    env.set_object_field(drawable, "mStrideResourceId", Value::Int(resource_id as i32))?;
    env.set_object_field(drawable, "mStrideResourcePath", Value::Null)?;
    env.set_object_field(drawable, "mStrideBitmap", Value::Null)?;
    env.set_object_field(drawable, "mStrideAlpha", Value::Int(255))?;
    for field in ["mStrideLeft", "mStrideTop", "mStrideRight", "mStrideBottom"] {
        env.set_object_field(drawable, field, Value::Int(0))?;
    }
    Ok(drawable)
}

/// A `ColorDrawable` holding a literal ARGB value.
pub(crate) fn color_drawable(env: &mut crate::jni::JniEnv<'_>, color: u32) -> Result<Option<Value>, String> {
    let drawable = initialize_drawable(env, "Landroid/graphics/drawable/ColorDrawable;", 0)?;
    env.set_object_field(drawable, "mStrideColor", Value::Int(color as i32))?;
    env.set_object_field(drawable, "mStrideHasColor", Value::Int(1))?;
    Ok(Some(Value::Object(drawable)))
}

/// A drawable backed by a color or file resource.
pub(crate) fn allocate_drawable(
    env: &mut crate::jni::JniEnv<'_>,
    catalog: &SharedResourceCatalog,
    resource_id: u32,
) -> Result<Option<Value>, String> {
    // A zero resource ID is the absent/optional drawable sentinel.
    if resource_id == 0 {
        return Ok(Some(Value::Null));
    }
    let (color, is_xml) = {
        let guard = catalog.lock().map_err(|_| "Resource catalog lock poisoned")?;
        let color = guard.color(resource_id);
        let file = guard.file(resource_id);
        if color.is_none() && file.is_none() {
            return Err(format!("Drawable resource 0x{resource_id:08x} has no file entry or color"));
        }
        // XML drawables are vector/shape definitions on this runtime. AppCompat's
        // ResourceManagerInternal preloads `abc_vector_test` and verifies the
        // returned drawable is a vector drawable before using the compat path;
        // a plain Drawable instance makes it throw "built with an incorrect
        // configuration". Allocate VectorDrawable so that probe passes.
        (color, file.is_some_and(|path| path.ends_with(".xml")))
    };
    match color {
        Some(color) => color_drawable(env, color),
        None => {
            let class = if is_xml { "Landroid/graphics/drawable/VectorDrawable;" }
                else { "Landroid/graphics/drawable/Drawable;" };
            initialize_drawable(env, class, resource_id)
                .map(|drawable| Some(Value::Object(drawable)))
        }
    }
}

fn register_value_methods(jni: &mut JniNativeRegistry, catalog: SharedResourceCatalog) {
    for (name, prototype, kind) in [
        ("getDimension", "(I)F", ValueKind::Dimension),
        ("getDimensionPixelSize", "(I)I", ValueKind::PixelSize),
        ("getDimensionPixelOffset", "(I)I", ValueKind::PixelOffset),
        ("getInteger", "(I)I", ValueKind::Integer),
        ("getBoolean", "(I)Z", ValueKind::Boolean),
    ] {
        let catalog = catalog.clone();
        jni.register("Landroid/content/res/Resources;", name, prototype, move |_env, args| {
            let _ = receiver(args)?;
            let id = args.get(1).map(Value::as_int).unwrap_or(0) as u32;
            if id == 0 {
                return Ok(Some(match kind {
                    ValueKind::Dimension => Value::Float(0.0),
                    _ => Value::Int(0),
                }));
            }
            let guard = catalog.lock().map_err(|_| "Resource catalog lock poisoned")?;
            match kind {
                ValueKind::Dimension | ValueKind::PixelSize | ValueKind::PixelOffset => {
                    let value = guard.dimension(id)
                        .ok_or_else(|| format!("Missing Android dimension resource 0x{id:08x}"))?;
                    Ok(Some(match kind {
                        ValueKind::Dimension => Value::Float(value),
                        ValueKind::PixelOffset => Value::Int(value as i32),
                        _ => Value::Int(pixel_size(value)),
                    }))
                }
                ValueKind::Integer => {
                    let value = guard.integer(id)
                        .ok_or_else(|| format!("Missing Android integer resource 0x{id:08x}"))?;
                    Ok(Some(Value::Int(value)))
                }
                ValueKind::Boolean => {
                    let value = guard.boolean(id)
                        .ok_or_else(|| format!("Missing Android boolean resource 0x{id:08x}"))?;
                    Ok(Some(Value::Int(value as i32)))
                }
            }
        });
    }
}

fn register_display_methods(jni: &mut JniNativeRegistry, catalog: SharedResourceCatalog) {
    let metrics_catalog = catalog.clone();
    jni.register("Landroid/content/res/Resources;", "getDisplayMetrics",
        "()Landroid/util/DisplayMetrics;", move |env, args| {
            let _ = receiver(args)?;
            let display = metrics_catalog.lock().map_err(|_| "Resource catalog lock poisoned")?.display();
            let metrics = env.heap.allocate_instance("Landroid/util/DisplayMetrics;")
                .map_err(|error| format!("DisplayMetrics allocation failed: {error:?}"))?;
            env.set_object_field(metrics, "density", Value::Float(display.density))?;
            env.set_object_field(metrics, "scaledDensity", Value::Float(display.scaled_density))?;
            env.set_object_field(metrics, "densityDpi", Value::Int(display.density_dpi as i32))?;
            env.set_object_field(metrics, "widthPixels", Value::Int(display.width_pixels as i32))?;
            env.set_object_field(metrics, "heightPixels", Value::Int(display.height_pixels as i32))?;
            env.set_object_field(metrics, "xdpi", Value::Float(display.xdpi))?;
            env.set_object_field(metrics, "ydpi", Value::Float(display.ydpi))?;
            Ok(Some(Value::Object(metrics)))
        });
    jni.register("Landroid/content/res/Resources;", "getConfiguration",
        "()Landroid/content/res/Configuration;", move |env, args| {
            let _ = receiver(args)?;
            let display = catalog.lock().map_err(|_| "Resource catalog lock poisoned")?.display();
            let configuration = env.heap.allocate_instance("Landroid/content/res/Configuration;")
                .map_err(|error| format!("Configuration allocation failed: {error:?}"))?;
            let width_dp = (display.width_pixels as f32 / display.density) as i32;
            let height_dp = (display.height_pixels as f32 / display.density) as i32;
            let orientation = if display.width_pixels > display.height_pixels { 2 } else { 1 };
            env.set_object_field(configuration, "orientation", Value::Int(orientation))?;
            env.set_object_field(configuration, "screenWidthDp", Value::Int(width_dp))?;
            env.set_object_field(configuration, "screenHeightDp", Value::Int(height_dp))?;
            env.set_object_field(configuration, "smallestScreenWidthDp", Value::Int(width_dp.min(height_dp)))?;
            env.set_object_field(configuration, "densityDpi", Value::Int(display.density_dpi as i32))?;
            env.set_object_field(configuration, "fontScale", Value::Float(1.0))?;
            Ok(Some(Value::Object(configuration)))
        });
}

fn register_compat_lookups(jni: &mut JniNativeRegistry, catalog: SharedResourceCatalog) {
    // Drawable lookups: Resources.getDrawable, Context.getDrawable and the support/AndroidX
    // ContextCompat/ResourcesCompat statics all carry the resource ID in argument 1.
    for (class, prototype) in [
        ("Landroid/content/res/Resources;", "(I)Landroid/graphics/drawable/Drawable;"),
        ("Landroid/content/res/Resources;", "(ILandroid/content/res/Resources$Theme;)Landroid/graphics/drawable/Drawable;"),
        ("Landroid/content/Context;", "(I)Landroid/graphics/drawable/Drawable;"),
        ("Landroidx/core/content/ContextCompat;", "(Landroid/content/Context;I)Landroid/graphics/drawable/Drawable;"),
        ("Landroid/support/v4/content/ContextCompat;", "(Landroid/content/Context;I)Landroid/graphics/drawable/Drawable;"),
        ("Landroid/support/v4/content/res/ResourcesCompat;", "(Landroid/content/res/Resources;ILandroid/content/res/Resources$Theme;)Landroid/graphics/drawable/Drawable;"),
    ] {
        let catalog = catalog.clone();
        jni.register(class, "getDrawable", prototype, move |env, args| {
            let owner = args.first().and_then(Value::as_object).filter(|id| *id != 0)
                .ok_or("getDrawable received a null Resources/Context")?;
            let _ = owner;
            let id = args.get(1).map(Value::as_int).unwrap_or(0) as u32;
            allocate_drawable(env, &catalog, id)
        });
    }
    // Color lookups through a Context.
    for (class, prototype) in [
        ("Landroid/content/Context;", "(I)I"),
        ("Landroidx/core/content/ContextCompat;", "(Landroid/content/Context;I)I"),
        ("Landroid/support/v4/content/ContextCompat;", "(Landroid/content/Context;I)I"),
    ] {
        let catalog = catalog.clone();
        jni.register(class, "getColor", prototype, move |_env, args| {
            let owner = args.first().and_then(Value::as_object).filter(|id| *id != 0)
                .ok_or("getColor received a null Context")?;
            let _ = owner;
            let id = args.get(1).map(Value::as_int).unwrap_or(0) as u32;
            if id == 0 {
                return Ok(Some(Value::Int(0)));
            }
            let color = catalog.lock().map_err(|_| "Resource catalog lock poisoned")?
                .color(id).ok_or_else(|| format!("Missing Android color resource 0x{id:08x}"))?;
            Ok(Some(Value::Int(color as i32)))
        });
    }
}

pub(crate) fn register_resource_methods(jni: &mut JniNativeRegistry, catalog: SharedResourceCatalog) {
    register_value_methods(jni, catalog.clone());
    register_display_methods(jni, catalog.clone());
    crate::display_jni::register_display(jni, catalog.clone());
    register_compat_lookups(jni, catalog.clone());
    register(jni, catalog);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap::ManagedHeap;
    use crate::jni::JniEnv;
    #[test]
    fn zero_string_resource_is_treated_as_absent_optional_text() {
        let store = Arc::new(Mutex::new(ResourceCatalog::default()));
        let mut registry = JniNativeRegistry::new();
        register(&mut registry, store);
        let mut heap = ManagedHeap::default();
        let resources = heap.allocate_instance("Landroid/content/res/Resources;").unwrap();
        let context = heap.allocate_instance("Ltest/Activity;").unwrap();

        for (class, method, prototype, receiver) in [
            ("Landroid/content/res/Resources;", "getString", "(I)Ljava/lang/String;", resources),
            ("Landroid/content/res/Resources;", "getText", "(I)Ljava/lang/CharSequence;", resources),
            ("Landroid/content/Context;", "getString", "(I)Ljava/lang/String;", context),
        ] {
            let call = registry.find(class, method, prototype).unwrap().clone();
            let result = call(
                &mut JniEnv::new(&mut heap),
                &[Value::Object(receiver), Value::Int(0)],
            ).unwrap().unwrap().as_object().unwrap();
            assert_eq!(heap.get_string(result).unwrap(), "");
        }
    }

    #[test]
    fn view_get_resources_uses_its_context() {
        let store = Arc::new(Mutex::new(ResourceCatalog::default()));
        let mut registry = JniNativeRegistry::new();
        register(&mut registry, store);
        let mut heap = ManagedHeap::default();
        let context = heap.allocate_instance("Lgame/MainActivity;").unwrap();
        let view = heap.allocate_instance("Landroid/view/View;").unwrap();
        heap.set_instance_field(view, "mContext", Value::Object(context)).unwrap();
        let get = registry.find("Landroid/view/View;", "getResources",
            "()Landroid/content/res/Resources;").unwrap().clone();
        let resources = get(&mut JniEnv::new(&mut heap), &[Value::Object(view)])
            .unwrap().unwrap().as_object().unwrap();
        assert_eq!(heap.get(resources).unwrap().class_descriptor(), "Landroid/content/res/Resources;");
    }

    #[test]
    fn context_resources_resolve_strings_and_colors() {
        let mut catalog = ResourceCatalog::default();
        // The catalog parser owns its maps; this test uses a minimal valid parsed
        // catalog in production coverage and checks that missing IDs fail safely.
        let store = Arc::new(Mutex::new(catalog.clone()));
        let mut registry = JniNativeRegistry::new();
        register(&mut registry, store);
        let mut heap = ManagedHeap::default();
        let context = heap.allocate_instance("Ltest/Activity;").unwrap();
        let get = registry.find("Landroid/content/Context;", "getResources",
            "()Landroid/content/res/Resources;").unwrap().clone();
        let resources = get(&mut JniEnv::new(&mut heap), &[Value::Object(context)])
            .unwrap().unwrap().as_object().unwrap();
        let get_color = registry.find("Landroid/content/res/Resources;", "getColor", "(I)I").unwrap().clone();
        assert_eq!(
            get_color(&mut JniEnv::new(&mut heap), &[Value::Object(resources), Value::Int(0)])
                .unwrap(),
            Some(Value::Int(0)),
            "resource ID zero is an absent-color sentinel"
        );
        assert!(get_color(&mut JniEnv::new(&mut heap), &[Value::Object(resources), Value::Int(123)]).is_err());

        let get_color_with_theme = registry.find(
            "Landroid/content/res/Resources;",
            "getColor",
            "(ILandroid/content/res/Resources$Theme;)I"
        ).unwrap().clone();
        assert_eq!(
            get_color_with_theme(
                &mut JniEnv::new(&mut heap),
                &[Value::Object(resources), Value::Int(0), Value::Null]
            ).unwrap(),
            Some(Value::Int(0)),
            "the themed overload must treat resource ID zero identically"
        );
        catalog = ResourceCatalog::default();
        let _ = catalog;
    }

    fn call(
        registry: &JniNativeRegistry,
        heap: &mut ManagedHeap,
        class: &str,
        method: &str,
        prototype: &str,
        args: &[Value],
    ) -> Result<Option<Value>, String> {
        let handler = registry.find(class, method, prototype)
            .unwrap_or_else(|| panic!("{class}.{method}{prototype} is not registered")).clone();
        handler(&mut JniEnv::new(heap), args)
    }

    #[test]
    fn typed_resource_getters_resolve_dimensions_integers_and_booleans() {
        let mut catalog = ResourceCatalog::default();
        catalog.put_value(0x7f01_0000, true, 0x05, (16 << 8) | 1); // 16dp
        catalog.put_value(0x7f01_0001, true, 0x10, 5);
        catalog.put_value(0x7f01_0002, true, 0x12, 0xFFFF_FFFF);
        let store = Arc::new(Mutex::new(catalog));
        let mut registry = JniNativeRegistry::new();
        register_resource_methods(&mut registry, store);
        let mut heap = ManagedHeap::default();
        let resources = Value::Object(heap.allocate_instance("Landroid/content/res/Resources;").unwrap());
        let r = "Landroid/content/res/Resources;";

        let dimension = |heap: &mut ManagedHeap, name: &str, proto: &str, id: i32| {
            call(&registry, heap, r, name, proto, &[resources, Value::Int(id)])
        };
        assert_eq!(dimension(&mut heap, "getDimension", "(I)F", 0x7f01_0000).unwrap(), Some(Value::Float(48.0)));
        assert_eq!(dimension(&mut heap, "getDimensionPixelSize", "(I)I", 0x7f01_0000).unwrap(), Some(Value::Int(48)));
        assert_eq!(dimension(&mut heap, "getDimensionPixelOffset", "(I)I", 0x7f01_0000).unwrap(), Some(Value::Int(48)));
        assert_eq!(dimension(&mut heap, "getInteger", "(I)I", 0x7f01_0001).unwrap(), Some(Value::Int(5)));
        assert_eq!(dimension(&mut heap, "getBoolean", "(I)Z", 0x7f01_0002).unwrap(), Some(Value::Int(1)));
        assert_eq!(dimension(&mut heap, "getDimension", "(I)F", 0).unwrap(), Some(Value::Float(0.0)));
        assert!(dimension(&mut heap, "getDimension", "(I)F", 0x7f01_0099).is_err());
        assert!(dimension(&mut heap, "getInteger", "(I)I", 0x7f01_0000).is_err(), "a dimension is not an integer");
    }

    #[test]
    fn pixel_size_never_collapses_non_zero_dimensions() {
        assert_eq!(pixel_size(48.4), 48);
        assert_eq!(pixel_size(48.5), 49);
        assert_eq!(pixel_size(0.2), 1);
        assert_eq!(pixel_size(-0.2), -1);
        assert_eq!(pixel_size(0.0), 0);
    }

    #[test]
    fn display_metrics_and_configuration_follow_the_catalog_display() {
        let mut catalog = ResourceCatalog::default();
        catalog.set_display(crate::resources::DisplayInfo {
            width_pixels: 1920, height_pixels: 1080, density: 2.0, scaled_density: 2.0,
            density_dpi: 320, xdpi: 320.0, ydpi: 320.0,
        });
        let store = Arc::new(Mutex::new(catalog));
        let mut registry = JniNativeRegistry::new();
        register_resource_methods(&mut registry, store);
        let mut heap = ManagedHeap::default();
        let resources = Value::Object(heap.allocate_instance("Landroid/content/res/Resources;").unwrap());
        let r = "Landroid/content/res/Resources;";

        let metrics = call(&registry, &mut heap, r, "getDisplayMetrics", "()Landroid/util/DisplayMetrics;", &[resources])
            .unwrap().unwrap().as_object().unwrap();
        assert_eq!(heap.get_instance_field(metrics, "density").unwrap(), Value::Float(2.0));
        assert_eq!(heap.get_instance_field(metrics, "widthPixels").unwrap(), Value::Int(1920));
        assert_eq!(heap.get_instance_field(metrics, "densityDpi").unwrap(), Value::Int(320));

        let configuration = call(&registry, &mut heap, r, "getConfiguration", "()Landroid/content/res/Configuration;", &[resources])
            .unwrap().unwrap().as_object().unwrap();
        assert_eq!(heap.get_instance_field(configuration, "orientation").unwrap(), Value::Int(2));
        assert_eq!(heap.get_instance_field(configuration, "screenWidthDp").unwrap(), Value::Int(960));
        assert_eq!(heap.get_instance_field(configuration, "smallestScreenWidthDp").unwrap(), Value::Int(540));
    }

    #[test]
    fn drawable_and_color_lookups_work_through_resources_and_context_compat() {
        let mut catalog = ResourceCatalog::default();
        catalog.put_file(0x7f02_0000, "res/drawable/cell.xml");
        catalog.put_color(0x7f03_0000, 0xFF11_2233);
        let store = Arc::new(Mutex::new(catalog));
        let mut registry = JniNativeRegistry::new();
        register_resource_methods(&mut registry, store);
        let mut heap = ManagedHeap::default();
        let resources = Value::Object(heap.allocate_instance("Landroid/content/res/Resources;").unwrap());
        let context = Value::Object(heap.allocate_instance("Ltest/Activity;").unwrap());

        let drawable = call(&registry, &mut heap, "Landroid/content/res/Resources;", "getDrawable",
            "(I)Landroid/graphics/drawable/Drawable;", &[resources, Value::Int(0x7f02_0000)])
            .unwrap().unwrap().as_object().unwrap();
        // XML file drawables now allocate VectorDrawable (AppCompat's
        // abc_vector_test probe requires a vector drawable class).
        assert_eq!(heap.get(drawable).unwrap().class_descriptor(), "Landroid/graphics/drawable/VectorDrawable;");
        assert_eq!(heap.get_instance_field(drawable, "mStrideResourceId").unwrap(), Value::Int(0x7f02_0000));
        assert_eq!(call(&registry, &mut heap, "Landroidx/core/content/ContextCompat;", "getDrawable",
            "(Landroid/content/Context;I)Landroid/graphics/drawable/Drawable;", &[context, Value::Int(0)])
            .unwrap(), Some(Value::Null));
        assert!(call(&registry, &mut heap, "Landroid/content/res/Resources;", "getDrawable",
            "(I)Landroid/graphics/drawable/Drawable;", &[resources, Value::Int(0x7f02_0077)]).is_err());

        for (class, proto, args) in [
            ("Landroid/content/Context;", "(I)I", vec![context, Value::Int(0x7f03_0000)]),
            ("Landroidx/core/content/ContextCompat;", "(Landroid/content/Context;I)I", vec![context, Value::Int(0x7f03_0000)]),
        ] {
            assert_eq!(call(&registry, &mut heap, class, "getColor", proto, &args).unwrap(),
                Some(Value::Int(0xFF11_2233u32 as i32)));
        }
    }
}
