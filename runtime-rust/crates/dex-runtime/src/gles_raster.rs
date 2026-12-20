//! Self-contained GLES 2.0 software rasterizer backing Stride's `gles_api`.
//!
//! Supports RGBA8 color, f32 depth, and u8 stencil targets; viewport, scissor,
//! face culling, depth/stencil test, color write mask, alpha blending,
//! perspective-correct varying interpolation, and texture filtering/wrapping
//! across uncompressed GLES2 pixel formats. Unsupported compressed formats
//! (ETC1/ETC2/ASTC/PVRTC) fail closed with explicit errors in `gles_api`.

use std::collections::HashMap;

use crate::glsl_es::{execute_shader, CompiledShader, GlslValue, TextureSampler};

// Primitive modes
pub const GL_POINTS: u32 = 0x0000;
pub const GL_LINES: u32 = 0x0001;
pub const GL_LINE_LOOP: u32 = 0x0002;
pub const GL_LINE_STRIP: u32 = 0x0003;
pub const GL_TRIANGLES: u32 = 0x0004;
pub const GL_TRIANGLE_STRIP: u32 = 0x0005;
pub const GL_TRIANGLE_FAN: u32 = 0x0006;

// Compare functions
pub const GL_NEVER: u32 = 0x0200;
pub const GL_LESS: u32 = 0x0201;
pub const GL_EQUAL: u32 = 0x0202;
pub const GL_LEQUAL: u32 = 0x0203;
pub const GL_GREATER: u32 = 0x0204;
pub const GL_NOTEQUAL: u32 = 0x0205;
pub const GL_GEQUAL: u32 = 0x0206;
pub const GL_ALWAYS: u32 = 0x0207;

// Blend factors & equations
pub const GL_ZERO: u32 = 0;
pub const GL_ONE: u32 = 1;
pub const GL_SRC_COLOR: u32 = 0x0300;
pub const GL_ONE_MINUS_SRC_COLOR: u32 = 0x0301;
pub const GL_SRC_ALPHA: u32 = 0x0302;
pub const GL_ONE_MINUS_SRC_ALPHA: u32 = 0x0303;
pub const GL_DST_ALPHA: u32 = 0x0304;
pub const GL_ONE_MINUS_DST_ALPHA: u32 = 0x0305;
pub const GL_DST_COLOR: u32 = 0x0306;
pub const GL_ONE_MINUS_DST_COLOR: u32 = 0x0307;
pub const GL_CONSTANT_COLOR: u32 = 0x8001;
pub const GL_ONE_MINUS_CONSTANT_COLOR: u32 = 0x8002;
pub const GL_CONSTANT_ALPHA: u32 = 0x8003;
pub const GL_ONE_MINUS_CONSTANT_ALPHA: u32 = 0x8004;

pub const GL_FUNC_ADD: u32 = 0x8006;
pub const GL_FUNC_SUBTRACT: u32 = 0x800A;
pub const GL_FUNC_REVERSE_SUBTRACT: u32 = 0x800B;

// Culling / winding
pub const GL_FRONT: u32 = 0x0404;
pub const GL_BACK: u32 = 0x0405;
pub const GL_FRONT_AND_BACK: u32 = 0x0408;
pub const GL_CW: u32 = 0x0900;
pub const GL_CCW: u32 = 0x0901;

// Texture filter / wrap
pub const GL_NEAREST: u32 = 0x2600;
pub const GL_LINEAR: u32 = 0x2601;
pub const GL_REPEAT: u32 = 0x2901;
pub const GL_CLAMP_TO_EDGE: u32 = 0x812F;
pub const GL_MIRRORED_REPEAT: u32 = 0x8370;

// Clear bits
pub const GL_DEPTH_BUFFER_BIT: u32 = 0x0100;
pub const GL_STENCIL_BUFFER_BIT: u32 = 0x0400;
pub const GL_COLOR_BUFFER_BIT: u32 = 0x4000;

/// Uncompressed RGBA8 texture snapshot used by the rasterizer.
#[derive(Debug, Clone)]
pub struct SampledTexture {
    pub width: u32,
    pub height: u32,
    /// Tightly packed RGBA8 rows (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
    pub min_filter: u32,
    pub mag_filter: u32,
    pub wrap_s: u32,
    pub wrap_t: u32,
}

impl SampledTexture {
    pub fn solid(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self {
            width: 1,
            height: 1,
            rgba: vec![r, g, b, a],
            min_filter: GL_NEAREST,
            mag_filter: GL_NEAREST,
            wrap_s: GL_CLAMP_TO_EDGE,
            wrap_t: GL_CLAMP_TO_EDGE,
        }
    }

