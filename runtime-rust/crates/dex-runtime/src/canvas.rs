//! Android Canvas and 2D Graphics rendering engine.
//!
//! Implements android.graphics.Canvas, Paint, Rect, and Path rasterization
//! directly into Stride's 32-bit RGBA Surface framebuffer.

use crate::graphics::Surface;

#[cfg(target_os = "ios")]
use std::ffi::{c_char, c_void};

#[cfg(target_os = "ios")]
#[repr(C)]
#[derive(Clone, Copy)]
struct CGAffineTransform { a: f64, b: f64, c: f64, d: f64, tx: f64, ty: f64 }

/// How many text draws had to fall back to the built-in glyphs because the native text
/// stack painted nothing (read by diagnostics).
pub static NATIVE_TEXT_FALLBACKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Process-wide verdict on the native text stack: 0 = not verified yet,
/// 1 = CoreGraphics painted pixels (skip per-draw verification copies),
/// 2 = broken (every draw uses the built-in glyphs without touching CG).
#[cfg(target_os = "ios")]
pub static NATIVE_TEXT_HEALTH: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

#[cfg(target_os = "ios")]
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
    fn CGColorSpaceRelease(space: *mut c_void);
    fn CGBitmapContextCreate(data: *mut c_void, width: usize, height: usize, bits_per_component: usize, bytes_per_row: usize, space: *mut c_void, bitmap_info: u32) -> *mut c_void;
    fn CGContextRelease(context: *mut c_void);
    fn CGContextFlush(context: *mut c_void);
    fn CGContextTranslateCTM(context: *mut c_void, tx: f64, ty: f64);
    fn CGContextScaleCTM(context: *mut c_void, sx: f64, sy: f64);
    fn CGContextSetTextMatrix(context: *mut c_void, transform: CGAffineTransform);
    fn CGContextSetRGBFillColor(context: *mut c_void, red: f64, green: f64, blue: f64, alpha: f64);
    fn CGContextSetTextDrawingMode(context: *mut c_void, mode: i32);
    fn CGContextSelectFont(context: *mut c_void, name: *const c_char, size: f64, encoding: i32);
    fn CGContextShowTextAtPoint(context: *mut c_void, x: f64, y: f64, text: *const c_char, length: usize);
    fn CGContextSetShouldAntialias(context: *mut c_void, should_antialias: bool);
    fn CGContextSetAllowsAntialiasing(context: *mut c_void, allows_antialiasing: bool);
    fn CGDataProviderCreateWithCFData(data: *const c_void) -> *mut c_void;
    fn CGDataProviderRelease(provider: *mut c_void);
    fn CGFontCreateWithDataProvider(provider: *mut c_void) -> *mut c_void;
    fn CGContextSetFont(context: *mut c_void, font: *mut c_void);
    fn CGContextSetFontSize(context: *mut c_void, size: f64);
}

#[cfg(target_os = "ios")]
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFDataCreate(allocator: *const c_void, bytes: *const u8, length: isize) -> *mut c_void;
    fn CFRelease(value: *mut c_void);
}

