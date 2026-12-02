//! Rendering of XML drawables (shape, selector, layer-list, inset, color, bitmap).
//!
//! Vector drawables and NinePatch stretching are not implemented; they are
//! reported by name so the missing capability stays visible in diagnostics.
use std::collections::HashMap;
use std::sync::Arc;

use crate::canvas::{Canvas, Paint, PaintStyle, RectF};
use crate::resources::{decode_dimension, ResourceCatalog};
use stride_axml::XmlNode;

const MAX_DEPTH: usize = 8;

/// Decoded bitmaps keyed by resource ID: `(width, height, ARGB pixels)`.
pub(crate) type Images = HashMap<u32, (u32, u32, Vec<u32>)>;

pub(crate) struct DrawableSources<'a> {
    pub resources: &'a ResourceCatalog,
    pub assets: &'a HashMap<String, Arc<[u8]>>,
    pub images: &'a Images,
}

fn reference(value: &str) -> Option<u32> {
    u32::from_str_radix(value.strip_prefix("@0x")?, 16).ok()
}

/// A color attribute: `#aarrggbb`, `0x...` or a color resource reference.
pub(crate) fn color_value(resources: &ResourceCatalog, value: &str) -> Option<u32> {
    if let Some(id) = reference(value) {
        return resources.color(id);
    }
    let hex = value.strip_prefix('#').or_else(|| value.strip_prefix("0x"))?;
    let parsed = u32::from_str_radix(hex, 16).ok()?;
    Some(if hex.len() <= 6 { parsed | 0xff00_0000 } else { parsed })
}

/// A dimension attribute in pixels: a resource reference or `<number><unit>`.
fn dimension_value(resources: &ResourceCatalog, value: &str) -> Option<f32> {
    if let Some(id) = reference(value) {
        return resources.dimension(id);
    }
    if let Some(raw) = value.strip_prefix("~0x") {
        return decode_dimension(u32::from_str_radix(raw, 16).ok()?, &resources.display());
    }
    let display = resources.display();
    let split = value.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(value.len());
    let number: f32 = value[..split].parse().ok()?;
    Some(match &value[split..] {
        "" | "px" => number,
        "dp" | "dip" => number * display.density,
        "sp" => number * display.scaled_density,
        "pt" => number * display.xdpi / 72.0,
        "in" => number * display.xdpi,
        "mm" => number * display.xdpi / 25.4,
        _ => return None,
    })
}

/// The `<selector>` item that applies to an enabled, unpressed, unchecked view.
pub(crate) fn default_state_item(root: &XmlNode) -> Option<&XmlNode> {
    root.children.iter().filter(|node| node.name == "item").find(|item| {
        item.attributes.iter().all(|(name, value)| match name.strip_prefix("state_") {
            None => true,
            Some("enabled") => value != "false" && value != "0",
            Some(_) => value == "false" || value == "0",
        })
    })
}

fn with_alpha(color: u32, alpha: u8) -> u32 {
    let scaled = (color >> 24) * u32::from(alpha) / 255;
    (color & 0x00ff_ffff) | (scaled << 24)
}

pub(crate) fn draw_resource(
    sources: &DrawableSources<'_>,
    resource_id: u32,
    canvas: &mut Canvas<'_>,
    bounds: RectF,
    alpha: u8,
) -> Result<(), String> {
    draw_resource_at(sources, resource_id, canvas, bounds, alpha, 0)
}

fn draw_resource_at(
    sources: &DrawableSources<'_>,
    resource_id: u32,
    canvas: &mut Canvas<'_>,
    bounds: RectF,
    alpha: u8,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!("Drawable 0x{resource_id:08x} nests too deeply"));
    }
    if let Some((width, height, pixels)) = sources.images.get(&resource_id) {
        canvas.draw_image_argb_scaled_alpha(
            pixels, *width, *height,
            bounds.left as i32, bounds.top as i32,
            bounds.right.max(bounds.left) as i32, bounds.bottom.max(bounds.top) as i32,
            alpha,
        );
        return Ok(());
    }
    if let Some(color) = sources.resources.color(resource_id) {
        let mut paint = Paint::new();
        paint.color = with_alpha(color, alpha);
        canvas.draw_rect(bounds, &paint);
        return Ok(());
    }
    let path = sources.resources.file(resource_id)
        .ok_or_else(|| format!("Drawable resource 0x{resource_id:08x} has no file path"))?;
    if !path.ends_with(".xml") {
        return Err(format!("Drawable image {path} was not decoded by the host"));
    }
    let bytes = sources.assets.get(path)
        .ok_or_else(|| format!("Drawable resource file {path} was not supplied by the APK archive"))?;
    let root = stride_axml::parse_layout_tree(bytes)
        .map_err(|error| format!("Drawable XML {path} could not be parsed: {error:?}"))?;
    draw_node(sources, &root, path, canvas, bounds, alpha, depth)
}