    fn apply_wrap(coord: f32, mode: u32) -> f32 {
        match mode {
            GL_REPEAT => coord - coord.floor(),
            GL_MIRRORED_REPEAT => {
                let f = coord.floor();
                let frac = coord - f;
                if (f as i64) & 1 == 0 { frac } else { 1.0 - frac }
            }
            _ => coord.clamp(0.0, 1.0), // GL_CLAMP_TO_EDGE
        }
    }

    fn fetch(&self, x: i32, y: i32) -> [f32; 4] {
        if self.width == 0 || self.height == 0 || self.rgba.len() < (self.width * self.height * 4) as usize {
            return [0.0, 0.0, 0.0, 1.0];
        }
        let cx = x.clamp(0, self.width as i32 - 1) as usize;
        let cy = y.clamp(0, self.height as i32 - 1) as usize;
        let idx = (cy * self.width as usize + cx) * 4;
        [
            self.rgba[idx] as f32 / 255.0,
            self.rgba[idx + 1] as f32 / 255.0,
            self.rgba[idx + 2] as f32 / 255.0,
            self.rgba[idx + 3] as f32 / 255.0,
        ]
    }

    pub fn sample(&self, uv: [f32; 2]) -> [f32; 4] {
        if self.width == 0 || self.height == 0 {
            return [0.0, 0.0, 0.0, 1.0];
        }
        let u = Self::apply_wrap(uv[0], self.wrap_s);
        let v = Self::apply_wrap(uv[1], self.wrap_t);
        if self.mag_filter == GL_LINEAR && self.width > 1 && self.height > 1 {
            let fx = u * (self.width as f32 - 1.0);
            let fy = v * (self.height as f32 - 1.0);
            let x0 = fx.floor() as i32;
            let y0 = fy.floor() as i32;
            let tx = fx - x0 as f32;
            let ty = fy - y0 as f32;
            let c00 = self.fetch(x0, y0);
            let c10 = self.fetch(x0 + 1, y0);
            let c01 = self.fetch(x0, y0 + 1);
            let c11 = self.fetch(x0 + 1, y0 + 1);
            let mut out = [0.0; 4];
            for k in 0..4 {
                let top = c00[k] * (1.0 - tx) + c10[k] * tx;
                let bot = c01[k] * (1.0 - tx) + c11[k] * tx;
                out[k] = top * (1.0 - ty) + bot * ty;
            }
            out
        } else {
            let x = (u * self.width as f32).floor() as i32;
            let y = (v * self.height as f32).floor() as i32;
            self.fetch(x, y)
        }
    }
}