#[cfg(target_os = "ios")]
fn create_native_text_context(surface: &mut Surface) -> Option<*mut c_void> {
    let color_space = unsafe { CGColorSpaceCreateDeviceRGB() };
    if color_space.is_null() { return None; }
    let context = unsafe {
        CGBitmapContextCreate(
            surface.pixels.as_mut_ptr().cast(),
            surface.width as usize,
            surface.height as usize,
            8,
            surface.width as usize * std::mem::size_of::<u32>(),
            color_space,
            // kCGBitmapByteOrder32Little | kCGImageAlphaPremultipliedFirst: the
            // host stores ARGB u32 words little-endian, i.e. BGRA byte order.
            0x4002,
        )
    };
    unsafe { CGColorSpaceRelease(color_space) };
    if context.is_null() { return None; }
    unsafe {
        CGContextTranslateCTM(context, 0.0, surface.height as f64);
        CGContextScaleCTM(context, 1.0, -1.0);
        CGContextSetTextMatrix(context, CGAffineTransform { a: 1.0, b: 0.0, c: 0.0, d: -1.0, tx: 0.0, ty: 0.0 });
        CGContextSetShouldAntialias(context, true);
        CGContextSetAllowsAntialiasing(context, true);
    }
    Some(context)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaintStyle {
    Fill,
    Stroke,
    FillAndStroke,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Paint {
    pub color: u32, // ARGB (0xAARRGGBB)
    pub stroke_width: f32,
    pub style: PaintStyle,
    pub anti_alias: bool,
    pub text_size: f32,
}

impl Default for Paint {
    fn default() -> Self {
        Self {
            color: 0xff000000, // opaque black
            stroke_width: 1.0,
            style: PaintStyle::Fill,
            anti_alias: true,
            text_size: 14.0,
        }
    }
}

impl Paint {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_color(&mut self, argb: u32) {
        self.color = argb;
    }

    pub fn set_argb(&mut self, a: u8, r: u8, g: u8, b: u8) {
        self.color = ((a as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
    }

    pub fn set_stroke_width(&mut self, width: f32) {
        self.stroke_width = width.max(0.0);
    }

    pub fn set_style(&mut self, style: PaintStyle) {
        self.style = style;
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RectF {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl RectF {
    pub fn new(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self { left, top, right, bottom }
    }

    pub fn width(&self) -> f32 {
        (self.right - self.left).max(0.0)
    }

    pub fn height(&self) -> f32 {
        (self.bottom - self.top).max(0.0)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PathVerb {
    MoveTo(f32, f32),
    LineTo(f32, f32),
    Close,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Path {
    pub verbs: Vec<PathVerb>,
}

impl Path {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn move_to(&mut self, x: f32, y: f32) {
        self.verbs.push(PathVerb::MoveTo(x, y));
    }

    pub fn line_to(&mut self, x: f32, y: f32) {
        self.verbs.push(PathVerb::LineTo(x, y));
    }

    pub fn close(&mut self) {
        self.verbs.push(PathVerb::Close);
    }

    pub fn reset(&mut self) {
        self.verbs.clear();
    }
}

/// Matrix transformation stack frame for Canvas save/restore.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CanvasTransform {
    pub translate_x: f32,
    pub translate_y: f32,
    pub scale_x: f32,
    pub scale_y: f32,
}

impl Default for CanvasTransform {
    fn default() -> Self {
        Self {
            translate_x: 0.0,
            translate_y: 0.0,
            scale_x: 1.0,
            scale_y: 1.0,
        }
    }
}

/// Android Canvas drawing context rasterizing 2D primitives onto a Surface.
pub struct Canvas<'a> {
    pub surface: &'a mut Surface,
    transform: CanvasTransform,
    transform_stack: Vec<CanvasTransform>,
    #[cfg(target_os = "ios")]
    native_text_context: Option<*mut c_void>,
}

impl<'a> Canvas<'a> {
    pub fn new(surface: &'a mut Surface) -> Self {
        #[cfg(target_os = "ios")]
        let native_text_context = None;
        Self {
            surface,
            transform: CanvasTransform::default(),
            transform_stack: Vec::new(),
            #[cfg(target_os = "ios")]
            native_text_context,
        }
    }

    pub fn width(&self) -> u32 {
        self.surface.width
    }

    pub fn height(&self) -> u32 {
        self.surface.height
    }

    pub fn save(&mut self) -> usize {
        self.transform_stack.push(self.transform);
        self.transform_stack.len()
    }

    pub fn restore(&mut self) {
        if let Some(t) = self.transform_stack.pop() {
            self.transform = t;
        }
    }

    pub fn translate(&mut self, dx: f32, dy: f32) {
        self.transform.translate_x += dx * self.transform.scale_x;
        self.transform.translate_y += dy * self.transform.scale_y;
    }

    pub fn scale(&mut self, sx: f32, sy: f32) {
        self.transform.scale_x *= sx;
        self.transform.scale_y *= sy;
    }

    pub fn draw_color(&mut self, argb: u32) {
        self.surface.clear(argb);
    }

    fn apply_transform(&self, x: f32, y: f32) -> (i32, i32) {
        let tx = (x * self.transform.scale_x) + self.transform.translate_x;
        let ty = (y * self.transform.scale_y) + self.transform.translate_y;
        (tx.round() as i32, ty.round() as i32)
    }

    pub fn draw_pixel(&mut self, x: i32, y: i32, color: u32) {
        if x >= 0 && y >= 0 && (x as u32) < self.surface.width && (y as u32) < self.surface.height {
            self.surface.set_pixel(x as u32, y as u32, color);
        }
    }

    /// Fills horizontal runs of `color` on one clipped surface row. This is the
    /// primitive every batched shape below reduces to: identical bytes written,
    /// a fraction of the per-pixel `set_pixel` cost (full-screen fills drop
    /// from ~3.3M calls to one slice write per row).
    #[inline]
    fn fill_row_runs(&mut self, y: i32, runs: &[(i32, i32)], color: u32) {
        if y < 0 || y >= self.surface.height as i32 { return; }
        let width = self.surface.width as usize;
        let row_start = y as usize * width;
        let pixels = &mut self.surface.pixels;
        for &(start, end) in runs {
            let min = start.max(0) as usize;
            let max = (end.min(self.surface.width as i32)) as usize;
            if min < max {
                pixels[row_start + min..row_start + max].fill(color);
            }
        }
    }

    pub fn draw_rect(&mut self, rect: RectF, paint: &Paint) {
        let (x0, y0) = self.apply_transform(rect.left.min(rect.right), rect.top.min(rect.bottom));
        let (x1, y1) = self.apply_transform(rect.left.max(rect.right), rect.top.max(rect.bottom));

        let min_x = x0.max(0).min(self.surface.width as i32);
        let max_x = x1.max(0).min(self.surface.width as i32);
        let min_y = y0.max(0).min(self.surface.height as i32);
        let max_y = y1.max(0).min(self.surface.height as i32);
        if min_x >= max_x || min_y >= max_y { return; }

        match paint.style {
            PaintStyle::Fill | PaintStyle::FillAndStroke => {
                // Row-slice fill: the output is byte-identical to the previous
                // per-pixel loop, so damage-skip snapshots stay stable.
                for y in min_y..max_y {
                    self.fill_row_runs(y, &[(min_x, max_x)], paint.color);
                }
            }
            PaintStyle::Stroke => {
                let stroke = (paint.stroke_width * self.transform.scale_x).max(1.0) as i32;
                // Only the ring pixels: draw the top/bottom edges and the left/right
                // rails per row band instead of testing every interior pixel.
                let edge_end = (min_y + stroke).min(max_y);
                for y in min_y..edge_end {
                    self.fill_row_runs(y, &[(min_x, max_x)], paint.color);
                }
                let rail_end = (max_y - stroke).max(edge_end);
                for y in edge_end..rail_end {
                    self.fill_row_runs(y, &[(min_x, min_x + stroke), (max_x - stroke, max_x)], paint.color);
                }
                for y in rail_end..max_y {
                    self.fill_row_runs(y, &[(min_x, max_x)], paint.color);
                }
            }
        }
    }

    /// Draw a rounded rectangle using Android Canvas corner radii semantics.
    /// Row-batched: each clipped surface row resolves to at most two horizontal
    /// runs from the same ellipse equations the previous per-pixel rasterizer used.
    pub fn draw_round_rect(&mut self, rect: RectF, radius_x: f32, radius_y: f32, paint: &Paint) {
        let left = rect.left.min(rect.right);
        let top = rect.top.min(rect.bottom);
        let right = rect.left.max(rect.right);
        let bottom = rect.top.max(rect.bottom);
        let rx = radius_x.abs().min((right - left) * 0.5);
        let ry = radius_y.abs().min((bottom - top) * 0.5);
        let (x0, y0) = self.apply_transform(left, top);
        let (x1, y1) = self.apply_transform(right, bottom);
        let min_x = x0.min(x1).max(0).min(self.surface.width as i32);
        let max_x = x0.max(x1).max(0).min(self.surface.width as i32);
        let min_y = y0.min(y1).max(0).min(self.surface.height as i32);
        let max_y = y0.max(y1).max(0).min(self.surface.height as i32);
        if min_x >= max_x || min_y >= max_y { return; }
        let scale_x = self.transform.scale_x.abs().max(f32::EPSILON);
        let scale_y = self.transform.scale_y.abs().max(f32::EPSILON);
        let scaled_rx = rx * scale_x;
        let scaled_ry = ry * scale_y;
        if scaled_rx < 0.5 || scaled_ry < 0.5 {
            // Degenerate radii: the ellipse test passes everywhere, so this is a
            // plain rectangle (identical to the previous per-pixel behaviour).
            self.draw_rect(RectF::new(left, top, right, bottom), paint);
            return;
        }
        let rx = scaled_rx.max(0.5);
        let ry = scaled_ry.max(0.5);
        let stroke = (paint.stroke_width * scale_x).max(1.0);

        // Interior rows span the full width; only the corner bands carry ellipse math.
        let band_top = ((min_y as f32 + ry).ceil() as i32).clamp(min_y, max_y);
        let band_bottom = ((max_y as f32 - ry).floor() as i32).clamp(min_y, max_y);
        let (il, ir) = (min_x as f32 + stroke, max_x as f32 - stroke);
        let (it, ib) = (min_y as f32 + stroke, max_y as f32 - stroke);
        let (inner_rx, inner_ry) = ((rx - stroke).max(0.0), (ry - stroke).max(0.0));

        for y in min_y..max_y {
            let py = y as f32 + 0.5;
            // Outer extent of this row: distance from the clamped outer ellipse center.
            let o_cy = if py < min_y as f32 + ry { min_y as f32 + ry }
                else if py > max_y as f32 - ry { max_y as f32 - ry } else { py };
            let o_dy = (py - o_cy) / ry;
            let o_dy_sq = o_dy * o_dy;
            if o_dy_sq > 1.0 { continue; }
            let o_span = rx * (1.0 - o_dy_sq).sqrt();
            let (o_left, o_right) = (min_x as f32 + rx - o_span, max_x as f32 - rx + o_span);
            // Exact integer bounds of the ellipse inequalities keep the same pixel
            // set as the previous per-pixel tests.
            let (o_left_i, o_right_i) = (o_left.ceil() as i32, o_right.floor() as i32 + 1);
            let runs: [(i32, i32); 2] = match paint.style {
                PaintStyle::Fill | PaintStyle::FillAndStroke => {
                    [(o_left_i, o_right_i), (0, 0)]
                }
                PaintStyle::Stroke => {
                    if py < it || py >= ib {
                        // Cap rows: the whole outer extent is the ring.
                        [(o_left_i, o_right_i), (0, 0)]
                    } else {
                        // Interior row: the ring is what the outer extent keeps
                        // outside the stroked inner rounded rectangle.
                        let i_cy = if py < it + inner_ry { it + inner_ry }
                            else if py > ib - inner_ry { ib - inner_ry } else { py };
                        let i_dy = (py - i_cy) / inner_ry.max(0.5);
                        let i_span = inner_rx * (1.0 - (i_dy * i_dy).min(1.0)).sqrt();
                        let (i_left, i_right) = (il + inner_rx - i_span, ir - inner_rx + i_span);
                        [(o_left_i, i_left.ceil() as i32),
                         (i_right.floor() as i32 + 1, o_right_i)]
                    }
                }
            };
            let primary = runs[0];
            let secondary = runs[1];
            if secondary.0 < secondary.1 {
                self.fill_row_runs(y, &[primary, secondary], paint.color);
            } else {
                self.fill_row_runs(y, &[primary], paint.color);
            }
        }
    }

    pub fn draw_circle(&mut self, cx: f32, cy: f32, radius: f32, paint: &Paint) {
        if radius <= 0.0 {
            return;
        }
        let (center_x, center_y) = self.apply_transform(cx, cy);
        let r = (radius * self.transform.scale_x).max(1.0);
        let r_sq = r * r;
        let reach = r.ceil() as i32;

        let min_x = (center_x - reach).max(0);
        let max_x = (center_x + reach).min(self.surface.width as i32 - 1);
        let min_y = (center_y - reach).max(0);
        let max_y = (center_y + reach).min(self.surface.height as i32 - 1);
        if min_y > max_y { return; }
        let stroke = (paint.stroke_width * self.transform.scale_x).max(1.0);
        let inner_r = (r - stroke).max(0.0);
        let inner_sq = inner_r * inner_r;

        for y in min_y..=max_y {
            let dy = (y - center_y) as f32;
            let dy_sq = dy * dy;
            if dy_sq > r_sq { continue; }
            let outer = (r_sq - dy_sq).sqrt();
            let center_f = center_x as f32;
            // Exact integer bounds of (x - center)^2 <= outer^2 keep the same
            // pixel set as the previous per-pixel distance test.
            let outer_left = (center_f - outer).ceil() as i32;
            let outer_right = (center_f + outer).floor() as i32 + 1;
            if paint.style == PaintStyle::Fill || paint.style == PaintStyle::FillAndStroke {
                self.fill_row_runs(y, &[(outer_left, outer_right)], paint.color);
            } else if dy_sq >= inner_sq {
                // Stroke: this row lies fully in the ring band.
                self.fill_row_runs(y, &[(outer_left, outer_right)], paint.color);
            } else {
                let inner = (inner_sq - dy_sq).sqrt();
                let inner_left = (center_f - inner).ceil() as i32;
                let inner_right = (center_f + inner).floor() as i32 + 1;
                self.fill_row_runs(y, &[(outer_left, inner_left), (inner_right, outer_right)], paint.color);
            }
        }
    }

    pub fn draw_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, paint: &Paint) {
        let (mut px0, mut py0) = self.apply_transform(x0, y0);
        let (px1, py1) = self.apply_transform(x1, y1);

        let dx = (px1 - px0).abs();
        let dy = -(py1 - py0).abs();
        let sx = if px0 < px1 { 1 } else { -1 };
        let sy = if py0 < py1 { 1 } else { -1 };
        let mut err = dx + dy;

        loop {
            self.draw_pixel(px0, py0, paint.color);
            if px0 == px1 && py0 == py1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                px0 += sx;
            }
            if e2 <= dx {
                err += dx;
                py0 += sy;
            }
        }
    }


    pub fn draw_text(&mut self, text: &str, x: f32, baseline: f32, paint: &Paint) -> f32 {
        self.draw_text_with_font(text, x, baseline, paint, None)
    }

    /// Draw guest text with an optional APK-provided TrueType/OpenType font.
    /// Font bytes are consumed for this draw and are never registered globally.
    pub fn draw_text_with_font(
        &mut self,
        text: &str,
        x: f32,
        baseline: f32,
        paint: &Paint,
        font_data: Option<&[u8]>,
    ) -> f32 {
        // Never substitute a blocky bitmap font for numeric text. Tile values,
        // scores, labels and all other guest strings must use the same native
        // anti-aliased font pipeline so 2048 does not look pixelated.
        #[cfg(target_os = "ios")]
        let cg_broken = NATIVE_TEXT_HEALTH.load(std::sync::atomic::Ordering::Relaxed) == 2;
        #[cfg(target_os = "ios")]
        if !cg_broken && self.native_text_context.is_none() {
            self.native_text_context = create_native_text_context(self.surface);
        }
        #[cfg(target_os = "ios")]
        if let Some(context) = self.native_text_context.filter(|_| !cg_broken) {
            let mut bytes = Vec::with_capacity(text.len());
            for ch in text.chars() {
                match ch {
                    '\n' | '\r' => {},
                    '×' => bytes.push(b'x'),
                    '÷' => bytes.push(b'/'),
                    '−' => bytes.push(b'-'),
                    '±' => bytes.extend_from_slice(b"+/-"),
                    '⌫' => bytes.push(b'<'),
                    ch if ch.is_ascii() => bytes.push(ch as u8),
                    _ => bytes.push(b'?'),
                }
            }
            if !bytes.is_empty() {
                let color = paint.color;
                unsafe {
                    CGContextSetRGBFillColor(
                        context,
                        ((color >> 16) & 0xff) as f64 / 255.0,
                        ((color >> 8) & 0xff) as f64 / 255.0,
                        (color & 0xff) as f64 / 255.0,
                        ((color >> 24) & 0xff) as f64 / 255.0,
                    );
                    CGContextSetTextDrawingMode(context, 0);
                    let (draw_x, draw_baseline) = self.apply_transform(x, baseline);
                    let effective_text_size = paint.text_size.max(1.0)
                        * self.transform.scale_y.abs().max(f32::EPSILON);
                    // Parsing the font file on every draw dominated text cost;
                    // the CGFont is created once per distinct font and kept.
                    let custom_font = font_data.filter(|data| !data.is_empty())
                        .map_or(std::ptr::null_mut(), |data| cached_native_font(data));
                    if !custom_font.is_null() {
                        CGContextSetFont(context, custom_font);
                        CGContextSetFontSize(context, effective_text_size as f64);
                    } else {
                        // ASCII/MacRoman text uses the platform Helvetica fallback.
                        CGContextSelectFont(context, b"Helvetica\0".as_ptr().cast(), effective_text_size as f64, 1);
                    }
                    // Region the text can touch, in surface pixels; used to prove CoreGraphics
                    // really painted something (it can silently draw nothing).
                    let reach = effective_text_size * (bytes.len() as f32 * 0.7 + 0.5);
                    let draw_x_f = draw_x as f32;
                    let draw_baseline_f = draw_baseline as f32;
                    let region = (
                        (draw_x_f - effective_text_size * 0.2).max(0.0) as usize,
                        (draw_baseline_f - effective_text_size * 1.1).max(0.0) as usize,
                        (draw_x_f + reach).max(0.0) as usize,
                        (draw_baseline_f + effective_text_size * 0.4).max(0.0) as usize,
                    );
                    let health = NATIVE_TEXT_HEALTH.load(std::sync::atomic::Ordering::Relaxed);
                    let verify = health == 0;
                    let before = if verify { self.copy_region(region) } else { Vec::new() };
                    CGContextShowTextAtPoint(context, draw_x as f64, draw_baseline as f64, bytes.as_ptr().cast(), bytes.len());
                    CGContextFlush(context);
                    if verify {
                        let after = self.copy_region(region);
                        if !before.is_empty() && before == after {
                            // CoreGraphics produced no pixels: remember it once, then
                            // draw with the built-in glyphs so text stays visible.
                            NATIVE_TEXT_HEALTH.store(2, std::sync::atomic::Ordering::Relaxed);
                            NATIVE_TEXT_FALLBACKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            return self.draw_builtin_glyph_text(text, x, baseline, paint);
                        }
                        if before != after {
                            // Real pixels changed: the native stack works for this process.
                            NATIVE_TEXT_HEALTH.store(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
            }
            // Both the native-font path and the builtin rasterizer report the
            // same advance: the shared font-metrics table that Paint.measureText
            // uses, so centered/right-aligned text lands where it was measured.
            return x + crate::font_metrics::text_width(&bytes.iter().map(|&b| b as char).collect::<String>(), paint.text_size.max(1.0));
        }

        #[cfg(not(target_os = "ios"))]
        let _ = font_data;

        // Non-iOS test hosts retain the deterministic fallback rasterizer.
        self.draw_builtin_glyph_text(text, x, baseline, paint)
    }

    /// Copies the pixels of `(left, top, right, bottom)` clipped to the surface.
    #[cfg(target_os = "ios")]
    fn copy_region(&self, region: (usize, usize, usize, usize)) -> Vec<u32> {
        let (width, height) = (self.surface.width as usize, self.surface.height as usize);
        let (left, right) = (region.0.min(width), region.2.min(width));
        let (top, bottom) = (region.1.min(height), region.3.min(height));
        let mut out = Vec::with_capacity(right.saturating_sub(left) * bottom.saturating_sub(top));
        for row in top..bottom { out.extend_from_slice(&self.surface.pixels[row * width + left..row * width + right]); }
        out
    }

    /// 5x7 built-in glyphs scaled to the text size. Used on hosts without a native text
    /// stack and as the safety net when the native one draws nothing. The per-glyph
    /// pen advance uses the shared font-metrics table so the returned cursor
    /// matches Paint.measureText exactly (previously 6/7 em, which desynced
    /// measured layouts from painted text).
    fn draw_builtin_glyph_text(&mut self, text: &str, x: f32, baseline: f32, paint: &Paint) -> f32 {
        let scale = (paint.text_size / 7.0).max(1.0);
        let mut cursor = x;
        for ch in text.chars() {
            if ch == '\n' { continue; }
            let rows = glyph5x7(ch.to_ascii_uppercase());
            for (row, bits) in rows.iter().enumerate() {
                for col in 0..5 {
                    if bits & (1 << (4 - col)) != 0 {
                        let left = cursor + col as f32 * scale;
                        let top = baseline - 7.0 * scale + row as f32 * scale;
                        self.draw_rect(RectF::new(left, top, left + scale, top + scale), paint);
                    }
                }
            }
            cursor += crate::font_metrics::char_width(ch, paint.text_size.max(1.0));
        }
        cursor
    }

    pub fn draw_image_argb(&mut self,pixels:&[u32],width:u32,height:u32,left:i32,top:i32){
        self.draw_image_argb_scaled_alpha(pixels, width, height, left, top,
            left.saturating_add(width as i32), top.saturating_add(height as i32), 255);
    }

    /// Draw an ARGB bitmap into destination bounds using nearest-neighbour
    /// sampling and Android-style drawable alpha modulation.
    pub fn draw_image_argb_scaled_alpha(
        &mut self, pixels:&[u32], width:u32, height:u32,
        left:i32, top:i32, right:i32, bottom:i32, alpha:u8,
    ) {
        if width == 0 || height == 0 || right <= left || bottom <= top
            || (width as usize).checked_mul(height as usize) != Some(pixels.len()) || alpha == 0 {
            return;
        }
        let (transformed_left, transformed_top) = self.apply_transform(left as f32, top as f32);
        let (transformed_right, transformed_bottom) = self.apply_transform(right as f32, bottom as f32);
        let left = transformed_left.min(transformed_right);
        let right = transformed_left.max(transformed_right);
        let top = transformed_top.min(transformed_bottom);
        let bottom = transformed_top.max(transformed_bottom);
        let dst_width = (right as i64 - left as i64) as u64;
        let dst_height = (bottom as i64 - top as i64) as u64;
        let min_x = left.max(0);
        let max_x = right.min(self.surface.width as i32);
        let min_y = top.max(0);
        let max_y = bottom.min(self.surface.height as i32);
        if min_x >= max_x || min_y >= max_y { return; }
        // Unscaled opaque-modulation blits (full-screen backgrounds, tiles) copy
        // or skip whole rows; only rows that need blending go pixel by pixel.
        if alpha == 255 && dst_width == width as u64 && dst_height == height as u64 {
            let surface_width = self.surface.width as usize;
            let span = (max_x - min_x) as usize;
            let src_x = (min_x as i64 - left as i64) as usize;
            for dy in min_y..max_y {
                let sy = (dy as i64 - top as i64) as usize;
                let src_start = sy * width as usize + src_x;
                let src = &pixels[src_start..src_start + span];
                let dst_start = dy as usize * surface_width + min_x as usize;
                let Some(dst) = self.surface.pixels.get_mut(dst_start..dst_start + span) else { continue };
                let (all, any) = src.iter().fold((u32::MAX, 0u32), |(all, any), &p| (all & p, any | p));
                if all >> 24 == 255 {
                    dst.copy_from_slice(src);
                } else if any >> 24 != 0 {
                    for (dst, &src) in dst.iter_mut().zip(src) {
                        let a = src >> 24;
                        if a == 255 {
                            *dst = src;
                        } else if a > 0 {
                            *dst = Self::blend_argb_over(src, a, *dst);
                        }
                    }
                }
            }
            return;
        }
        // Per-column source indices are computed once (not one 64-bit division per pixel), and rows are
        // written through direct slices. Sampling is bit-for-bit identical to the previous per-pixel code.
        let columns: Vec<u32> = (min_x..max_x).map(|dx| {
            (((dx as i64 - left as i64) as u64 * width as u64) / dst_width).min(width as u64 - 1) as u32
        }).collect();
        let surface_width = self.surface.width as usize;
        for dy in min_y..max_y {
            let sy = (((dy as i64 - top as i64) as u64 * height as u64) / dst_height)
                .min(height as u64 - 1) as usize;
            let src_row = &pixels[sy * width as usize..(sy + 1) * width as usize];
            let dst_start = dy as usize * surface_width + min_x as usize;
            let Some(dst_row) = self.surface.pixels.get_mut(dst_start..dst_start + columns.len()) else { continue };
            if alpha == 255 {
                for (dst, &sx) in dst_row.iter_mut().zip(columns.iter()) {
                    let src = src_row[sx as usize];
                    let a = src >> 24;
                    if a == 255 {
                        *dst = src;
                    } else if a > 0 {
                        *dst = Self::blend_argb_over(src, a, *dst);
                    }
                }
            } else {
                for (dst, &sx) in dst_row.iter_mut().zip(columns.iter()) {
                    let src = src_row[sx as usize];
                    let a = (((src >> 24) & 255) * alpha as u32 + 127) / 255;
                    if a == 255 {
                        *dst = 0xff000000 | (src & 0x00ffffff);
                    } else if a > 0 {
                        *dst = Self::blend_argb_over(src, a, *dst);
                    }
                }
            }
        }
    }

    #[inline]
    fn blend_argb_over(src: u32, a: u32, dst: u32) -> u32 {
        let inv = 255 - a;
        let blend = |shift: u32| ((((src >> shift) & 255) * a + ((dst >> shift) & 255) * inv + 127) / 255) & 255;
        0xff000000 | (blend(16) << 16) | (blend(8) << 8) | blend(0)
    }

    pub fn draw_path(&mut self, path: &Path, paint: &Paint) {
        let mut cur_x = 0.0;
        let mut cur_y = 0.0;
        let mut start_x = 0.0;
        let mut start_y = 0.0;

        for verb in &path.verbs {
            match *verb {
                PathVerb::MoveTo(x, y) => {
                    cur_x = x;
                    cur_y = y;
                    start_x = x;
                    start_y = y;
                }
                PathVerb::LineTo(x, y) => {
                    self.draw_line(cur_x, cur_y, x, y, paint);
                    cur_x = x;
                    cur_y = y;
                }
                PathVerb::Close => {
                    self.draw_line(cur_x, cur_y, start_x, start_y, paint);
                    cur_x = start_x;
                    cur_y = start_y;
                }
            }
        }
    }
}

/// Process-wide CGFont cache keyed by the font file's length and content hash.
/// Entries live for the process (bounded), so callers must not release them.
#[cfg(target_os = "ios")]
unsafe fn cached_native_font(data: &[u8]) -> *mut std::ffi::c_void {
    use std::hash::{Hash, Hasher};
    static FONTS: std::sync::Mutex<Vec<(usize, u64, usize)>> = std::sync::Mutex::new(Vec::new());
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    // Head and tail identify a font file without hashing megabytes per draw.
    data[..data.len().min(4096)].hash(&mut hasher);
    data[data.len().saturating_sub(4096)..].hash(&mut hasher);
    let key = (data.len(), hasher.finish());
    let Ok(mut fonts) = FONTS.lock() else { return std::ptr::null_mut() };
    if let Some(entry) = fonts.iter().find(|entry| (entry.0, entry.1) == key) {
        return entry.2 as *mut std::ffi::c_void;
    }
    if fonts.len() >= 32 {
        return std::ptr::null_mut();
    }
    let mut font = std::ptr::null_mut();
    let cf_data = CFDataCreate(std::ptr::null(), data.as_ptr(), data.len() as isize);
    if !cf_data.is_null() {
        let provider = CGDataProviderCreateWithCFData(cf_data);
        if !provider.is_null() {
            font = CGFontCreateWithDataProvider(provider);
            CGDataProviderRelease(provider);
        }
        CFRelease(cf_data);
    }
    fonts.push((key.0, key.1, font as usize));
    font
}

fn glyph5x7(ch: char) -> [u8; 7] {
    match ch {
        'A'=>[14,17,17,31,17,17,17], 'B'=>[30,17,17,30,17,17,30],
        'C'=>[14,17,16,16,16,17,14], 'D'=>[30,17,17,17,17,17,30],
        'E'=>[31,16,16,30,16,16,31], 'F'=>[31,16,16,30,16,16,16],
        'G'=>[14,17,16,23,17,17,15], 'H'=>[17,17,17,31,17,17,17],
        'I'=>[14,4,4,4,4,4,14], 'J'=>[7,2,2,2,18,18,12],
        'K'=>[17,18,20,24,20,18,17], 'L'=>[16,16,16,16,16,16,31],
        'M'=>[17,27,21,21,17,17,17], 'N'=>[17,25,21,19,17,17,17],
        'O'=>[14,17,17,17,17,17,14], 'P'=>[30,17,17,30,16,16,16],
        'Q'=>[14,17,17,17,21,18,13], 'R'=>[30,17,17,30,20,18,17],
        'S'=>[15,16,16,14,1,1,30], 'T'=>[31,4,4,4,4,4,4],
        'U'=>[17,17,17,17,17,17,14], 'V'=>[17,17,17,17,17,10,4],
        'W'=>[17,17,17,21,21,21,10], 'X'=>[17,17,10,4,10,17,17],
        'Y'=>[17,17,10,4,4,4,4], 'Z'=>[31,1,2,4,8,16,31],
        '0'=>[14,17,19,21,25,17,14], '1'=>[4,12,4,4,4,4,14],
        '2'=>[14,17,1,2,4,8,31], '3'=>[30,1,1,14,1,1,30],
        '4'=>[2,6,10,18,31,2,2], '5'=>[31,16,16,30,1,1,30],
        '6'=>[14,16,16,30,17,17,14], '7'=>[31,1,2,4,8,8,8],
        '8'=>[14,17,17,14,17,17,14], '9'=>[14,17,17,15,1,1,14],
        '+'=>[0,4,4,31,4,4,0], '='=>[0,0,31,0,31,0,0],
        '-'=>[0,0,0,31,0,0,0], '−'=>[0,0,0,31,0,0,0],
        '×'=>[17,10,4,4,4,10,17], '*'=>[0,21,14,31,14,21,0],
        '÷'=>[0,4,0,31,0,4,0], '/'=>[1,2,2,4,8,8,16],
        '%'=>[17,2,4,8,16,17,0], '±'=>[0,4,4,31,4,4,31],
        '('=>[2,4,8,8,8,4,2], ')'=>[8,4,2,2,2,4,8],
        '['=>[14,8,8,8,8,8,14], ']'=>[14,2,2,2,2,2,14],
        '.'=>[0,0,0,0,0,12,12], ','=>[0,0,0,0,0,12,8],
        ':'=>[0,12,12,0,12,12,0], ' '=>[0;7],
        '!'=>[4,4,4,4,4,0,4], '?'=>[14,17,1,2,4,0,4],
        '⌫'=>[16,8,4,2,4,8,16],
        _=>[31,17,5,9,4,0,4]
    }
}

#[cfg(target_os = "ios")]
impl Drop for Canvas<'_> {
    fn drop(&mut self) {
        if let Some(context) = self.native_text_context.take() {
            unsafe { CGContextFlush(context); CGContextRelease(context); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draw_text_advance_matches_paint_measure_text_exactly() {
        // The 2048-class layout pattern is: measure with Paint.measureText,
        // then draw with Canvas.drawText, then keep drawing from the returned
        // cursor. Any advance mismatch between the two APIs compounds into
        // visibly miscentered tiles and scores.
        for (text, size) in [
            ("2048", 24.0),
            ("SCORE", 18.0),
            ("Tap to start", 12.0),
            ("OK", 40.0),
        ] {
            let measured = crate::font_metrics::text_width(text, size);
            let mut surface = Surface::new(256, 96);
            let mut canvas = Canvas::new(&mut surface);
            let mut paint = Paint::new();
            paint.text_size = size;
            let cursor = canvas.draw_text_with_font(text, 4.0, 40.0, &paint, None);
            drop(canvas);
            assert!(
                (cursor - 4.0 - measured).abs() < 0.001,
                "drawText advance {} must equal measureText width {} for {:?}",
                cursor - 4.0, measured, text
            );
        }
    }

    #[test]
    fn builtin_glyph_pen_advance_uses_shared_metrics() {
        let mut surface = Surface::new(64, 32);
        let mut canvas = Canvas::new(&mut surface);
        let mut paint = Paint::new();
        paint.text_size = 20.0;
        let advance = canvas.draw_builtin_glyph_text("ii", 2.0, 24.0, &paint);
        drop(canvas);
        // 'i' measures 0.28 em: the pen must step with the shared table
        // instead of the previous fixed 6/7 em glyph cell.
        let expected = 2.0 + 2.0 * crate::font_metrics::char_width('i', 20.0);
        assert!((advance - expected).abs() < 0.001, "advance {} vs {}", advance, expected);
    }

    #[test]
    fn numeric_text_uses_the_shared_font_rendering_path() {
        let mut surface = Surface::new(96, 48);
        let mut canvas = Canvas::new(&mut surface);
        let mut paint = Paint::new();
        paint.color = 0xff102030;
        paint.text_size = 30.0;
        let advance = canvas.draw_text_with_font("2048", 8.0, 38.0, &paint, None);
        drop(canvas);
        assert!(advance > 8.0);
        assert!(surface.pixels.iter().any(|pixel| *pixel == 0xff102030));
    }

    #[test]
    fn canvas_draws_rect_and_pixel() {
        let mut surface = Surface::new(100, 100);
        let mut canvas = Canvas::new(&mut surface);
        canvas.draw_color(0xffffffff);
        let mut paint = Paint::new();
        paint.set_color(0xffff0000);
        canvas.draw_rect(RectF::new(10.0, 10.0, 20.0, 20.0), &paint);
        assert_eq!(canvas.surface.get_pixel(15, 15), Some(0xffff0000));
        assert_eq!(canvas.surface.get_pixel(5, 5), Some(0xffffffff));
    }

    #[test]
    fn canvas_draws_text_and_image_pixels() {
        let mut surface = Surface::new(90, 20);
        let mut canvas = Canvas::new(&mut surface);
        let mut paint = Paint::new();
        paint.color = 0xffffffff;
        paint.text_size = 7.0;
        canvas.draw_text("STRIDE 123", 1.0, 9.0, &paint);
        assert_ne!(canvas.surface.get_pixel(2, 2), Some(0xff000000));
        canvas.draw_image_argb(&[0xffff0000, 0x8000ff00], 2, 1, 0, 10);
        assert_eq!(canvas.surface.get_pixel(0, 10), Some(0xffff0000));
        assert_eq!(canvas.surface.get_pixel(1, 10), Some(0xff008000));
    }

    #[test]
    fn bitmap_draw_respects_canvas_translation_and_scale() {
        let mut surface = Surface::new(12, 12);
        let mut canvas = Canvas::new(&mut surface);
        canvas.save();
        canvas.translate(2.0, 3.0);
        canvas.scale(2.0, 2.0);
        canvas.draw_image_argb(&[0xffff0000], 1, 1, 1, 1);
        assert_eq!(canvas.surface.get_pixel(4, 5), Some(0xffff0000));
        assert_eq!(canvas.surface.get_pixel(5, 6), Some(0xffff0000));
        assert_eq!(canvas.surface.get_pixel(3, 4), Some(0xff000000));
        canvas.restore();
    }

    #[test]
    fn scaled_bitmap_draw_honors_destination_bounds_and_global_alpha() {
        let mut surface = Surface::new(4, 4);
        surface.clear(0xff0000ff);
        let mut canvas = Canvas::new(&mut surface);
        canvas.draw_image_argb_scaled_alpha(
            &[0xffff0000], 1, 1, 1, 1, 3, 3, 128,
        );
        assert_eq!(canvas.surface.get_pixel(0, 0), Some(0xff0000ff));
        assert_eq!(canvas.surface.get_pixel(1, 1), Some(0xff80007f));
        assert_eq!(canvas.surface.get_pixel(2, 2), Some(0xff80007f));
        assert_eq!(canvas.surface.get_pixel(3, 3), Some(0xff0000ff));
    }

    #[test]
    fn calculator_key_glyphs_are_present_and_not_question_mark_fallbacks() {
        for symbol in ['A', 'C', '0', '9', '+', '-', '−', '×', '÷', '%', '=', '⌫'] {
            let glyph = glyph5x7(symbol);
            assert!(glyph.iter().any(|row| *row != 0), "missing visible glyph for {:?}", symbol);
            if matches!(symbol, '+' | '-' | '−' | '×' | '÷' | '⌫') {
                assert_ne!(glyph, glyph5x7('?'), "calculator symbol {:?} fell back to question-mark pixels", symbol);
            }
        }
    }

    #[test]
    fn canvas_transforms_and_circles() {
        let mut surface = Surface::new(100, 100);
        let mut canvas = Canvas::new(&mut surface);
        canvas.save();
        canvas.translate(50.0, 50.0);
        let mut paint = Paint::new();
        paint.set_color(0xff00ff00);
        canvas.draw_circle(0.0, 0.0, 10.0, &paint);
        assert_eq!(canvas.surface.get_pixel(50, 50), Some(0xff00ff00));
        canvas.restore();
    }
    #[test]
    fn canvas_draws_rounded_rect_with_clear_corners() {
        let mut surface = Surface::new(20, 20);
        let mut canvas = Canvas::new(&mut surface);
        let mut paint = Paint::new();
        paint.color = 0xffff0000;
        canvas.draw_round_rect(RectF::new(2.0, 2.0, 18.0, 18.0), 6.0, 6.0, &paint);
        assert_eq!(canvas.surface.get_pixel(10, 10), Some(0xffff0000));
        // Surface::new initializes untouched pixels to opaque black.
        assert_eq!(canvas.surface.get_pixel(2, 2), Some(0xff000000));
        assert_eq!(canvas.surface.get_pixel(5, 2), Some(0xff000000));
    }

    #[test]
    fn canvas_draws_rounded_rect_stroke_without_filling_center() {
        let mut surface = Surface::new(24, 24);
        let mut canvas = Canvas::new(&mut surface);
        let mut paint = Paint::new();
        paint.color = 0xff12abef;
        paint.style = PaintStyle::Stroke;
        paint.stroke_width = 2.0;

        canvas.draw_round_rect(RectF::new(2.0, 2.0, 22.0, 22.0), 6.0, 6.0, &paint);

        assert_eq!(canvas.surface.get_pixel(12, 12), Some(0xff000000));
        assert_eq!(canvas.surface.get_pixel(12, 2), Some(0xff12abef));
        assert_eq!(canvas.surface.get_pixel(0, 0), Some(0xff000000));
    }


    /// Straightforward per-pixel reference of the scaled/alpha bitmap blit.
    fn reference_blit(surface: &mut Surface, pixels: &[u32], w: u32, h: u32,
                      left: i32, top: i32, right: i32, bottom: i32, alpha: u8) {
        let dw = (right - left) as u64; let dh = (bottom - top) as u64;
        for dy in top.max(0)..bottom.min(surface.height as i32) {
            let sy = (((dy - top) as u64 * h as u64) / dh).min(h as u64 - 1) as u32;
            for dx in left.max(0)..right.min(surface.width as i32) {
                let sx = (((dx - left) as u64 * w as u64) / dw).min(w as u64 - 1) as u32;
                let src = pixels[(sy * w + sx) as usize];
                let a = (((src >> 24) & 255) * alpha as u32 + 127) / 255;
                if a == 255 { surface.set_pixel(dx as u32, dy as u32, 0xff000000 | (src & 0xffffff)); }
                else if a > 0 {
                    let dst = surface.get_pixel(dx as u32, dy as u32).unwrap();
                    let inv = 255 - a;
                    let b = |sh: u32| ((((src >> sh) & 255) * a + ((dst >> sh) & 255) * inv + 127) / 255) & 255;
                    surface.set_pixel(dx as u32, dy as u32, 0xff000000 | (b(16) << 16) | (b(8) << 8) | b(0));
                }
            }
        }
    }

    #[test]
    fn scaled_bitmap_blit_matches_reference_for_clipping_scaling_and_alpha() {
        let (w, h) = (13u32, 9u32);
        let pixels: Vec<u32> = (0..w * h)
            .map(|i| (((i * 37) % 256) << 24) | (i.wrapping_mul(2654435761) & 0x00ffffff)).collect();
        for &(l, t, r, b, alpha) in &[
            (2, 3, 15, 12, 255u8), (-5, -4, 30, 22, 255), (4, 1, 60, 40, 128),
            (0, 0, 13, 9, 77), (20, 15, 100, 90, 255), (-10, 5, 8, 30, 200),
        ] {
            let mut expected = Surface::new(40, 30);
            expected.clear(0xff336699);
            let mut actual = Surface::new(40, 30);
            actual.clear(0xff336699);
            reference_blit(&mut expected, &pixels, w, h, l, t, r, b, alpha);
            Canvas::new(&mut actual).draw_image_argb_scaled_alpha(&pixels, w, h, l, t, r, b, alpha);
            assert_eq!(actual.pixels, expected.pixels, "mismatch for rect ({l},{t},{r},{b}) alpha {alpha}");
        }
    }

    #[test]
    #[ignore = "benchmark: cargo test --release -- --ignored --nocapture"]
    fn bench_full_surface_bitmap_blit() {
        let (w, h) = (1166u32, 1166u32);
        let pixels = vec![0xffaa5533u32; (w * h) as usize];
        let mut surface = Surface::new(1242, 2688);
        let start = std::time::Instant::now();
        for _ in 0..20 {
            Canvas::new(&mut surface).draw_image_argb_scaled_alpha(&pixels, w, h, 38, 700, 38 + 1166, 700 + 1166, 255);
        }
        eprintln!("1166x1166 blit: {:.2} ms each", start.elapsed().as_secs_f64() * 1000.0 / 20.0);
    }
}

#[cfg(test)]
mod blit_tests {
    use super::*;

    #[test]
    fn unscaled_fast_path_matches_per_pixel_blending() {
        // Rows: fully opaque, fully transparent, and mixed; clipped on both axes.
        let pixels = [
            0xff102030, 0xff405060, 0xff708090,
            0x00ffffff, 0x00123456, 0x00000000,
            0xff0000ff, 0x80ff0000, 0x00000000,
        ];
        let mut surface = Surface::new(4, 4);
        surface.clear(0xff00ff00);
        {
            let mut canvas = Canvas::new(&mut surface);
            canvas.draw_image_argb(&pixels, 3, 3, -1, 1);
        }
        let mut expected = vec![0xff00ff00u32; 16];
        for y in 0..3usize {
            for x in 1..3usize {
                let src = pixels[y * 3 + x];
                let a = src >> 24;
                if a > 0 {
                    let at = (y + 1) * 4 + x - 1;
                    expected[at] = if a == 255 { src } else { Canvas::blend_argb_over(src, a, expected[at]) };
                }
            }
        }
        assert_eq!(surface.pixels, expected);
    }
}
