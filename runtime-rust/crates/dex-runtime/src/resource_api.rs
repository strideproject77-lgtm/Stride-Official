//! Guest-facing `Resources`, `TypedArray`, `Theme`, `ColorStateList` and asset APIs.
//!
//! Every method resolves real values from the parsed catalog or package assets.
//! A resource that cannot be resolved raises an error naming the ID.
//!
//! Known limit: XML `AttributeSet` values are not applied by
//! `obtainStyledAttributes`; only theme and default-style values are resolved.
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use crate::jni::{JniEnv, JniNativeRegistry};
use crate::resource_format::{format_java, FormatArg};
use crate::resource_jni::SharedResourceCatalog;
use crate::resources::{
    decode_dimension, ResValue, ResourceCatalog, TYPE_ATTRIBUTE, TYPE_DIMENSION, TYPE_FIRST_COLOR,
    TYPE_FLOAT, TYPE_INT_BOOLEAN, TYPE_INT_DEC, TYPE_LAST_INT, TYPE_NULL, TYPE_REFERENCE,
    TYPE_STRING,
};
use crate::types::Value;

/// Package asset bytes shared by the renderer and guest `AssetManager`.
pub type SharedAssets = Arc<Mutex<HashMap<String, Arc<[u8]>>>>;

const RESOURCES: &str = "Landroid/content/res/Resources;";
const CONTEXT: &str = "Landroid/content/Context;";
const THEME: &str = "Landroid/content/res/Resources$Theme;";
const TYPED_ARRAY: &str = "Landroid/content/res/TypedArray;";
const COLOR_STATE_LIST: &str = "Landroid/content/res/ColorStateList;";
const ASSET_MANAGER: &str = "Landroid/content/res/AssetManager;";
const INPUT_STREAM: &str = "Ljava/io/InputStream;";
const MAX_ATTRIBUTES: usize = 4096;

fn object(args: &[Value], index: usize, what: &str) -> Result<u32, String> {
    args.get(index).and_then(Value::as_object).filter(|id| *id != 0)
        .ok_or_else(|| format!("{what} is null"))
}

fn int(args: &[Value], index: usize) -> i32 {
    args.get(index).map(Value::as_int).unwrap_or(0)
}

fn lock(catalog: &SharedResourceCatalog) -> Result<std::sync::MutexGuard<'_, ResourceCatalog>, String> {
    catalog.lock().map_err(|_| "Resource catalog lock poisoned".to_owned())
}

/// A cheap snapshot, so heap allocation never happens while the lock is held.
fn snapshot(catalog: &SharedResourceCatalog) -> Result<ResourceCatalog, String> {
    Ok(lock(catalog)?.clone())
}

fn new_object(env: &mut JniEnv<'_>, class: &str) -> Result<u32, String> {
    env.heap.allocate_instance(class).map_err(|error| format!("{class} allocation failed: {error:?}"))
}

fn new_string(env: &mut JniEnv<'_>, text: &str) -> Result<Value, String> {
    env.heap.allocate_string(text).map(Value::Object)
        .map_err(|error| format!("string allocation failed: {error:?}"))
}

fn string_arg(env: &JniEnv<'_>, args: &[Value], index: usize, what: &str) -> Result<String, String> {
    let id = object(args, index, what)?;
    env.heap.get_string(id).map(str::to_owned).map_err(|error| format!("{what} is not a String: {error:?}"))
}

fn optional_string(env: &JniEnv<'_>, args: &[Value], index: usize) -> String {
    args.get(index).and_then(Value::as_object)
        .and_then(|id| env.heap.get_string(id).ok()).unwrap_or("").to_owned()
}

fn int_array(env: &JniEnv<'_>, id: u32, limit: usize) -> Result<Vec<i32>, String> {
    let length = env.heap.array_length(id).map_err(|error| format!("int[] lookup failed: {error:?}"))?;
    if length > limit {
        return Err(format!("int[] of {length} elements exceeds the limit of {limit}"));
    }
    (0..length).map(|index| env.heap.get_array_element(id, index as i32).map(|value| value.as_int())
        .map_err(|error| format!("int[] read failed: {error:?}"))).collect()
}

fn new_array(env: &mut JniEnv<'_>, descriptor: &str, values: &[Value]) -> Result<u32, String> {
    let length = i32::try_from(values.len()).map_err(|_| "array too large".to_owned())?;
    let array = env.heap.allocate_array(descriptor, length)
        .map_err(|error| format!("{descriptor} allocation failed: {error:?}"))?;
    for (index, value) in values.iter().enumerate() {
        env.heap.set_array_element(array, index as i32, *value)
            .map_err(|error| format!("{descriptor} write failed: {error:?}"))?;
    }
    Ok(array)
}

fn string_array_object(env: &mut JniEnv<'_>, class: &str, items: &[Option<String>]) -> Result<Value, String> {
    let mut values = Vec::with_capacity(items.len());
    for item in items {
        values.push(match item {
            Some(text) => new_string(env, text)?,
            None => Value::Null,
        });
    }
    new_array(env, class, &values).map(Value::Object)
}

