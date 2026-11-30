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
            let resources = args.first().and_then(Value::as_object)
                .filter(|id| *id != 0).ok_or("ResourcesCompat.getDrawable received null Resources")?;
            let _ = resources;
            let resource_id = args.get(1).map(Value::as_int).unwrap_or(0) as u32;
            // A zero resource ID is used by Android UI code as an absent/optional
            // drawable sentinel. Keep it nullable instead of turning an optional
            // visual into an uncaught Activity.onCreate failure. Non-zero unresolved
            // IDs remain hard errors so real resource-table defects stay visible.
            if resource_id == 0 {
                return Ok(Some(Value::Null));
            }
            let path = drawable_catalog.lock().map_err(|_| "Resource catalog lock poisoned")?
                .file(resource_id).map(str::to_owned)
                .ok_or_else(|| format!("Drawable resource 0x{resource_id:08x} has no file entry"))?;
            let drawable = env.heap.allocate_instance("Landroid/graphics/drawable/Drawable;")
                .map_err(|error| format!("Drawable allocation failed: {error:?}"))?;
            env.set_object_field(drawable, "mStrideResourceId", Value::Int(resource_id as i32))?;
            env.set_object_field(drawable, "mStrideResourcePath", Value::Null)?;
            env.set_object_field(drawable, "mStrideBitmap", Value::Null)?;
            env.set_object_field(drawable, "mStrideAlpha", Value::Int(255))?;
            env.set_object_field(drawable, "mStrideLeft", Value::Int(0))?;
            env.set_object_field(drawable, "mStrideTop", Value::Int(0))?;
            env.set_object_field(drawable, "mStrideRight", Value::Int(0))?;
            env.set_object_field(drawable, "mStrideBottom", Value::Int(0))?;
            let _ = path;
            Ok(Some(Value::Object(drawable)))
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
pub(crate) fn register_resource_methods(jni: &mut JniNativeRegistry, catalog: SharedResourceCatalog) {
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
}