/// Draws an element that names a drawable by attribute or contains one inline.
fn draw_child(
    sources: &DrawableSources<'_>,
    item: &XmlNode,
    path: &str,
    canvas: &mut Canvas<'_>,
    bounds: RectF,
    alpha: u8,
    depth: usize,
) -> Result<(), String> {
    if let Some(value) = item.attributes.get("drawable").or_else(|| item.attributes.get("color")) {
        if let Some(id) = reference(value) {
            return draw_resource_at(sources, id, canvas, bounds, alpha, depth + 1);
        }
        let color = color_value(sources.resources, value)
            .ok_or_else(|| format!("Drawable XML {path} has unsupported value {value}"))?;
        let mut paint = Paint::new();
        paint.color = with_alpha(color, alpha);
        canvas.draw_rect(bounds, &paint);
        return Ok(());
    }
    match item.children.first() {
        Some(child) => draw_node(sources, child, path, canvas, bounds, alpha, depth + 1),
        None => Err(format!("Drawable XML {path} item has no drawable")),
    }
}

fn inset(bounds: RectF, left: f32, top: f32, right: f32, bottom: f32) -> RectF {
    let new_left = bounds.left + left;
    let new_top = bounds.top + top;
    RectF::new(new_left, new_top, (bounds.right - right).max(new_left), (bounds.bottom - bottom).max(new_top))
}

fn draw_node(
    sources: &DrawableSources<'_>,
    node: &XmlNode,
    path: &str,
    canvas: &mut Canvas<'_>,
    bounds: RectF,
    alpha: u8,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!("Drawable XML {path} nests too deeply"));
    }
    let edge = |node: &XmlNode, name: &str, fallback: f32| {
        node.attributes.get(name)
            .and_then(|value| dimension_value(sources.resources, value))
            .unwrap_or(fallback)
    };
    match node.name.as_str() {
        "shape" => draw_shape(sources, node, path, canvas, bounds, alpha),
        "selector" => {
            let item = default_state_item(node)
                .ok_or_else(|| format!("Selector drawable {path} has no default item"))?;
            draw_child(sources, item, path, canvas, bounds, alpha, depth)
        }
        "layer-list" | "ripple" | "transition" => {
            for item in node.children.iter().filter(|child| child.name == "item") {
                // The ripple mask only shapes the press effect and is never painted.
                if item.attributes.get("id").is_some_and(|id| id == "@0x0102002e") {
                    continue;
                }
                let layer = inset(bounds, edge(item, "left", 0.0), edge(item, "top", 0.0),
                    edge(item, "right", 0.0), edge(item, "bottom", 0.0));
                draw_child(sources, item, path, canvas, layer, alpha, depth)?;
            }
            Ok(())
        }
        "inset" => {
            let all = edge(node, "inset", 0.0);
            let inner = inset(bounds, edge(node, "insetLeft", all), edge(node, "insetTop", all),
                edge(node, "insetRight", all), edge(node, "insetBottom", all));
            draw_child(sources, node, path, canvas, inner, alpha, depth)
        }
        "color" => draw_child(sources, node, path, canvas, bounds, alpha, depth),
        "bitmap" => {
            let id = node.attributes.get("src").and_then(|value| reference(value))
                .ok_or_else(|| format!("Bitmap drawable {path} has no src reference"))?;
            draw_resource_at(sources, id, canvas, bounds, alpha, depth + 1)
        }
        other => Err(format!("Drawable XML {path} uses unsupported root element {other}")),
    }
}