/// Unboxes a guest `Object[]` into formatter arguments.
pub fn format_arguments(env: &JniEnv<'_>, array: Value) -> Result<Vec<FormatArg>, String> {
    let Some(array) = array.as_object().filter(|id| *id != 0) else { return Ok(Vec::new()) };
    let length = env.heap.array_length(array)
        .map_err(|error| format!("format argument array is invalid: {error:?}"))?;
    let mut arguments = Vec::with_capacity(length.min(256));
    for index in 0..length {
        let element = env.heap.get_array_element(array, index as i32)
            .map_err(|error| format!("format argument read failed: {error:?}"))?;
        let Some(id) = element.as_object().filter(|id| *id != 0) else {
            arguments.push(FormatArg::Null);
            continue;
        };
        if let Ok(text) = env.heap.get_string(id) {
            arguments.push(FormatArg::Str(text.to_owned()));
            continue;
        }
        let class = env.heap.get(id).map_err(|error| format!("format argument lookup failed: {error:?}"))?
            .class_descriptor().to_owned();
        let field = |name: &str| env.get_object_field(id, name);
        arguments.push(match class.as_str() {
            "Ljava/lang/Integer;" | "Ljava/lang/Short;" | "Ljava/lang/Byte;" => FormatArg::Int32(field("value")?.as_int()),
            "Ljava/lang/Long;" => FormatArg::Int(field("value")?.as_long()),
            "Ljava/lang/Float;" | "Ljava/lang/Double;" => FormatArg::Float(field("value")?.as_double()),
            "Ljava/lang/Boolean;" => FormatArg::Bool(field("value")?.as_int() != 0),
            "Ljava/lang/Character;" => FormatArg::Char(char::from_u32(field("value")?.as_int() as u32).unwrap_or('\u{fffd}')),
            "Ljava/lang/StringBuilder;" => {
                let text = field("__stride_builder_value")?.as_object()
                    .and_then(|text| env.heap.get_string(text).ok()).unwrap_or("").to_owned();
                FormatArg::Str(text)
            }
            other => return Err(format!("format does not support argument type {other}")),
        });
    }
    Ok(arguments)
}

/// Picks the default (no required state) color of a `<selector>` color resource.
fn color_state_default(
    catalog: &ResourceCatalog,
    assets: &SharedAssets,
    path: &str,
) -> Result<u32, String> {
    let bytes = assets.lock().map_err(|_| "asset store lock poisoned")?.get(path).cloned()
        .ok_or_else(|| format!("color resource file {path} was not supplied by the package"))?;
    let root = stride_axml::parse_layout_tree(&bytes)
        .map_err(|error| format!("color state list {path} could not be parsed: {error:?}"))?;
    let item = crate::drawable_xml::default_state_item(&root)
        .ok_or_else(|| format!("color state list {path} has no default item"))?;
    let color = item.attributes.get("color")
        .ok_or_else(|| format!("color state list {path} item has no color"))?;
    let color = crate::drawable_xml::color_value(catalog, color)
        .ok_or_else(|| format!("color state list {path} has unresolved color {color}"))?;
    let alpha = item.attributes.get("alpha").and_then(|value| value.parse::<f32>().ok());
    Ok(match alpha {
        Some(alpha) => {
            let scaled = (((color >> 24) as f32) * alpha.clamp(0.0, 1.0)) as u32;
            (color & 0x00ff_ffff) | (scaled << 24)
        }
        None => color,
    })
}

/// A color resource, following a color state list to its default color.
pub fn resolve_color(catalog: &ResourceCatalog, assets: &SharedAssets, id: u32) -> Result<u32, String> {
    if let Some(color) = catalog.color(id) {
        return Ok(color);
    }
    match catalog.file(id) {
        Some(path) if path.ends_with(".xml") => color_state_default(catalog, assets, path),
        _ => Err(format!("Missing Android color resource 0x{id:08x}")),
    }
}

fn color_state_list(env: &mut JniEnv<'_>, color: u32) -> Result<Value, String> {
    let list = new_object(env, COLOR_STATE_LIST)?;
    env.set_object_field(list, "__stride_default_color", Value::Int(color as i32))?;
    Ok(Value::Object(list))
}

/// Writes an `android.util.TypedValue`.
fn write_typed_value(
    env: &mut JniEnv<'_>,
    target: u32,
    value: &ResValue,
    resource_id: u32,
) -> Result<(), String> {
    env.set_object_field(target, "type", Value::Int(i32::from(value.data_type)))?;
    env.set_object_field(target, "data", Value::Int(value.data as i32))?;
    env.set_object_field(target, "resourceId", Value::Int(resource_id as i32))?;
    let text = match value.text.as_deref() {
        Some(text) => new_string(env, text)?,
        None => Value::Null,
    };
    env.set_object_field(target, "string", text)
}

// --- Themes -----------------------------------------------------------------

/// Applied `(style, force)` pairs of a guest theme, oldest first.
fn theme_styles(env: &JniEnv<'_>, theme: u32) -> Result<Vec<(u32, bool)>, String> {
    let count = env.get_object_field(theme, "__stride_theme_count")?.as_int().clamp(0, 64);
    (0..count).map(|index| {
        Ok((
            env.get_object_field(theme, &format!("__stride_theme_style{index}"))?.as_int() as u32,
            env.get_object_field(theme, &format!("__stride_theme_force{index}"))?.as_int() != 0,
        ))
    }).collect()
}

fn apply_style(env: &mut JniEnv<'_>, theme: u32, style: u32, force: bool) -> Result<(), String> {
    if style == 0 {
        return Ok(());
    }
    let count = env.get_object_field(theme, "__stride_theme_count")?.as_int().clamp(0, 64);
    if count == 64 {
        return Err("theme has too many applied styles".into());
    }
    env.set_object_field(theme, &format!("__stride_theme_style{count}"), Value::Int(style as i32))?;
    env.set_object_field(theme, &format!("__stride_theme_force{count}"), Value::Int(i32::from(force)))?;
    env.set_object_field(theme, "__stride_theme_count", Value::Int(count + 1))
}