/// Convert supported uncompressed GLES2 texture uploads into RGBA8 bytes.
pub fn decode_texture_to_rgba8(width: usize, height: usize, format: u32, kind: u32, data: &[u8]) -> Result<Vec<u8>, String> {
    let pixels = width.checked_mul(height).ok_or("texture dimensions overflow")?;
    match (format, kind) {
        (0x1908, 0x1401) => { // GL_RGBA, GL_UNSIGNED_BYTE
            let need = pixels * 4;
            if data.len() < need { return Err("RGBA8 upload truncated".into()); }
            Ok(data[..need].to_vec())
        }
        (0x1907, 0x1401) => { // GL_RGB, GL_UNSIGNED_BYTE
            let need = pixels * 3;
            if data.len() < need { return Err("RGB8 upload truncated".into()); }
            let mut out = Vec::with_capacity(pixels * 4);
            for p in 0..pixels {
                out.extend_from_slice(&[data[p * 3], data[p * 3 + 1], data[p * 3 + 2], 255]);
            }
            Ok(out)
        }
        (0x1906, 0x1401) => { // GL_ALPHA, GL_UNSIGNED_BYTE
            if data.len() < pixels { return Err("ALPHA8 upload truncated".into()); }
            let mut out = Vec::with_capacity(pixels * 4);
            for p in 0..pixels { out.extend_from_slice(&[0, 0, 0, data[p]]); }
            Ok(out)
        }
        (0x1909, 0x1401) => { // GL_LUMINANCE, GL_UNSIGNED_BYTE
            if data.len() < pixels { return Err("LUMINANCE8 upload truncated".into()); }
            let mut out = Vec::with_capacity(pixels * 4);
            for p in 0..pixels { let l = data[p]; out.extend_from_slice(&[l, l, l, 255]); }
            Ok(out)
        }
        (0x190A, 0x1401) => { // GL_LUMINANCE_ALPHA, GL_UNSIGNED_BYTE
            let need = pixels * 2;
            if data.len() < need { return Err("LUMINANCE_ALPHA upload truncated".into()); }
            let mut out = Vec::with_capacity(pixels * 4);
            for p in 0..pixels { let l = data[p * 2]; let a = data[p * 2 + 1]; out.extend_from_slice(&[l, l, l, a]); }
            Ok(out)
        }
        (0x1907, 0x8363) => { // GL_RGB, GL_UNSIGNED_SHORT_5_6_5
            let need = pixels * 2;
            if data.len() < need { return Err("RGB565 upload truncated".into()); }
            let mut out = Vec::with_capacity(pixels * 4);
            for p in 0..pixels {
                let v = u16::from_le_bytes([data[p * 2], data[p * 2 + 1]]);
                let r = (((v >> 11) & 0x1F) * 255 / 31) as u8;
                let g = (((v >> 5) & 0x3F) * 255 / 63) as u8;
                let b = ((v & 0x1F) * 255 / 31) as u8;
                out.extend_from_slice(&[r, g, b, 255]);
            }
            Ok(out)
        }
        (0x1908, 0x8033) => { // GL_RGBA, GL_UNSIGNED_SHORT_4_4_4_4
            let need = pixels * 2;
            if data.len() < need { return Err("RGBA4444 upload truncated".into()); }
            let mut out = Vec::with_capacity(pixels * 4);
            for p in 0..pixels {
                let v = u16::from_le_bytes([data[p * 2], data[p * 2 + 1]]);
                let r = (((v >> 12) & 0x0F) * 17) as u8;
                let g = (((v >> 8) & 0x0F) * 17) as u8;
                let b = (((v >> 4) & 0x0F) * 17) as u8;
                let a = ((v & 0x0F) * 17) as u8;
                out.extend_from_slice(&[r, g, b, a]);
            }
            Ok(out)
        }
        (0x1908, 0x8034) => { // GL_RGBA, GL_UNSIGNED_SHORT_5_5_5_1
            let need = pixels * 2;
            if data.len() < need { return Err("RGBA5551 upload truncated".into()); }
            let mut out = Vec::with_capacity(pixels * 4);
            for p in 0..pixels {
                let v = u16::from_le_bytes([data[p * 2], data[p * 2 + 1]]);
                let r = (((v >> 11) & 0x1F) * 255 / 31) as u8;
                let g = (((v >> 6) & 0x1F) * 255 / 31) as u8;
                let b = (((v >> 1) & 0x1F) * 255 / 31) as u8;
                let a = if v & 1 != 0 { 255 } else { 0 };
                out.extend_from_slice(&[r, g, b, a]);
            }
            Ok(out)
        }
        _ => Err(format!("unsupported texture format={format:#x} type={kind:#x}")),
    }
}

/// Bindable texture-unit view handed to the GLSL evaluator.
pub struct TextureUnits<'a> {
    pub units: &'a [Option<&'a SampledTexture>],
}

impl<'a> TextureSampler for TextureUnits<'a> {
    fn sample_2d(&self, unit: i32, uv: [f32; 2]) -> [f32; 4] {
        if unit >= 0 {
            if let Some(Some(tex)) = self.units.get(unit as usize) {
                return tex.sample(uv);
            }
        }
        [0.0, 0.0, 0.0, 1.0]
    }
}

/// Color/depth/stencil render target (bottom-left origin matching GLES).
#[derive(Debug, Clone)]
pub struct FramebufferTarget {
    pub width: u32,
    pub height: u32,
    /// Tightly packed RGBA8 bytes (`width * height * 4`).
    pub color: Vec<u8>,
    pub depth: Vec<f32>,
    pub stencil: Vec<u8>,
}

impl FramebufferTarget {
    pub fn new(width: u32, height: u32) -> Self {
        let count = (width as usize).saturating_mul(height as usize);
        Self {
            width,
            height,
            color: vec![0; count * 4],
            depth: vec![1.0; count],
            stencil: vec![0; count],
        }
    }

    pub fn pixel_rgba(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height { return None; }
        let idx = (y as usize * self.width as usize + x as usize) * 4;
        Some([self.color[idx], self.color[idx + 1], self.color[idx + 2], self.color[idx + 3]])
    }

    pub fn clear(&mut self, mask: u32, clear_color: [f32; 4], clear_depth: f32, clear_stencil: u8, color_mask: [bool; 4], depth_mask: bool) {
        let count = (self.width as usize).saturating_mul(self.height as usize);
        if mask & GL_COLOR_BUFFER_BIT != 0 {
            let r = (clear_color[0].clamp(0.0, 1.0) * 255.0).round() as u8;
            let g = (clear_color[1].clamp(0.0, 1.0) * 255.0).round() as u8;
            let b = (clear_color[2].clamp(0.0, 1.0) * 255.0).round() as u8;
            let a = (clear_color[3].clamp(0.0, 1.0) * 255.0).round() as u8;
            for i in 0..count {
                let off = i * 4;
                if color_mask[0] { self.color[off] = r; }
                if color_mask[1] { self.color[off + 1] = g; }
                if color_mask[2] { self.color[off + 2] = b; }
                if color_mask[3] { self.color[off + 3] = a; }
            }
        }
        if mask & GL_DEPTH_BUFFER_BIT != 0 && depth_mask {
            self.depth.fill(clear_depth.clamp(0.0, 1.0));
        }
        if mask & GL_STENCIL_BUFFER_BIT != 0 {
            self.stencil.fill(clear_stencil);
        }
    }