fn draw_shape(
    sources: &DrawableSources<'_>,
    root: &XmlNode,
    path: &str,
    canvas: &mut Canvas<'_>,
    bounds: RectF,
    alpha: u8,
) -> Result<(), String> {
    let resources = sources.resources;
    let shape = match root.attributes.get("shape").map(String::as_str).unwrap_or("0") {
        "0" | "rectangle" => "rectangle",
        "1" | "oval" => "oval",
        other => return Err(format!("Unsupported Android shape drawable type {other} in {path}")),
    };
    let child = |name: &str| root.children.iter().find(|node| node.name == name);
    let required_color = |node: &XmlNode, name: &str| -> Result<u32, String> {
        let text = node.attributes.get(name)
            .ok_or_else(|| format!("Shape drawable {path} has no {name}"))?;
        color_value(resources, text)
            .ok_or_else(|| format!("Shape drawable {path} references unresolved color {text}"))
    };
    let radius = child("corners").and_then(|node| {
        ["radius", "topLeftRadius", "topRightRadius", "bottomLeftRadius", "bottomRightRadius"]
            .iter().find_map(|name| node.attributes.get(*name))
    }).and_then(|value| dimension_value(resources, value)).unwrap_or(0.0).max(0.0);
    let paint_shape = |canvas: &mut Canvas<'_>, paint: &Paint| match shape {
        "oval" => canvas.draw_circle(
            (bounds.left + bounds.right) * 0.5,
            (bounds.top + bounds.bottom) * 0.5,
            bounds.width().min(bounds.height()) * 0.5,
            paint,
        ),
        _ if radius > 0.0 => canvas.draw_round_rect(bounds, radius, radius, paint),
        _ => canvas.draw_rect(bounds, paint),
    };
    let solid = child("solid");
    let gradient = child("gradient");
    let stroke = child("stroke");
    if let Some(solid) = solid {
        let mut paint = Paint::new();
        paint.color = with_alpha(required_color(solid, "color")?, alpha);
        paint_shape(canvas, &paint);
    } else if let Some(gradient) = gradient {
        // Gradients are not rasterised yet: paint the average of the end colors.
        let start = required_color(gradient, "startColor")?;
        let end = required_color(gradient, "endColor")?;
        let mix = |shift: u32| ((((start >> shift) & 0xff) + ((end >> shift) & 0xff)) / 2) << shift;
        let mut paint = Paint::new();
        paint.color = with_alpha(mix(24) | mix(16) | mix(8) | mix(0), alpha);
        paint_shape(canvas, &paint);
    } else if stroke.is_none() {
        return Err(format!("Shape drawable {path} has no solid, gradient or stroke"));
    }
    if let Some(stroke) = stroke {
        let width = stroke.attributes.get("width")
            .and_then(|value| dimension_value(resources, value)).unwrap_or(0.0);
        if width > 0.0 {
            let mut paint = Paint::new();
            paint.color = with_alpha(required_color(stroke, "color")?, alpha);
            paint.style = PaintStyle::Stroke;
            paint.stroke_width = width;
            paint_shape(canvas, &paint);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graphics::Surface;

    fn node(name: &str, attributes: &[(&str, &str)], children: Vec<XmlNode>) -> XmlNode {
        XmlNode {
            name: name.into(),
            attributes: attributes.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect(),
            text: None,
            children,
        }
    }

    fn render(resources: &ResourceCatalog, root: &XmlNode) -> Result<Surface, String> {
        let (assets, images) = (HashMap::new(), HashMap::new());
        let sources = DrawableSources { resources, assets: &assets, images: &images };
        let mut surface = Surface::new(20, 20);
        let mut canvas = Canvas::new(&mut surface);
        draw_node(&sources, root, "test.xml", &mut canvas, RectF::new(0.0, 0.0, 20.0, 20.0), 255, 0)?;
        drop(canvas);
        Ok(surface)
    }

    #[test]
    fn selector_paints_only_the_default_state() {
        let selector = node("selector", &[], vec![
            node("item", &[("state_pressed", "true"), ("color", "#ff0000ff")], vec![]),
            node("item", &[("color", "#ff00ff00")], vec![]),
        ]);
        let surface = render(&ResourceCatalog::default(), &selector).unwrap();
        assert_eq!(surface.pixels[10 * 20 + 10], 0xff00_ff00);
    }

    #[test]
    fn layer_list_stacks_inset_layers_with_resource_colors() {
        let mut resources = ResourceCatalog::default();
        resources.put_color(0x7f03_0000, 0xff11_2233);
        let layers = node("layer-list", &[], vec![
            node("item", &[("drawable", "@0x7f030000")], vec![]),
            node("item", &[("left", "5px"), ("top", "5px"), ("right", "5px"), ("bottom", "5px")], vec![
                node("shape", &[], vec![node("solid", &[("color", "#ffabcdef")], vec![])]),
            ]),
        ]);
        let surface = render(&resources, &layers).unwrap();
        assert_eq!(surface.pixels[0], 0xff11_2233);
        assert_eq!(surface.pixels[10 * 20 + 10], 0xffab_cdef);
    }

    #[test]
    fn unsupported_vector_drawables_are_reported() {
        let error = render(&ResourceCatalog::default(), &node("vector", &[], vec![])).err().unwrap();
        assert!(error.contains("vector"), "{error}");
    }
}