fn theme_map(catalog: &ResourceCatalog, styles: &[(u32, bool)]) -> BTreeMap<u32, ResValue> {
    let mut map = BTreeMap::new();
    for (style, force) in styles {
        for (attribute, value) in catalog.style(*style).unwrap_or_default() {
            if *force {
                map.insert(attribute, value);
            } else {
                map.entry(attribute).or_insert(value);
            }
        }
    }
    map
}

/// Follows `?attr` and `@ref` links to the concrete value and its source ID.
fn resolve_in_theme(
    catalog: &ResourceCatalog,
    theme: &BTreeMap<u32, ResValue>,
    mut value: ResValue,
) -> Option<(u32, ResValue)> {
    let mut source = 0;
    for _ in 0..20 {
        match value.data_type {
            TYPE_ATTRIBUTE => value = theme.get(&value.data)?.clone(),
            TYPE_REFERENCE if value.data != 0 => {
                source = value.data;
                match catalog.resolve(value.data) {
                    Some((id, next)) => {
                        source = id;
                        value = next.clone();
                    }
                    // A reference to a bag (style, array) stays a reference.
                    None => return Some((source, value)),
                }
            }
            _ => return Some((source, value)),
        }
    }
    None
}

fn context_theme(
    env: &mut JniEnv<'_>,
    catalog: &ResourceCatalog,
    context: u32,
) -> Result<u32, String> {
    if let Some(theme) = env.get_object_field(context, "__stride_theme")?.as_object().filter(|id| *id != 0) {
        return Ok(theme);
    }
    // A manifest that declares no android:theme (or one the table could not
    // resolve) leaves default_theme 0. AppCompatActivity-based activities
    // then fail their "use a Theme.AppCompat theme" check on real attribute
    // lookups. Fall back to the app's own "AppTheme" style first (the
    // conventional name from the Android Studio template) and then the
    // support library's own "Theme.AppCompat" style so the theme map contains
    // the attributes AppCompat resolves instead of being empty.
    let mut style = catalog.default_theme();
    if style == 0 {
        let package = env.package_name().unwrap_or("");
        for candidate in ["AppTheme", "Theme.AppCompat.Light", "Theme.AppCompat"] {
            let resolved = catalog.identifier(candidate, "style", package);
            if resolved != 0 && catalog.style(resolved).is_some() {
                style = resolved;
                break;
            }
        }
    }
    let theme = new_object(env, THEME)?;
    apply_style(env, theme, style, true)?;
    env.set_object_field(context, "__stride_theme", Value::Object(theme))?;
    Ok(theme)
}

/// The theme the manifest assigns to `activity` (falling back to the application
/// theme). `activity` is a fully qualified class name.
pub(crate) fn manifest_theme(manifest: &stride_axml::XmlNode, package: &str, activity: Option<&str>) -> Option<u32> {
    let theme = |node: &stride_axml::XmlNode| {
        node.attributes.get("theme")
            .and_then(|value| u32::from_str_radix(value.strip_prefix("@0x")?, 16).ok())
            .filter(|id| *id != 0)
    };
    let qualified = |name: &str| {
        if name.starts_with('.') {
            format!("{package}{name}")
        } else if name.contains('.') {
            name.to_owned()
        } else {
            format!("{package}.{name}")
        }
    };
    let application = manifest.children.iter().find(|node| node.name == "application")?;
    application.children.iter()
        .filter(|node| node.name == "activity" || node.name == "activity-alias")
        .find(|node| activity.is_some_and(|wanted| {
            node.attributes.get("name").is_some_and(|name| qualified(name) == wanted)
        }))
        .and_then(theme)
        .or_else(|| theme(application))
}

// --- TypedArray --------------------------------------------------------------

fn typed_array(
    env: &mut JniEnv<'_>,
    entries: &[Option<(u32, ResValue)>],
) -> Result<Value, String> {
    if entries.len() > MAX_ATTRIBUTES {
        return Err("TypedArray exceeds the attribute limit".into());
    }
    let array = new_object(env, TYPED_ARRAY)?;
    env.set_object_field(array, "__stride_typed_length", Value::Int(entries.len() as i32))?;
    for (index, entry) in entries.iter().enumerate() {
        let Some((source, value)) = entry else { continue };
        for (name, field) in [
            ("type", Value::Int(i32::from(value.data_type))),
            ("data", Value::Int(value.data as i32)),
            ("source", Value::Int(*source as i32)),
        ] {
            env.set_object_field(array, &format!("__stride_typed_{name}{index}"), field)?;
        }
        if let Some(text) = value.text.as_deref() {
            let text = new_string(env, text)?;
            env.set_object_field(array, &format!("__stride_typed_text{index}"), text)?;
        }
    }
    Ok(Value::Object(array))
}

struct Slot {
    data_type: u8,
    data: u32,
    source: u32,
    text: Value,
}

fn slot(env: &JniEnv<'_>, args: &[Value]) -> Result<Option<Slot>, String> {
    let array = object(args, 0, "TypedArray receiver")?;
    if env.get_object_field(array, "__stride_typed_recycled")?.as_int() != 0 {
        return Err("TypedArray used after recycle()".into());
    }
    let index = int(args, 1);
    let length = env.get_object_field(array, "__stride_typed_length")?.as_int();
    if index < 0 || index >= length {
        return Err(format!("TypedArray index {index} out of range 0..{length}"));
    }
    let field = |name: &str| env.get_object_field(array, &format!("__stride_typed_{name}{index}"));
    let data_type = field("type")?.as_int() as u8;
    if data_type == TYPE_NULL {
        return Ok(None);
    }
    let text = match field("text")? {
        Value::Object(id) => Value::Object(id),
        _ => Value::Null,
    };
    Ok(Some(Slot { data_type, data: field("data")?.as_int() as u32, source: field("source")?.as_int() as u32, text }))
}