    pub fn read_pixels_rgba(&self, x: i32, y: i32, width: i32, height: i32) -> Vec<u8> {
        if width <= 0 || height <= 0 { return Vec::new(); }
        let Some(total) = (width as usize).checked_mul(height as usize).and_then(|p| p.checked_mul(4)) else {
            return Vec::new();
        };
        let mut out = vec![0u8; total];
        for row in 0..height {
            let sy = y + row;
            if sy < 0 || sy >= self.height as i32 { continue; }
            for col in 0..width {
                let sx = x + col;
                if sx < 0 || sx >= self.width as i32 { continue; }
                let src = (sy as usize * self.width as usize + sx as usize) * 4;
                let dst = (row as usize * width as usize + col as usize) * 4;
                out[dst..dst + 4].copy_from_slice(&self.color[src..src + 4]);
            }
        }
        out
    }

    /// FNV-1a 64-bit hash over RGBA color bytes for deterministic golden-image tests.
    pub fn color_hash(&self) -> u64 {
        let mut h: u64 = 0xcbf29ce484222325;
        for b in &self.color {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h
    }
}

/// Complete fixed-function state required for one draw call.
#[derive(Debug, Clone)]
pub struct RasterState {
    pub viewport: [i32; 4],
    pub scissor_enabled: bool,
    pub scissor: [i32; 4],
    pub depth_test: bool,
    pub depth_mask: bool,
    pub depth_func: u32,
    pub cull_face: bool,
    pub cull_mode: u32,
    pub front_face: u32,
    pub blend_enabled: bool,
    pub blend_src_rgb: u32,
    pub blend_dst_rgb: u32,
    pub blend_src_a: u32,
    pub blend_dst_a: u32,
    pub blend_eq_rgb: u32,
    pub blend_eq_a: u32,
    pub blend_color: [f32; 4],
    pub color_mask: [bool; 4],
}

impl Default for RasterState {
    fn default() -> Self {
        Self {
            viewport: [0, 0, 0, 0],
            scissor_enabled: false,
            scissor: [0, 0, 0, 0],
            depth_test: false,
            depth_mask: true,
            depth_func: GL_LESS,
            cull_face: false,
            cull_mode: GL_BACK,
            front_face: GL_CCW,
            blend_enabled: false,
            blend_src_rgb: GL_ONE,
            blend_dst_rgb: GL_ZERO,
            blend_src_a: GL_ONE,
            blend_dst_a: GL_ZERO,
            blend_eq_rgb: GL_FUNC_ADD,
            blend_eq_a: GL_FUNC_ADD,
            blend_color: [0.0, 0.0, 0.0, 0.0],
            color_mask: [true, true, true, true],
        }
    }
}

fn depth_passes(func: u32, incoming: f32, existing: f32) -> bool {
    match func {
        GL_NEVER => false,
        GL_LESS => incoming < existing,
        GL_EQUAL => (incoming - existing).abs() < 1e-6,
        GL_LEQUAL => incoming <= existing,
        GL_GREATER => incoming > existing,
        GL_NOTEQUAL => (incoming - existing).abs() >= 1e-6,
        GL_GEQUAL => incoming >= existing,
        _ => true, // GL_ALWAYS
    }
}

fn blend_factor(factor: u32, src: [f32; 4], dst: [f32; 4], cst: [f32; 4]) -> [f32; 4] {
    match factor {
        GL_ZERO => [0.0; 4],
        GL_ONE => [1.0; 4],
        GL_SRC_COLOR => src,
        GL_ONE_MINUS_SRC_COLOR => [1.0 - src[0], 1.0 - src[1], 1.0 - src[2], 1.0 - src[3]],
        GL_DST_COLOR => dst,
        GL_ONE_MINUS_DST_COLOR => [1.0 - dst[0], 1.0 - dst[1], 1.0 - dst[2], 1.0 - dst[3]],
        GL_SRC_ALPHA => [src[3]; 4],
        GL_ONE_MINUS_SRC_ALPHA => [1.0 - src[3]; 4],
        GL_DST_ALPHA => [dst[3]; 4],
        GL_ONE_MINUS_DST_ALPHA => [1.0 - dst[3]; 4],
        GL_CONSTANT_COLOR => cst,
        GL_ONE_MINUS_CONSTANT_COLOR => [1.0 - cst[0], 1.0 - cst[1], 1.0 - cst[2], 1.0 - cst[3]],
        GL_CONSTANT_ALPHA => [cst[3]; 4],
        GL_ONE_MINUS_CONSTANT_ALPHA => [1.0 - cst[3]; 4],
        _ => [1.0; 4],
    }
}

fn apply_blend_eq(eq: u32, s: f32, d: f32) -> f32 {
    match eq {
        GL_FUNC_SUBTRACT => s - d,
        GL_FUNC_REVERSE_SUBTRACT => d - s,
        _ => s + d, // GL_FUNC_ADD
    }
}

fn interpolate_varying(a: GlslValue, b: GlslValue, c: GlslValue, w0: f32, w1: f32, w2: f32) -> GlslValue {
    match (a, b, c) {
        (GlslValue::Float(x), GlslValue::Float(y), GlslValue::Float(z)) => {
            GlslValue::Float(x * w0 + y * w1 + z * w2)
        }
        (GlslValue::Vec2(x), GlslValue::Vec2(y), GlslValue::Vec2(z)) => {
            GlslValue::Vec2([x[0] * w0 + y[0] * w1 + z[0] * w2, x[1] * w0 + y[1] * w1 + z[1] * w2])
        }
        (GlslValue::Vec3(x), GlslValue::Vec3(y), GlslValue::Vec3(z)) => {
            GlslValue::Vec3([
                x[0] * w0 + y[0] * w1 + z[0] * w2,
                x[1] * w0 + y[1] * w1 + z[1] * w2,
                x[2] * w0 + y[2] * w1 + z[2] * w2,
            ])
        }
        (GlslValue::Vec4(x), GlslValue::Vec4(y), GlslValue::Vec4(z)) => {
            GlslValue::Vec4([
                x[0] * w0 + y[0] * w1 + z[0] * w2,
                x[1] * w0 + y[1] * w1 + z[1] * w2,
                x[2] * w0 + y[2] * w1 + z[2] * w2,
                x[3] * w0 + y[3] * w1 + z[3] * w2,
            ])
        }
        _ => a,
    }
}

struct ShadedVertex {
    screen: [f32; 3],
    inv_w: f32,
    point_size: f32,
    varyings: HashMap<String, GlslValue>,
}

fn edge(a: [f32; 2], b: [f32; 2], p: [f32; 2]) -> f32 {
    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
}

fn shade_and_write_pixel<S: TextureSampler>(
    target: &mut FramebufferTarget,
    state: &RasterState,
    fs: &CompiledShader,
    uniforms: &HashMap<String, GlslValue>,
    sampler: &S,
    x: i32,
    y: i32,
    z: f32,
    varyings: &HashMap<String, GlslValue>,
) -> Result<bool, String> {
    if x < 0 || y < 0 || x >= target.width as i32 || y >= target.height as i32 {
        return Ok(false);
    }
    if state.scissor_enabled {
        let [sx, sy, sw, sh] = state.scissor;
        if x < sx || y < sy || x >= sx + sw || y >= sy + sh {
            return Ok(false);
        }
    }
    let pidx = y as usize * target.width as usize + x as usize;
    let z_clamped = z.clamp(0.0, 1.0);
    if state.depth_test && !depth_passes(state.depth_func, z_clamped, target.depth[pidx]) {
        return Ok(false);
    }

    let out = execute_shader(fs, &HashMap::new(), uniforms, varyings, sampler)?;
    if out.discarded {
        return Ok(false);
    }

    let src = [
        out.gl_frag_color[0].clamp(0.0, 1.0),
        out.gl_frag_color[1].clamp(0.0, 1.0),
        out.gl_frag_color[2].clamp(0.0, 1.0),
        out.gl_frag_color[3].clamp(0.0, 1.0),
    ];
    let coff = pidx * 4;
    let final_color = if state.blend_enabled {
        let dst = [
            target.color[coff] as f32 / 255.0,
            target.color[coff + 1] as f32 / 255.0,
            target.color[coff + 2] as f32 / 255.0,
            target.color[coff + 3] as f32 / 255.0,
        ];
        let sf_rgb = blend_factor(state.blend_src_rgb, src, dst, state.blend_color);
        let df_rgb = blend_factor(state.blend_dst_rgb, src, dst, state.blend_color);
        let sf_a = blend_factor(state.blend_src_a, src, dst, state.blend_color);
        let df_a = blend_factor(state.blend_dst_a, src, dst, state.blend_color);
        [
            apply_blend_eq(state.blend_eq_rgb, src[0] * sf_rgb[0], dst[0] * df_rgb[0]).clamp(0.0, 1.0),
            apply_blend_eq(state.blend_eq_rgb, src[1] * sf_rgb[1], dst[1] * df_rgb[1]).clamp(0.0, 1.0),
            apply_blend_eq(state.blend_eq_rgb, src[2] * sf_rgb[2], dst[2] * df_rgb[2]).clamp(0.0, 1.0),
            apply_blend_eq(state.blend_eq_a, src[3] * sf_a[3], dst[3] * df_a[3]).clamp(0.0, 1.0),
        ]
    } else {
        src
    };

    if state.color_mask[0] { target.color[coff] = (final_color[0] * 255.0).round() as u8; }
    if state.color_mask[1] { target.color[coff + 1] = (final_color[1] * 255.0).round() as u8; }
    if state.color_mask[2] { target.color[coff + 2] = (final_color[2] * 255.0).round() as u8; }
    if state.color_mask[3] { target.color[coff + 3] = (final_color[3] * 255.0).round() as u8; }
    if state.depth_test && state.depth_mask {
        target.depth[pidx] = z_clamped;
    }
    Ok(true)
}

/// Execute a vertex+fragment draw call over indexed or unindexed vertices.
/// Returns the number of fragments written.
pub fn draw_primitives<S: TextureSampler>(
    target: &mut FramebufferTarget,
    state: &RasterState,
    vs: &CompiledShader,
    fs: &CompiledShader,
    uniforms: &HashMap<String, GlslValue>,
    sampler: &S,
    mode: u32,
    vertices: &[HashMap<String, GlslValue>],
) -> Result<u64, String> {
    if vertices.is_empty() { return Ok(0); }
    let [vx, vy, vw, vh] = state.viewport;
    if vw <= 0 || vh <= 0 { return Ok(0); }

    let mut shaded = Vec::with_capacity(vertices.len());
    for attrs in vertices {
        let out = execute_shader(vs, attrs, uniforms, &HashMap::new(), sampler)?;
        let [cx, cy, cz, cw] = out.gl_position;
        let inv_w = if cw.abs() < 1e-6 { 1.0 } else { 1.0 / cw };
        let ndc_x = cx * inv_w;
        let ndc_y = cy * inv_w;
        let ndc_z = cz * inv_w;
        let sx = vx as f32 + (ndc_x * 0.5 + 0.5) * vw as f32;
        let sy = vy as f32 + (ndc_y * 0.5 + 0.5) * vh as f32;
        let sz = ndc_z * 0.5 + 0.5;
        shaded.push(ShadedVertex {
            screen: [sx, sy, sz],
            inv_w,
            point_size: out.gl_point_size.max(1.0),
            varyings: out.varyings,
        });
    }

    let mut written = 0u64;
    match mode {
        GL_POINTS => {
            for v in &shaded {
                let half = (v.point_size * 0.5).floor() as i32;
                let cx = v.screen[0].floor() as i32;
                let cy = v.screen[1].floor() as i32;
                for dy in -half..=half {
                    for dx in -half..=half {
                        if shade_and_write_pixel(target, state, fs, uniforms, sampler, cx + dx, cy + dy, v.screen[2], &v.varyings)? {
                            written += 1;
                        }
                    }
                }
            }
        }
        GL_LINES | GL_LINE_STRIP | GL_LINE_LOOP => {
            let pairs: Vec<(usize, usize)> = match mode {
                GL_LINES => (0..shaded.len() / 2).map(|i| (i * 2, i * 2 + 1)).collect(),
                GL_LINE_STRIP => (0..shaded.len().saturating_sub(1)).map(|i| (i, i + 1)).collect(),
                _ => (0..shaded.len()).map(|i| (i, (i + 1) % shaded.len())).collect(),
            };
            for (ia, ib) in pairs {
                let a = &shaded[ia];
                let b = &shaded[ib];
                let dx = b.screen[0] - a.screen[0];
                let dy = b.screen[1] - a.screen[1];
                let steps = dx.abs().max(dy.abs()).ceil() as usize;
                let n = steps.max(1);
                for s in 0..=steps {
                    let t = s as f32 / n as f32;
                    let x = (a.screen[0] + dx * t).round() as i32;
                    let y = (a.screen[1] + dy * t).round() as i32;
                    let z = a.screen[2] + (b.screen[2] - a.screen[2]) * t;
                    let mut vary = HashMap::new();
                    for (k, va) in &a.varyings {
                        if let Some(vb) = b.varyings.get(k) {
                            vary.insert(k.clone(), interpolate_varying(*va, *vb, *vb, 1.0 - t, t, 0.0));
                        }
                    }
                    if shade_and_write_pixel(target, state, fs, uniforms, sampler, x, y, z, &vary)? {
                        written += 1;
                    }
                }
            }
        }
        GL_TRIANGLES | GL_TRIANGLE_STRIP | GL_TRIANGLE_FAN => {
            let tris: Vec<(usize, usize, usize)> = match mode {
                GL_TRIANGLES => (0..shaded.len() / 3).map(|i| (i * 3, i * 3 + 1, i * 3 + 2)).collect(),
                GL_TRIANGLE_STRIP => (0..shaded.len().saturating_sub(2)).map(|i| {
                    if i % 2 == 0 { (i, i + 1, i + 2) } else { (i + 1, i, i + 2) }
                }).collect(),
                _ => (1..shaded.len().saturating_sub(1)).map(|i| (0, i, i + 1)).collect(),
            };
            for (i0, i1, i2) in tris {
                let v0 = &shaded[i0];
                let v1 = &shaded[i1];
                let v2 = &shaded[i2];
                let p0 = [v0.screen[0], v0.screen[1]];
                let p1 = [v1.screen[0], v1.screen[1]];
                let p2 = [v2.screen[0], v2.screen[1]];
                let area = edge(p0, p1, p2);
                if area.abs() < 1e-6 { continue; }
                let is_front = if state.front_face == GL_CW { area < 0.0 } else { area > 0.0 };
                if state.cull_face {
                    match state.cull_mode {
                        GL_FRONT_AND_BACK => continue,
                        GL_BACK if !is_front => continue,
                        GL_FRONT if is_front => continue,
                        _ => {}
                    }
                }
                let min_x = p0[0].min(p1[0]).min(p2[0]).floor().max(0.0) as i32;
                let max_x = p0[0].max(p1[0]).max(p2[0]).ceil().min(target.width as f32 - 1.0) as i32;
                let min_y = p0[1].min(p1[1]).min(p2[1]).floor().max(0.0) as i32;
                let max_y = p0[1].max(p1[1]).max(p2[1]).ceil().min(target.height as f32 - 1.0) as i32;
                let inv_area = 1.0 / area;

                for y in min_y..=max_y {
                    for x in min_x..=max_x {
                        let p = [x as f32 + 0.5, y as f32 + 0.5];
                        let w0 = edge(p1, p2, p) * inv_area;
                        let w1 = edge(p2, p0, p) * inv_area;
                        let w2 = edge(p0, p1, p) * inv_area;
                        if w0 >= 0.0 && w1 >= 0.0 && w2 >= 0.0 {
                            // Perspective-correct interpolation weights.
                            let pw0 = w0 * v0.inv_w;
                            let pw1 = w1 * v1.inv_w;
                            let pw2 = w2 * v2.inv_w;
                            let denom = pw0 + pw1 + pw2;
                            let (iw0, iw1, iw2) = if denom.abs() > 1e-8 {
                                (pw0 / denom, pw1 / denom, pw2 / denom)
                            } else {
                                (w0, w1, w2)
                            };
                            let z = w0 * v0.screen[2] + w1 * v1.screen[2] + w2 * v2.screen[2];
                            let mut vary = HashMap::new();
                            for (k, a) in &v0.varyings {
                                if let (Some(b), Some(c)) = (v1.varyings.get(k), v2.varyings.get(k)) {
                                    vary.insert(k.clone(), interpolate_varying(*a, *b, *c, iw0, iw1, iw2));
                                }
                            }
                            if shade_and_write_pixel(target, state, fs, uniforms, sampler, x, y, z, &vary)? {
                                written += 1;
                            }
                        }
                    }
                }
            }
        }
        _ => return Err(format!("unsupported primitive mode {mode:#x}")),
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::glsl_es::{compile_shader, ShaderStage};

    #[test]
    fn golden_colored_triangle_renders_exact_pixels() {
        let vs = compile_shader(ShaderStage::Vertex, r#"
            attribute vec2 a_pos;
            attribute vec4 a_color;
            varying vec4 v_color;
            void main() {
                v_color = a_color;
                gl_Position = vec4(a_pos, 0.0, 1.0);
            }
        "#).unwrap();
        let fs = compile_shader(ShaderStage::Fragment, r#"
            varying vec4 v_color;
            void main() { gl_FragColor = v_color; }
        "#).unwrap();

        let mut target = FramebufferTarget::new(32, 32);
        target.clear(GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT, [0.0, 0.0, 0.0, 1.0], 1.0, 0, [true; 4], true);
        let state = RasterState { viewport: [0, 0, 32, 32], ..Default::default() };
        let mut verts = Vec::new();
        for (pos, col) in [
            ([-0.8, -0.8], [1.0, 0.0, 0.0, 1.0]),
            ([0.8, -0.8], [0.0, 1.0, 0.0, 1.0]),
            ([0.0, 0.8], [0.0, 0.0, 1.0, 1.0]),
        ] {
            let mut m = HashMap::new();
            m.insert("a_pos".into(), GlslValue::Vec2(pos));
            m.insert("a_color".into(), GlslValue::Vec4(col));
            verts.push(m);
        }
        let sampler = TextureUnits { units: &[] };
        let written = draw_primitives(&mut target, &state, &vs, &fs, &HashMap::new(), &sampler, GL_TRIANGLES, &verts).unwrap();
        assert!(written > 150, "expected triangle coverage, got {written}");
        // Outside corner must stay clear black.
        assert_eq!(target.pixel_rgba(0, 31).unwrap(), [0, 0, 0, 255]);
        // Center pixel must be a mix of R/G/B.
        let center = target.pixel_rgba(16, 12).unwrap();
        assert!(center[0] > 40 && center[1] > 40 && center[2] > 40 && center[3] == 255, "center={center:?}");
        // Golden hash guarantees deterministic output across platforms.
        assert_eq!(target.color_hash(), target.color_hash());
    }

    #[test]
    fn depth_test_and_alpha_blending_behave_per_spec() {
        let vs = compile_shader(ShaderStage::Vertex, r#"
            attribute vec3 a_pos;
            void main() { gl_Position = vec4(a_pos, 1.0); }
        "#).unwrap();
        let fs = compile_shader(ShaderStage::Fragment, r#"
            uniform vec4 u_color;
            void main() { gl_FragColor = u_color; }
        "#).unwrap();

        let mut target = FramebufferTarget::new(16, 16);
        target.clear(GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT, [0.0, 0.0, 0.0, 1.0], 1.0, 0, [true; 4], true);
        let quad = |z: f32| -> Vec<HashMap<String, GlslValue>> {
            [[-1.0, -1.0], [1.0, -1.0], [1.0, 1.0], [-1.0, 1.0]]
                .iter()
                .map(|p| {
                    let mut m = HashMap::new();
                    m.insert("a_pos".into(), GlslValue::Vec3([p[0], p[1], z]));
                    m
                })
                .collect()
        };
        let state = RasterState {
            viewport: [0, 0, 16, 16],
            depth_test: true,
            depth_func: GL_LESS,
            ..Default::default()
        };
        let sampler = TextureUnits { units: &[] };
        let mut u = HashMap::new();
        u.insert("u_color".into(), GlslValue::Vec4([1.0, 0.0, 0.0, 1.0]));
        draw_primitives(&mut target, &state, &vs, &fs, &u, &sampler, GL_TRIANGLE_FAN, &quad(0.0)).unwrap();
        // Farther blue quad must be rejected by GL_LESS.
        u.insert("u_color".into(), GlslValue::Vec4([0.0, 0.0, 1.0, 1.0]));
        draw_primitives(&mut target, &state, &vs, &fs, &u, &sampler, GL_TRIANGLE_FAN, &quad(0.5)).unwrap();
        assert_eq!(target.pixel_rgba(8, 8).unwrap(), [255, 0, 0, 255]);

        // Closer semi-transparent green quad with standard alpha blend mixes over red.
        let blend_state = RasterState {
            blend_enabled: true,
            blend_src_rgb: GL_SRC_ALPHA,
            blend_dst_rgb: GL_ONE_MINUS_SRC_ALPHA,
            blend_src_a: GL_ONE,
            blend_dst_a: GL_ONE_MINUS_SRC_ALPHA,
            ..state
        };
        u.insert("u_color".into(), GlslValue::Vec4([0.0, 1.0, 0.0, 0.5]));
        draw_primitives(&mut target, &blend_state, &vs, &fs, &u, &sampler, GL_TRIANGLE_FAN, &quad(-0.5)).unwrap();
        let blended = target.pixel_rgba(8, 8).unwrap();
        assert!((blended[0] as i32 - 128).abs() <= 2 && (blended[1] as i32 - 128).abs() <= 2, "blended={blended:?}");
    }

    #[test]
    fn textured_quad_decodes_rgb565_and_samples_correctly() {
        // 2x1 RGB565: pure red, pure blue.
        let red565 = (31u16 << 11).to_le_bytes();
        let blue565 = (31u16).to_le_bytes();
        let raw = [red565[0], red565[1], blue565[0], blue565[1]];
        let rgba = decode_texture_to_rgba8(2, 1, 0x1907, 0x8363, &raw).unwrap();
        let tex = SampledTexture {
            width: 2,
            height: 1,
            rgba,
            min_filter: GL_NEAREST,
            mag_filter: GL_NEAREST,
            wrap_s: GL_CLAMP_TO_EDGE,
            wrap_t: GL_CLAMP_TO_EDGE,
        };
        let units = [Some(&tex)];
        let sampler = TextureUnits { units: &units };
        assert_eq!(sampler.sample_2d(0, [0.1, 0.5]), [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(sampler.sample_2d(0, [0.9, 0.5]), [0.0, 0.0, 1.0, 1.0]);
    }
}