fn register_typed_array(jni: &mut JniNativeRegistry, catalog: SharedResourceCatalog, assets: SharedAssets) {
    for name in ["length", "getIndexCount"] {
        let counts_present = name == "getIndexCount";
        jni.register(TYPED_ARRAY, name, "()I", move |env, args| {
            let array = object(args, 0, "TypedArray receiver")?;
            let length = env.get_object_field(array, "__stride_typed_length")?.as_int();
            if !counts_present {
                return Ok(Some(Value::Int(length)));
            }
            let mut present = 0;
            for index in 0..length {
                present += i32::from(env.get_object_field(array, &format!("__stride_typed_type{index}"))?.as_int() != 0);
            }
            Ok(Some(Value::Int(present)))
        });
    }
    jni.register(TYPED_ARRAY, "getIndex", "(I)I", |env, args| {
        let array = object(args, 0, "TypedArray receiver")?;
        let wanted = int(args, 1);
        let length = env.get_object_field(array, "__stride_typed_length")?.as_int();
        let mut seen = 0;
        for index in 0..length {
            if env.get_object_field(array, &format!("__stride_typed_type{index}"))?.as_int() != 0 {
                if seen == wanted {
                    return Ok(Some(Value::Int(index)));
                }
                seen += 1;
            }
        }
        Err(format!("TypedArray.getIndex({wanted}) out of range"))
    });
    jni.register(TYPED_ARRAY, "hasValue", "(I)Z", |env, args| {
        Ok(Some(Value::Int(i32::from(slot(env, args)?.is_some()))))
    });
    jni.register(TYPED_ARRAY, "recycle", "()V", |env, args| {
        let array = object(args, 0, "TypedArray receiver")?;
        env.set_object_field(array, "__stride_typed_recycled", Value::Int(1))?;
        Ok(None)
    });
    jni.register(TYPED_ARRAY, "getResourceId", "(II)I", |env, args| {
        let source = slot(env, args)?.map(|slot| slot.source).filter(|id| *id != 0);
        Ok(Some(Value::Int(source.map_or_else(|| int(args, 2), |id| id as i32))))
    });
    for (name, prototype) in [("getInt", "(II)I"), ("getInteger", "(II)I"), ("getColor", "(II)I")] {
        let catalog = catalog.clone();
        let assets = assets.clone();
        let is_color = name == "getColor";
        jni.register(TYPED_ARRAY, name, prototype, move |env, args| {
            let Some(slot) = slot(env, args)? else { return Ok(Some(Value::Int(int(args, 2)))) };
            if (TYPE_INT_DEC..=TYPE_LAST_INT).contains(&slot.data_type) {
                return Ok(Some(Value::Int(slot.data as i32)));
            }
            if is_color && slot.source != 0 {
                let catalog = snapshot(&catalog)?;
                return Ok(Some(Value::Int(resolve_color(&catalog, &assets, slot.source)? as i32)));
            }
            Err(format!("TypedArray.{name}: value type 0x{:02x} is not an integer", slot.data_type))
        });
    }
    jni.register(TYPED_ARRAY, "getBoolean", "(IZ)Z", |env, args| {
        let value = match slot(env, args)? {
            None => int(args, 2),
            Some(slot) if (TYPE_INT_DEC..=TYPE_LAST_INT).contains(&slot.data_type) => i32::from(slot.data != 0),
            Some(slot) => return Err(format!("TypedArray.getBoolean: value type 0x{:02x}", slot.data_type)),
        };
        Ok(Some(Value::Int(value)))
    });
    jni.register(TYPED_ARRAY, "getFloat", "(IF)F", |env, args| {
        let value = match slot(env, args)? {
            None => args.get(2).map(Value::as_float).unwrap_or(0.0),
            Some(slot) if slot.data_type == TYPE_FLOAT => f32::from_bits(slot.data),
            Some(slot) if (TYPE_INT_DEC..=TYPE_LAST_INT).contains(&slot.data_type) => slot.data as i32 as f32,
            Some(slot) => return Err(format!("TypedArray.getFloat: value type 0x{:02x}", slot.data_type)),
        };
        Ok(Some(Value::Float(value)))
    });
    for (name, prototype) in [
        ("getDimension", "(IF)F"),
        ("getDimensionPixelSize", "(II)I"),
        ("getDimensionPixelOffset", "(II)I"),
    ] {
        let catalog = catalog.clone();
        jni.register(TYPED_ARRAY, name, prototype, move |env, args| {
            let Some(slot) = slot(env, args)? else {
                return Ok(Some(args.get(2).copied().unwrap_or(Value::Int(0))));
            };
            if slot.data_type != TYPE_DIMENSION {
                return Err(format!("TypedArray.{name}: value type 0x{:02x} is not a dimension", slot.data_type));
            }
            let pixels = decode_dimension(slot.data, &lock(&catalog)?.display())
                .ok_or("TypedArray dimension has an unknown unit")?;
            Ok(Some(match name {
                "getDimension" => Value::Float(pixels),
                "getDimensionPixelOffset" => Value::Int(pixels as i32),
                _ => Value::Int(crate::resource_jni::pixel_size(pixels)),
            }))
        });
    }
    for (name, prototype) in [
        ("getString", "(I)Ljava/lang/String;"),
        ("getText", "(I)Ljava/lang/CharSequence;"),
    ] {
        jni.register(TYPED_ARRAY, name, prototype, |env, args| {
            let Some(slot) = slot(env, args)? else { return Ok(Some(Value::Null)) };
            Ok(Some(match slot.data_type {
                TYPE_STRING => slot.text,
                TYPE_INT_BOOLEAN => new_string(env, if slot.data != 0 { "true" } else { "false" })?,
                TYPE_INT_DEC => new_string(env, &(slot.data as i32).to_string())?,
                other => return Err(format!("TypedArray.getString: unsupported value type 0x{other:02x}")),
            }))
        });
    }
    let drawable_catalog = catalog.clone();
    jni.register(TYPED_ARRAY, "getDrawable", "(I)Landroid/graphics/drawable/Drawable;", move |env, args| {
        let Some(slot) = slot(env, args)? else { return Ok(Some(Value::Null)) };
        if slot.source != 0 {
            return crate::resource_jni::allocate_drawable(env, &drawable_catalog, slot.source);
        }
        if (TYPE_FIRST_COLOR..=TYPE_LAST_INT).contains(&slot.data_type) {
            return crate::resource_jni::color_drawable(env, slot.data);
        }
        Err("TypedArray.getDrawable: value is neither a resource nor a color".into())
    });
    jni.register(TYPED_ARRAY, "getColorStateList", "(I)Landroid/content/res/ColorStateList;", move |env, args| {
        let Some(slot) = slot(env, args)? else { return Ok(Some(Value::Null)) };
        let color = if (TYPE_FIRST_COLOR..=TYPE_LAST_INT).contains(&slot.data_type) {
            slot.data
        } else {
            resolve_color(&snapshot(&catalog)?, &assets, slot.source)?
        };
        color_state_list(env, color).map(Some)
    });
}

/// `obtainStyledAttributes` for the theme-and-style precedence this runtime supports:
/// explicit style resource, then theme `defStyleAttr`, then `defStyleRes`, then theme.
fn styled_attributes(
    env: &mut JniEnv<'_>,
    catalog: &ResourceCatalog,
    styles: &[(u32, bool)],
    style_resource: u32,
    default_attribute: u32,
    default_resource: u32,
    attributes: u32,
) -> Result<Value, String> {
    let wanted = int_array(env, attributes, MAX_ATTRIBUTES)?;
    let theme = theme_map(catalog, styles);
    let explicit = catalog.style(style_resource).unwrap_or_default();
    let from_attribute = theme.get(&default_attribute)
        .filter(|_| default_attribute != 0)
        .filter(|value| value.data_type == TYPE_REFERENCE)
        .and_then(|value| catalog.style(value.data));
    let fallback = match from_attribute {
        Some(style) => style,
        None => catalog.style(default_resource).unwrap_or_default(),
    };
    let entries: Vec<_> = wanted.iter().map(|attribute| {
        let attribute = *attribute as u32;
        explicit.get(&attribute)
            .or_else(|| fallback.get(&attribute))
            .or_else(|| theme.get(&attribute))
            .and_then(|value| resolve_in_theme(catalog, &theme, value.clone()))
    }).collect();
    typed_array(env, &entries)
}

fn register_themes(jni: &mut JniNativeRegistry, catalog: SharedResourceCatalog) {
    let lookup = catalog.clone();
    jni.register(CONTEXT, "getTheme", "()Landroid/content/res/Resources$Theme;", move |env, args| {
        let context = object(args, 0, "Context")?;
        let catalog = snapshot(&lookup)?;
        context_theme(env, &catalog, context).map(|theme| Some(Value::Object(theme)))
    });
    let lookup = catalog.clone();
    jni.register(CONTEXT, "setTheme", "(I)V", move |env, args| {
        let context = object(args, 0, "Context")?;
        let catalog = snapshot(&lookup)?;
        let theme = context_theme(env, &catalog, context)?;
        apply_style(env, theme, int(args, 1) as u32, true)?;
        Ok(None)
    });
    jni.register(RESOURCES, "newTheme", "()Landroid/content/res/Resources$Theme;", |env, _args| {
        new_object(env, THEME).map(|theme| Some(Value::Object(theme)))
    });
    jni.register(THEME, "applyStyle", "(IZ)V", |env, args| {
        let theme = object(args, 0, "Theme")?;
        apply_style(env, theme, int(args, 1) as u32, int(args, 2) != 0)?;
        Ok(None)
    });
    let lookup = catalog.clone();
    jni.register(THEME, "resolveAttribute", "(ILandroid/util/TypedValue;Z)Z", move |env, args| {
        let theme = object(args, 0, "Theme")?;
        let out = object(args, 2, "TypedValue")?;
        let catalog = snapshot(&lookup)?;
        let map = theme_map(&catalog, &theme_styles(env, theme)?);
        let Some(raw) = map.get(&(int(args, 1) as u32)).cloned() else { return Ok(Some(Value::Int(0))) };
        let resolve_references = int(args, 3) != 0;
        let resolved = if resolve_references || raw.data_type == TYPE_ATTRIBUTE {
            resolve_in_theme(&catalog, &map, raw)
        } else {
            let source = if raw.data_type == TYPE_REFERENCE { raw.data } else { 0 };
            Some((source, raw))
        };
        let Some((source, value)) = resolved else { return Ok(Some(Value::Int(0))) };
        write_typed_value(env, out, &value, source)?;
        Ok(Some(Value::Int(1)))
    });
    // (class, prototype, style index, attrs index, defStyleAttr index, defStyleRes index)
    for (class, prototype, style, attributes, default_attribute, default_resource) in [
        (THEME, "([I)Landroid/content/res/TypedArray;", 0, 1, 0, 0),
        (THEME, "(I[I)Landroid/content/res/TypedArray;", 1, 2, 0, 0),
        (THEME, "(Landroid/util/AttributeSet;[III)Landroid/content/res/TypedArray;", 0, 2, 3, 4),
        (CONTEXT, "([I)Landroid/content/res/TypedArray;", 0, 1, 0, 0),
        (CONTEXT, "(I[I)Landroid/content/res/TypedArray;", 1, 2, 0, 0),
        (CONTEXT, "(Landroid/util/AttributeSet;[I)Landroid/content/res/TypedArray;", 0, 2, 0, 0),
        (CONTEXT, "(Landroid/util/AttributeSet;[III)Landroid/content/res/TypedArray;", 0, 2, 3, 4),
    ] {
        let lookup = catalog.clone();
        jni.register(class, "obtainStyledAttributes", prototype, move |env, args| {
            let receiver = object(args, 0, "obtainStyledAttributes receiver")?;
            let catalog = snapshot(&lookup)?;
            let theme = if class == THEME { receiver } else { context_theme(env, &catalog, receiver)? };
            let styles = theme_styles(env, theme)?;
            let optional = |index: usize| if index == 0 { 0 } else { int(args, index) as u32 };
            let attributes = object(args, attributes, "attribute array")?;
            styled_attributes(env, &catalog, &styles, optional(style), optional(default_attribute),
                optional(default_resource), attributes).map(Some)
        });
    }
}

// --- Resources ----------------------------------------------------------------

fn register_text_and_arrays(jni: &mut JniNativeRegistry, catalog: SharedResourceCatalog) {
    for class in [RESOURCES, CONTEXT] {
        let catalog = catalog.clone();
        jni.register(class, "getString", "(I[Ljava/lang/Object;)Ljava/lang/String;", move |env, args| {
            object(args, 0, "getString receiver")?;
            let id = int(args, 1) as u32;
            let template = lock(&catalog)?.string(id)
                .ok_or_else(|| format!("Missing Android string resource 0x{id:08x}"))?.to_owned();
            let arguments = format_arguments(env, args.get(2).copied().unwrap_or(Value::Null))?;
            new_string(env, &format_java(&template, &arguments)?).map(Some)
        });
    }
    for (name, prototype, class) in [
        ("getStringArray", "(I)[Ljava/lang/String;", "[Ljava/lang/String;"),
        ("getTextArray", "(I)[Ljava/lang/CharSequence;", "[Ljava/lang/CharSequence;"),
    ] {
        let catalog = catalog.clone();
        jni.register(RESOURCES, name, prototype, move |env, args| {
            object(args, 0, "Resources receiver")?;
            let id = int(args, 1) as u32;
            let items = lock(&catalog)?.string_array(id)
                .ok_or_else(|| format!("Missing Android array resource 0x{id:08x}"))?;
            string_array_object(env, class, &items).map(Some)
        });
    }
    let lookup = catalog.clone();
    jni.register(RESOURCES, "getIntArray", "(I)[I", move |env, args| {
        object(args, 0, "Resources receiver")?;
        let id = int(args, 1) as u32;
        let items = lock(&lookup)?.int_array(id)
            .ok_or_else(|| format!("Missing Android array resource 0x{id:08x}"))?;
        let values: Vec<Value> = items.into_iter().map(Value::Int).collect();
        new_array(env, "[I", &values).map(|array| Some(Value::Object(array)))
    });
    for (name, prototype, formatted) in [
        ("getQuantityString", "(II)Ljava/lang/String;", false),
        ("getQuantityText", "(II)Ljava/lang/CharSequence;", false),
        ("getQuantityString", "(II[Ljava/lang/Object;)Ljava/lang/String;", true),
    ] {
        let catalog = catalog.clone();
        jni.register(RESOURCES, name, prototype, move |env, args| {
            object(args, 0, "Resources receiver")?;
            let (id, quantity) = (int(args, 1) as u32, int(args, 2));
            let mut text = lock(&catalog)?.plural(id, i64::from(quantity))
                .ok_or_else(|| format!("Missing Android plurals resource 0x{id:08x}"))?.to_owned();
            if formatted {
                let arguments = format_arguments(env, args.get(3).copied().unwrap_or(Value::Null))?;
                text = format_java(&text, &arguments)?;
            }
            new_string(env, &text).map(Some)
        });
    }
    let lookup = catalog.clone();
    jni.register(RESOURCES, "obtainTypedArray", "(I)Landroid/content/res/TypedArray;", move |env, args| {
        object(args, 0, "Resources receiver")?;
        let id = int(args, 1) as u32;
        let catalog = snapshot(&lookup)?;
        let items = catalog.array(id).ok_or_else(|| format!("Missing Android array resource 0x{id:08x}"))?;
        let theme = BTreeMap::new();
        let entries: Vec<_> = items.into_iter()
            .map(|value| resolve_in_theme(&catalog, &theme, value)).collect();
        typed_array(env, &entries).map(Some)
    });
}

fn register_identifiers(jni: &mut JniNativeRegistry, catalog: SharedResourceCatalog) {
    let lookup = catalog.clone();
    jni.register(RESOURCES, "getIdentifier",
        "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)I", move |env, args| {
        object(args, 0, "Resources receiver")?;
        let name = string_arg(env, args, 1, "getIdentifier name")?;
        let (kind, package) = (optional_string(env, args, 2), optional_string(env, args, 3));
        Ok(Some(Value::Int(lock(&lookup)?.identifier(&name, &kind, &package) as i32)))
    });
    for name in ["getResourceName", "getResourceEntryName", "getResourceTypeName", "getResourcePackageName"] {
        let catalog = catalog.clone();
        jni.register(RESOURCES, name, "(I)Ljava/lang/String;", move |env, args| {
            object(args, 0, "Resources receiver")?;
            let id = int(args, 1) as u32;
            let text = {
                let guard = lock(&catalog)?;
                let (package, kind, entry) = guard.names(id)
                    .ok_or_else(|| format!("Resources.NotFoundException: 0x{id:08x}"))?;
                match name {
                    "getResourceEntryName" => entry.to_owned(),
                    "getResourceTypeName" => kind.to_owned(),
                    "getResourcePackageName" => package.to_owned(),
                    _ => format!("{package}:{kind}/{entry}"),
                }
            };
            new_string(env, &text).map(Some)
        });
    }
}

fn register_values(jni: &mut JniNativeRegistry, catalog: SharedResourceCatalog, assets: SharedAssets) {
    let lookup = catalog.clone();
    jni.register(RESOURCES, "getFraction", "(III)F", move |_env, args| {
        object(args, 0, "Resources receiver")?;
        let id = int(args, 1) as u32;
        let value = lock(&lookup)?.fraction(id, int(args, 2) as f32, int(args, 3) as f32)
            .ok_or_else(|| format!("Missing Android fraction resource 0x{id:08x}"))?;
        Ok(Some(Value::Float(value)))
    });
    let lookup = catalog.clone();
    jni.register(RESOURCES, "getFloat", "(I)F", move |_env, args| {
        object(args, 0, "Resources receiver")?;
        let id = int(args, 1) as u32;
        let value = lock(&lookup)?.float(id)
            .ok_or_else(|| format!("Missing Android float resource 0x{id:08x}"))?;
        Ok(Some(Value::Float(value)))
    });
    let lookup = catalog.clone();
    jni.register(RESOURCES, "getValue", "(ILandroid/util/TypedValue;Z)V", move |env, args| {
        object(args, 0, "Resources receiver")?;
        let (id, out) = (int(args, 1) as u32, object(args, 2, "TypedValue")?);
        let catalog = snapshot(&lookup)?;
        let (source, value) = catalog.resolve(id)
            .ok_or_else(|| format!("Resources.NotFoundException: 0x{id:08x}"))?;
        write_typed_value(env, out, value, source)?;
        Ok(None)
    });
    for (class, prototype) in [
        (RESOURCES, "(I)Landroid/content/res/ColorStateList;"),
        (RESOURCES, "(ILandroid/content/res/Resources$Theme;)Landroid/content/res/ColorStateList;"),
        (CONTEXT, "(I)Landroid/content/res/ColorStateList;"),
        ("Landroidx/core/content/ContextCompat;", "(Landroid/content/Context;I)Landroid/content/res/ColorStateList;"),
    ] {
        let (catalog, assets) = (catalog.clone(), assets.clone());
        jni.register(class, "getColorStateList", prototype, move |env, args| {
            object(args, 0, "getColorStateList receiver")?;
            let id = int(args, 1) as u32;
            if id == 0 {
                return Ok(Some(Value::Null));
            }
            let color = resolve_color(&snapshot(&catalog)?, &assets, id)?;
            color_state_list(env, color).map(Some)
        });
    }
    jni.register(COLOR_STATE_LIST, "valueOf", "(I)Landroid/content/res/ColorStateList;", |env, args| {
        color_state_list(env, int(args, 0) as u32).map(Some)
    });
    jni.register(COLOR_STATE_LIST, "getDefaultColor", "()I", |env, args| {
        let list = object(args, 0, "ColorStateList")?;
        env.get_object_field(list, "__stride_default_color").map(Some)
    });
}

// --- Assets and streams --------------------------------------------------------

/// Creates a guest `InputStream` over a package file. The bytes stay in the shared
/// asset store; the stream object only records its path and position.
fn open_stream(env: &mut JniEnv<'_>, assets: &SharedAssets, path: &str) -> Result<Value, String> {
    if !assets.lock().map_err(|_| "asset store lock poisoned")?.contains_key(path) {
        return Err(format!("java.io.FileNotFoundException: {path}"));
    }
    let stream = new_object(env, INPUT_STREAM)?;
    let path = new_string(env, path)?;
    env.set_object_field(stream, "__stride_stream_path", path)?;
    env.set_object_field(stream, "__stride_stream_position", Value::Int(0))?;
    Ok(Value::Object(stream))
}

fn stream_state(env: &JniEnv<'_>, assets: &SharedAssets, args: &[Value]) -> Result<(u32, Arc<[u8]>, usize), String> {
    let stream = object(args, 0, "InputStream receiver")?;
    if env.get_object_field(stream, "__stride_stream_closed")?.as_int() != 0 {
        return Err("java.io.IOException: Stream closed".into());
    }
    let path = env.get_object_field(stream, "__stride_stream_path")?.as_object()
        .ok_or("InputStream is not backed by a package file")?;
    let path = env.heap.get_string(path).map_err(|error| format!("stream path: {error:?}"))?;
    let data = assets.lock().map_err(|_| "asset store lock poisoned")?.get(path).cloned()
        .ok_or_else(|| format!("java.io.FileNotFoundException: {path}"))?;
    let position = env.get_object_field(stream, "__stride_stream_position")?.as_int().max(0) as usize;
    Ok((stream, data, position))
}

fn register_assets(jni: &mut JniNativeRegistry, catalog: SharedResourceCatalog, assets: SharedAssets) {
    for prototype in ["(Ljava/lang/String;)Ljava/io/InputStream;", "(Ljava/lang/String;I)Ljava/io/InputStream;"] {
        let assets = assets.clone();
        jni.register(ASSET_MANAGER, "open", prototype, move |env, args| {
            object(args, 0, "AssetManager")?;
            let path = string_arg(env, args, 1, "asset name")?;
            open_stream(env, &assets, &path).map(Some)
        });
    }
    for prototype in ["(I)Ljava/io/InputStream;", "(ILandroid/util/TypedValue;)Ljava/io/InputStream;"] {
        let (catalog, assets) = (catalog.clone(), assets.clone());
        jni.register(RESOURCES, "openRawResource", prototype, move |env, args| {
            object(args, 0, "Resources receiver")?;
            let id = int(args, 1) as u32;
            let path = lock(&catalog)?.file(id).map(str::to_owned)
                .ok_or_else(|| format!("Resources.NotFoundException: 0x{id:08x}"))?;
            open_stream(env, &assets, &path).map(Some)
        });
    }
    let listing = assets.clone();
    jni.register(ASSET_MANAGER, "list", "(Ljava/lang/String;)[Ljava/lang/String;", move |env, args| {
        object(args, 0, "AssetManager")?;
        let directory = string_arg(env, args, 1, "asset directory")?;
        let prefix = if directory.is_empty() { String::new() } else { format!("{}/", directory.trim_end_matches('/')) };
        let mut names: Vec<Option<String>> = {
            let guard = listing.lock().map_err(|_| "asset store lock poisoned")?;
            guard.keys()
                // Resource files share the store but are not part of assets/.
                .filter(|path| !(prefix.is_empty() && path.starts_with("res/")))
                .filter_map(|path| path.strip_prefix(&prefix))
                .map(|rest| Some(rest.split('/').next().unwrap_or(rest).to_owned()))
                .collect()
        };
        names.sort();
        names.dedup();
        string_array_object(env, "[Ljava/lang/String;", &names).map(Some)
    });

    let reader = assets.clone();
    jni.register(INPUT_STREAM, "read", "()I", move |env, args| {
        let (stream, data, position) = stream_state(env, &reader, args)?;
        let Some(byte) = data.get(position) else { return Ok(Some(Value::Int(-1))) };
        env.set_object_field(stream, "__stride_stream_position", Value::Int(position as i32 + 1))?;
        Ok(Some(Value::Int(i32::from(*byte))))
    });
    for prototype in ["([B)I", "([BII)I"] {
        let assets = assets.clone();
        jni.register(INPUT_STREAM, "read", prototype, move |env, args| {
            let (stream, data, position) = stream_state(env, &assets, args)?;
            let buffer = object(args, 1, "read buffer")?;
            let capacity = env.heap.array_length(buffer).map_err(|error| format!("read buffer: {error:?}"))?;
            let (offset, length) = if args.len() >= 4 { (int(args, 2), int(args, 3)) } else { (0, capacity as i32) };
            if offset < 0 || length < 0 || offset as usize + length as usize > capacity {
                return Err("java.lang.IndexOutOfBoundsException: InputStream.read".into());
            }
            if length == 0 {
                return Ok(Some(Value::Int(0)));
            }
            let available = data.len().saturating_sub(position);
            if available == 0 {
                return Ok(Some(Value::Int(-1)));
            }
            let count = available.min(length as usize);
            for index in 0..count {
                env.heap.set_array_element(buffer, offset + index as i32, Value::Int(i32::from(data[position + index] as i8)))
                    .map_err(|error| format!("read buffer write failed: {error:?}"))?;
            }
            env.set_object_field(stream, "__stride_stream_position", Value::Int((position + count) as i32))?;
            Ok(Some(Value::Int(count as i32)))
        });
    }
    let sizes = assets.clone();
    jni.register(INPUT_STREAM, "available", "()I", move |env, args| {
        let (_, data, position) = stream_state(env, &sizes, args)?;
        Ok(Some(Value::Int(data.len().saturating_sub(position).min(i32::MAX as usize) as i32)))
    });
    jni.register(INPUT_STREAM, "skip", "(J)J", move |env, args| {
        let (stream, data, position) = stream_state(env, &assets, args)?;
        let requested = args.get(1).map(Value::as_long).unwrap_or(0).max(0) as u64;
        let skipped = requested.min(data.len().saturating_sub(position) as u64);
        env.set_object_field(stream, "__stride_stream_position", Value::Int((position as u64 + skipped) as i32))?;
        Ok(Some(Value::Long(skipped as i64)))
    });
    jni.register(INPUT_STREAM, "close", "()V", |env, args| {
        let stream = object(args, 0, "InputStream receiver")?;
        env.set_object_field(stream, "__stride_stream_closed", Value::Int(1))?;
        Ok(None)
    });
}

pub(crate) fn register_resource_api(
    jni: &mut JniNativeRegistry,
    catalog: SharedResourceCatalog,
    assets: SharedAssets,
) {
    register_text_and_arrays(jni, catalog.clone());
    register_identifiers(jni, catalog.clone());
    register_values(jni, catalog.clone(), assets.clone());
    register_themes(jni, catalog.clone());
    register_typed_array(jni, catalog.clone(), assets.clone());
    register_assets(jni, catalog, assets);
}

#[cfg(test)]
mod tests;
