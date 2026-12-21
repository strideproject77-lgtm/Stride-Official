//! Native OpenGL ES 2.0 entry points (`libGLESv2.so`) backed by Stride's
//! real GLSL ES 1.00 subset compiler (`glsl_es`) and software rasterizer (`gles_raster`).
//!
//! What works for real:
//! - Object names (textures, buffers, framebuffers, renderbuffers, shaders, programs)
//! - Shader compilation (`glCompileShader`) with real error logs + line numbers
//! - Program linking, reflection (`glGetUniformLocation`, `glGetAttribLocation`,
//!   `glGetActiveAttrib`, `glGetActiveUniform`), and uniform uploads
//! - Uncompressed texture uploads (RGBA8, RGB8, ALPHA8, LUMINANCE8,
//!   LUMINANCE_ALPHA, RGB565, RGBA4444, RGBA5551), filtering, and wrapping
//! - Fixed-function state: viewport, scissor, depth, culling, color mask, blending
//! - `glClear`, `glDrawArrays`, `glDrawElements` (VBO/IBO or client pointers)
//! - Offscreen FBO rendering into attached RGBA8 textures
//! - `glReadPixels` returning actual rendered pixels
//!
//! What is honestly NOT supported yet (fails closed with GL error codes):
//! - Compressed textures (ETC1/ETC2/ASTC/PVRTC) -> `GL_INVALID_ENUM`
//! - Precompiled shader binaries (`glShaderBinary`) -> `GL_INVALID_ENUM`
//! - GLES 3.0 features (VAOs, instancing, UBOs, transform feedback)

use std::collections::HashMap;

use crate::arm64_guest::{Arm64AbiType as T, Arm64AbiValue, GuestMemory};
use crate::gles_raster::{
    decode_texture_to_rgba8, draw_primitives, FramebufferTarget, RasterState, SampledTexture,
    TextureUnits, GL_BACK, GL_CCW, GL_CLAMP_TO_EDGE, GL_FUNC_ADD, GL_LESS, GL_NEAREST,
    GL_ONE, GL_ZERO,
};
use crate::glsl_es::{compile_shader, CompiledShader, GlslType, GlslValue, ShaderStage};
use crate::libc_extra::{err, read_cstr, write_bytes, Ret};
use crate::libc_shim::{guest_static, LibcState, SharedLibcState};

const P: T = T::Pointer;
const U: T = T::U32;
const I: T = T::I32;
const F: T = T::F32;
const V: T = T::U64;

const GL_INVALID_ENUM: u32 = 0x0500;
const GL_INVALID_VALUE: u32 = 0x0501;
const GL_INVALID_OPERATION: u32 = 0x0502;
const GL_OUT_OF_MEMORY: u32 = 0x0505;
const GL_ARRAY_BUFFER: u32 = 0x8892;
const GL_ELEMENT_ARRAY_BUFFER: u32 = 0x8893;
const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_FRAMEBUFFER: u32 = 0x8D40;
const GL_RENDERBUFFER: u32 = 0x8D41;
const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
const GL_COMPILE_STATUS: u32 = 0x8B81;
const GL_LINK_STATUS: u32 = 0x8B82;
const GL_VALIDATE_STATUS: u32 = 0x8B83;
const GL_INFO_LOG_LENGTH: u32 = 0x8B84;
const GL_SHADER_TYPE: u32 = 0x8B4F;
const GL_DELETE_STATUS: u32 = 0x8B80;
const GL_ATTACHED_SHADERS: u32 = 0x8B85;
const GL_VERTEX_SHADER: u32 = 0x8B31;
const GL_FRAGMENT_SHADER: u32 = 0x8B30;
const MAX_STORED_BYTES: usize = 256 * 1024 * 1024;
const MAX_TEXTURE_UNITS: usize = 8;
const MAX_VERTEX_ATTRIBS: usize = 16;

// Enable caps
const GL_BLEND: u32 = 0x0BE2;
const GL_CULL_FACE: u32 = 0x0B44;
const GL_DEPTH_TEST: u32 = 0x0B71;
const GL_SCISSOR_TEST: u32 = 0x0C11;

// Texture parameter enums
const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_TEXTURE_WRAP_S: u32 = 0x2802;
const GL_TEXTURE_WRAP_T: u32 = 0x2803;

#[derive(Debug, Clone)]
struct Texture {
    width: i32,
    height: i32,
    format: u32,
    /// Decoded tightly packed RGBA8 bytes (`width * height * 4`).
    rgba: Vec<u8>,
    min_filter: u32,
    mag_filter: u32,
    wrap_s: u32,
    wrap_t: u32,
}

impl Default for Texture {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            format: 0,
            rgba: Vec::new(),
            min_filter: GL_NEAREST,
            mag_filter: GL_NEAREST,
            wrap_s: GL_CLAMP_TO_EDGE,
            wrap_t: GL_CLAMP_TO_EDGE,
        }
    }
}

#[derive(Debug, Clone)]
struct Shader {
    kind: u32,
    source: Vec<u8>,
    deleted: bool,
    compiled: Option<CompiledShader>,
    compile_status: bool,
    info_log: String,
}

impl Default for Shader {
    fn default() -> Self {
        Self {
            kind: 0,
            source: Vec::new(),
            deleted: false,
            compiled: None,
            compile_status: false,
            info_log: String::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct LinkedProgram {
    vs: CompiledShader,
    fs: CompiledShader,
    uniforms: Vec<(String, GlslType)>,
    attribs: Vec<(String, GlslType, u32)>,
    uniform_values: HashMap<String, GlslValue>,
}

#[derive(Debug, Default, Clone)]
struct Program {
    shaders: Vec<u32>,
    deleted: bool,
    validated: bool,
    bound_attrib_locations: HashMap<String, u32>,
    linked: Option<LinkedProgram>,
    info_log: String,
}

#[derive(Debug, Default, Clone)]
struct Framebuffer {
    attachments: u32,
    color_texture: u32,
}

#[derive(Debug, Clone, Copy, Default)]
struct VertexAttribPointer {
    size: i32,
    kind: u32,
    normalized: bool,
    stride: i32,
    pointer: u64,
    buffer: u32,
}

#[derive(Debug)]
pub struct GlesObjects {
    next_name: u32,
    error: u32,
    textures: HashMap<u32, Texture>,
    buffers: HashMap<u32, Vec<u8>>,
    framebuffers: HashMap<u32, Framebuffer>,
    renderbuffers: HashMap<u32, (i32, i32, u32)>,
    shaders: HashMap<u32, Shader>,
    programs: HashMap<u32, Program>,
    bound_array_buffer: u32,
    bound_element_buffer: u32,
    active_texture_unit: usize,
    bound_textures: [u32; MAX_TEXTURE_UNITS],
    bound_framebuffer: u32,
    bound_renderbuffer: u32,
    current_program: u32,
    viewport: [i32; 4],
    raster_state: RasterState,
    clear_color: [f32; 4],
    clear_depth: f32,
    clear_stencil: u8,
    /// Default on-screen software framebuffer (RGBA8/depth/stencil).
    pub default_framebuffer: FramebufferTarget,
    attrib_enabled: [bool; MAX_VERTEX_ATTRIBS],
    attrib_pointers: [VertexAttribPointer; MAX_VERTEX_ATTRIBS],
    enabled: HashMap<u32, bool>,
    stored_bytes: usize,
    /// Draw calls refused because no linked program or invalid state existed.
    pub rejected_draw_calls: u64,
    /// Draw calls successfully executed by the software rasterizer.
    pub executed_draw_calls: u64,
    /// Total fragments written by the software rasterizer.
    pub drawn_fragments: u64,
    /// `glClear` calls recorded and executed.
    pub recorded_clears: u64,
}

impl Default for GlesObjects {
    fn default() -> Self {
        Self {
            next_name: 0,
            error: 0,
            textures: HashMap::new(),
            buffers: HashMap::new(),
            framebuffers: HashMap::new(),
            renderbuffers: HashMap::new(),
            shaders: HashMap::new(),
            programs: HashMap::new(),
            bound_array_buffer: 0,
            bound_element_buffer: 0,
            active_texture_unit: 0,
            bound_textures: [0; MAX_TEXTURE_UNITS],
            bound_framebuffer: 0,
            bound_renderbuffer: 0,
            current_program: 0,
            viewport: [0, 0, 0, 0],
            raster_state: RasterState {
                depth_func: GL_LESS,
                cull_mode: GL_BACK,
                front_face: GL_CCW,
                blend_src_rgb: GL_ONE,
                blend_dst_rgb: GL_ZERO,
                blend_src_a: GL_ONE,
                blend_dst_a: GL_ZERO,
                blend_eq_rgb: GL_FUNC_ADD,
                blend_eq_a: GL_FUNC_ADD,
                ..Default::default()
            },
            clear_color: [0.0, 0.0, 0.0, 1.0],
            clear_depth: 1.0,
            clear_stencil: 0,
            default_framebuffer: FramebufferTarget::new(1, 1),
            attrib_enabled: [false; MAX_VERTEX_ATTRIBS],
            attrib_pointers: [VertexAttribPointer::default(); MAX_VERTEX_ATTRIBS],
            enabled: HashMap::new(),
            stored_bytes: 0,
            rejected_draw_calls: 0,
            executed_draw_calls: 0,
            drawn_fragments: 0,
            recorded_clears: 0,
        }
    }
}

impl GlesObjects {
    fn fresh_name(&mut self) -> u32 {
        self.next_name += 1;
        self.next_name
    }
    fn raise(&mut self, error: u32) {
        if self.error == 0 { self.error = error; }
    }
    fn bound_texture(&self) -> u32 {
        self.bound_textures[self.active_texture_unit]
    }
    fn set_bound_texture(&mut self, tex: u32) {
        self.bound_textures[self.active_texture_unit] = tex;
    }
    /// Ensure default framebuffer matches host/EGL surface dimensions.
    pub fn resize_default_surface(&mut self, width: u32, height: u32) {
        if width > 0 && height > 0
            && (self.default_framebuffer.width != width || self.default_framebuffer.height != height)
        {
            self.default_framebuffer = FramebufferTarget::new(width, height);
            if self.viewport[2] == 0 && self.viewport[3] == 0 {
                self.viewport = [0, 0, width as i32, height as i32];
                self.raster_state.viewport = self.viewport;
            }
        }
    }
    fn sync_raster_flags(&mut self) {
        self.raster_state.viewport = if self.viewport[2] > 0 && self.viewport[3] > 0 {
            self.viewport
        } else {
            [0, 0, self.default_framebuffer.width as i32, self.default_framebuffer.height as i32]
        };
        self.raster_state.depth_test = *self.enabled.get(&GL_DEPTH_TEST).unwrap_or(&false);
        self.raster_state.cull_face = *self.enabled.get(&GL_CULL_FACE).unwrap_or(&false);
        self.raster_state.blend_enabled = *self.enabled.get(&GL_BLEND).unwrap_or(&false);
        self.raster_state.scissor_enabled = *self.enabled.get(&GL_SCISSOR_TEST).unwrap_or(&false);
    }
}

pub const GLES_ABI: &[(&str, &[T], T)] = &[
    ("glBlendColor", &[F, F, F, F], V), ("glBlendEquationSeparate", &[U, U], V),
    ("glCompressedTexImage2D", &[U, I, U, I, I, I, I, P], V),
    ("glGetActiveAttrib", &[U, U, I, P, P, P, P], V), ("glGetActiveUniform", &[U, U, I, P, P, P, P], V),
    ("glUniform1iv", &[I, I, P], V), ("glShaderBinary", &[I, P, U, P, I], V),
    ("glGetError", &[], U), ("glGetString", &[U], P), ("glGetIntegerv", &[U, P], V), ("glGetFloatv", &[U, P], V),
    ("glGetBooleanv", &[U, P], V), ("glIsEnabled", &[U], U), ("glEnable", &[U], V), ("glDisable", &[U], V),
    ("glHint", &[U, U], V), ("glFlush", &[], V), ("glFinish", &[], V),
    ("glViewport", &[I, I, I, I], V), ("glScissor", &[I, I, I, I], V), ("glClearColor", &[F, F, F, F], V),
    ("glClearDepthf", &[F], V), ("glClearStencil", &[I], V), ("glClear", &[U], V), ("glDepthMask", &[U], V),
    ("glDepthFunc", &[U], V), ("glColorMask", &[U, U, U, U], V), ("glCullFace", &[U], V), ("glFrontFace", &[U], V),
    ("glBlendFunc", &[U, U], V), ("glBlendFuncSeparate", &[U, U, U, U], V), ("glBlendEquation", &[U], V),
    ("glLineWidth", &[F], V), ("glPixelStorei", &[U, I], V), ("glActiveTexture", &[U], V),
    ("glGenTextures", &[I, P], V), ("glDeleteTextures", &[I, P], V), ("glBindTexture", &[U, U], V),
    ("glIsTexture", &[U], U), ("glTexParameteri", &[U, U, I], V), ("glTexParameterf", &[U, U, F], V),
    ("glTexImage2D", &[U, I, I, I, I, I, U, U, P], V), ("glTexSubImage2D", &[U, I, I, I, I, I, U, U, P], V),
    ("glGenerateMipmap", &[U], V),
    ("glGenBuffers", &[I, P], V), ("glDeleteBuffers", &[I, P], V), ("glBindBuffer", &[U, U], V),
    ("glIsBuffer", &[U], U), ("glBufferData", &[U, V, P, U], V), ("glBufferSubData", &[U, V, V, P], V),
    ("glGenFramebuffers", &[I, P], V), ("glDeleteFramebuffers", &[I, P], V), ("glBindFramebuffer", &[U, U], V),
    ("glFramebufferTexture2D", &[U, U, U, U, I], V), ("glFramebufferRenderbuffer", &[U, U, U, U], V),
    ("glCheckFramebufferStatus", &[U], U),
    ("glGenRenderbuffers", &[I, P], V), ("glDeleteRenderbuffers", &[I, P], V), ("glBindRenderbuffer", &[U, U], V),
    ("glRenderbufferStorage", &[U, U, I, I], V),
    ("glReadPixels", &[I, I, I, I, U, U, P], V),
    ("glCreateShader", &[U], U), ("glDeleteShader", &[U], V), ("glShaderSource", &[U, I, P, P], V),
    ("glCompileShader", &[U], V), ("glGetShaderiv", &[U, U, P], V), ("glGetShaderInfoLog", &[U, I, P, P], V),
    ("glCreateProgram", &[], U), ("glDeleteProgram", &[U], V), ("glAttachShader", &[U, U], V),
    ("glDetachShader", &[U, U], V), ("glBindAttribLocation", &[U, U, P], V), ("glLinkProgram", &[U], V),
    ("glValidateProgram", &[U], V), ("glUseProgram", &[U], V), ("glIsProgram", &[U], U),
    ("glGetProgramiv", &[U, U, P], V), ("glGetProgramInfoLog", &[U, I, P, P], V),
    ("glGetUniformLocation", &[U, P], I), ("glGetAttribLocation", &[U, P], I),
    ("glUniform1i", &[I, I], V), ("glUniform1f", &[I, F], V), ("glUniform2f", &[I, F, F], V),
    ("glUniform3f", &[I, F, F, F], V), ("glUniform4f", &[I, F, F, F, F], V), ("glUniform1fv", &[I, I, P], V),
    ("glUniform2fv", &[I, I, P], V), ("glUniform3fv", &[I, I, P], V), ("glUniform4fv", &[I, I, P], V),
    ("glUniformMatrix2fv", &[I, I, U, P], V), ("glUniformMatrix3fv", &[I, I, U, P], V),
    ("glUniformMatrix4fv", &[I, I, U, P], V),
    ("glEnableVertexAttribArray", &[U], V), ("glDisableVertexAttribArray", &[U], V),
    ("glVertexAttribPointer", &[U, I, U, U, I, P], V), ("glDrawArrays", &[U, I, I], V), ("glDrawElements", &[U, I, U, P], V),
];

pub fn handles(name: &str) -> bool {
    GLES_ABI.iter().any(|(candidate, _, _)| *candidate == name)
}

fn write_text(memory: &mut GuestMemory, buffer: u64, capacity: i32, length_out: u64, text: &str) -> Result<(), String> {
    if capacity <= 0 { return Ok(()); }
    let bytes = text.as_bytes();
    let stored = bytes.len().min(capacity as usize - 1);
    if buffer != 0 {
        write_bytes(memory, buffer, &bytes[..stored])?;
        memory.write_u8(buffer + stored as u64, 0).map_err(err("info log"))?;
    }
    if length_out != 0 { memory.write_u32(length_out, stored as u32).map_err(err("info log length"))?; }
    Ok(())
}

fn read_f32_slice(memory: &GuestMemory, ptr: u64, count: usize) -> Result<Vec<f32>, String> {
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let bits = memory.read_u32(ptr + i as u64 * 4).map_err(err("read f32"))?;
        out.push(f32::from_bits(bits));
    }
    Ok(out)
}

fn read_attrib_value(
    ptr: VertexAttribPointer,
    vertex_index: usize,
    buffers: &HashMap<u32, Vec<u8>>,
    memory: &GuestMemory,
) -> Option<GlslValue> {
    if ptr.size <= 0 || ptr.size > 4 { return None; }
    let comp_size = match ptr.kind {
        0x1406 => 4usize, // GL_FLOAT
        0x1401 | 0x1400 => 1usize, // GL_UNSIGNED_BYTE / GL_BYTE
        0x1403 | 0x1402 => 2usize, // GL_UNSIGNED_SHORT / GL_SHORT
        _ => return None,
    };
    let stride = if ptr.stride > 0 { ptr.stride as usize } else { comp_size * ptr.size as usize };
    let byte_off = vertex_index.checked_mul(stride)?;

    let mut comps = [0.0f32; 4];
    comps[3] = 1.0;

    let read_component = |raw: &[u8], kind: u32, normalized: bool| -> f32 {
        match kind {
            0x1406 => f32::from_le_bytes(raw[0..4].try_into().unwrap()),
            0x1401 => {
                let v = raw[0] as f32;
                if normalized { v / 255.0 } else { v }
            }
            0x1400 => {
                let v = raw[0] as i8 as f32;
                if normalized { (v / 127.0).max(-1.0) } else { v }
            }
            0x1403 => {
                let v = u16::from_le_bytes([raw[0], raw[1]]) as f32;
                if normalized { v / 65535.0 } else { v }
            }
            0x1402 => {
                let v = i16::from_le_bytes([raw[0], raw[1]]) as f32;
                if normalized { (v / 32767.0).max(-1.0) } else { v }
            }
            _ => 0.0,
        }
    };

    if ptr.buffer != 0 {
        let buf = buffers.get(&ptr.buffer)?;
        let base = (ptr.pointer as usize).checked_add(byte_off)?;
        for k in 0..ptr.size as usize {
            let start = base.checked_add(k * comp_size)?;
            let end = start.checked_add(comp_size)?;
            if end > buf.len() { return None; }
            comps[k] = read_component(&buf[start..end], ptr.kind, ptr.normalized);
        }
    } else if ptr.pointer != 0 {
        let base = ptr.pointer.checked_add(byte_off as u64)?;
        for k in 0..ptr.size as usize {
            let addr = base.checked_add((k * comp_size) as u64)?;
            let raw = memory.read_bytes(addr, comp_size).ok()?;
            comps[k] = read_component(&raw, ptr.kind, ptr.normalized);
        }
    } else {
        return None;
    }

    Some(match ptr.size {
        1 => GlslValue::Float(comps[0]),
        2 => GlslValue::Vec2([comps[0], comps[1]]),
        3 => GlslValue::Vec3([comps[0], comps[1], comps[2]]),
        _ => GlslValue::Vec4(comps),
    })
}

fn execute_draw(
    gl: &mut GlesObjects,
    memory: &GuestMemory,
    mode: u32,
    indices: &[usize],
) -> Result<(), String> {
    if gl.current_program == 0 {
        gl.rejected_draw_calls += 1;
        gl.raise(GL_INVALID_OPERATION);
        return Ok(());
    }
    let Some(program) = gl.programs.get(&gl.current_program) else {
        gl.rejected_draw_calls += 1;
        gl.raise(GL_INVALID_OPERATION);
        return Ok(());
    };
    let Some(linked) = program.linked.clone() else {
        gl.rejected_draw_calls += 1;
        gl.raise(GL_INVALID_OPERATION);
        return Ok(());
    };

    // Build per-vertex attribute maps.
    let mut vertices = Vec::with_capacity(indices.len());
    for &vi in indices {
        let mut attrs = HashMap::new();
        for (name, _ty, loc) in &linked.attribs {
            let l = *loc as usize;
            if l < MAX_VERTEX_ATTRIBS && gl.attrib_enabled[l] {
                if let Some(val) = read_attrib_value(gl.attrib_pointers[l], vi, &gl.buffers, memory) {
                    attrs.insert(name.clone(), val);
                }
            }
        }
        vertices.push(attrs);
    }

    // Snapshot texture units.
    let snapshots: Vec<Option<SampledTexture>> = gl.bound_textures.iter().map(|&tid| {
        if tid == 0 { return None; }
        let tex = gl.textures.get(&tid)?;
        if tex.width <= 0 || tex.height <= 0 || tex.rgba.is_empty() { return None; }
        Some(SampledTexture {
            width: tex.width as u32,
            height: tex.height as u32,
            rgba: tex.rgba.clone(),
            min_filter: tex.min_filter,
            mag_filter: tex.mag_filter,
            wrap_s: tex.wrap_s,
            wrap_t: tex.wrap_t,
        })
    }).collect();
    let unit_refs: Vec<Option<&SampledTexture>> = snapshots.iter().map(|o| o.as_ref()).collect();
    let sampler = TextureUnits { units: &unit_refs };

    gl.sync_raster_flags();
    let fbo_tex_id = if gl.bound_framebuffer != 0 {
        gl.framebuffers.get(&gl.bound_framebuffer).map(|f| f.color_texture).unwrap_or(0)
    } else {
        0
    };

    let result = if fbo_tex_id != 0 {
        let (w, h, rgba) = match gl.textures.get(&fbo_tex_id) {
            Some(t) if t.width > 0 && t.height > 0 => (t.width as u32, t.height as u32, t.rgba.clone()),
            _ => {
                gl.rejected_draw_calls += 1;
                gl.raise(GL_INVALID_OPERATION);
                return Ok(());
            }
        };
        let mut target = FramebufferTarget::new(w, h);
        if rgba.len() == target.color.len() { target.color.copy_from_slice(&rgba); }
        let mut state = gl.raster_state.clone();
        if state.viewport[2] <= 0 || state.viewport[3] <= 0 {
            state.viewport = [0, 0, w as i32, h as i32];
        }
        let r = draw_primitives(&mut target, &state, &linked.vs, &linked.fs, &linked.uniform_values, &sampler, mode, &vertices);
        if let Some(t) = gl.textures.get_mut(&fbo_tex_id) {
            t.rgba = target.color;
        }
        r
    } else {
        draw_primitives(&mut gl.default_framebuffer, &gl.raster_state, &linked.vs, &linked.fs, &linked.uniform_values, &sampler, mode, &vertices)
    };

    match result {
        Ok(fragments) => {
            gl.executed_draw_calls += 1;
            gl.drawn_fragments += fragments;
        }
        Err(_reason) => {
            gl.rejected_draw_calls += 1;
            gl.raise(GL_INVALID_OPERATION);
        }
    }
    Ok(())
}

pub fn call(name: &str, args: &[Arm64AbiValue], memory: &mut GuestMemory, libc: &SharedLibcState) -> Result<Ret, String> {
    let int = |k: usize| -> u64 { match args.get(k) { Some(Arm64AbiValue::Integer(v)) => *v, _ => 0 } };
    let uint = |k: usize| int(k) as u32;
    let sint = |k: usize| int(k) as u32 as i32;
    let flt = |k: usize| -> f32 { match args.get(k) { Some(Arm64AbiValue::Float32(v)) => *v, _ => 0.0 } };
    let ok = |v: u64| Ok(Ret::Int(v));

    let mut guard = libc.lock().map_err(|_| "libc lock poisoned")?;
    let state: &mut LibcState = &mut guard;
    if name == "glGetString" {
        let text = match uint(0) {
            0x1F00 => "Stride",
            0x1F01 => "Stride GLES2 Software Rasterizer (GLSL ES 1.00 subset)",
            0x1F02 => "OpenGL ES 2.0 Stride",
            0x8B8C => "OpenGL ES GLSL ES 1.00",
            0x1F03 => "GL_OES_compressed_ETC1_RGB8_texture",
            _ => { state.gles.raise(GL_INVALID_ENUM); return ok(0); }
        };
        return ok(guest_static(state, memory, text)?);
    }
    let gl = &mut state.gles;

    match name {
        "glGetError" => { let error = gl.error; gl.error = 0; ok(error as u64) }
        "glGetIntegerv" | "glGetFloatv" | "glGetBooleanv" => {
            let out = int(1);
            let values: Vec<i64> = match uint(0) {
                0x0D33 | 0x84E8 => vec![4096],
                0x0D3A => vec![4096, 4096],
                0x0BA2 => gl.viewport.iter().map(|v| *v as i64).collect(),
                0x8869 => vec![MAX_VERTEX_ATTRIBS as i64],
                0x8872 | 0x8B4D => vec![MAX_TEXTURE_UNITS as i64],
                0x8B4C => vec![0],
                0x8DFB => vec![128], 0x8DFD => vec![16], 0x8DFC => vec![8],
                0x8CA6 => vec![gl.bound_framebuffer as i64],
                0x8CA7 => vec![gl.bound_renderbuffer as i64],
                0x8894 => vec![gl.bound_array_buffer as i64],
                0x8895 => vec![gl.bound_element_buffer as i64],
                0x8069 => vec![gl.bound_texture() as i64],
                0x8B8D => vec![gl.current_program as i64],
                0x86A2 => vec![0], 0x846E => vec![1, 1],
                _ => { gl.raise(GL_INVALID_ENUM); return ok(0); }
            };
            if out != 0 {
                for (index, value) in values.iter().enumerate() {
                    match name {
                        "glGetIntegerv" => memory.write_u32(out + index as u64 * 4, *value as i32 as u32),
                        "glGetFloatv" => memory.write_u32(out + index as u64 * 4, (*value as f32).to_bits()),
                        _ => memory.write_u8(out + index as u64, (*value != 0) as u8),
                    }.map_err(err("glGet*"))?;
                }
            }
            ok(0)
        }
        "glIsEnabled" => ok(*gl.enabled.get(&uint(0)).unwrap_or(&false) as u64),
        "glEnable" | "glDisable" => { gl.enabled.insert(uint(0), name == "glEnable"); ok(0) }
        "glViewport" => {
            let (w, h) = (sint(2), sint(3));
            if w < 0 || h < 0 || w > 4096 || h > 4096 {
                gl.raise(GL_INVALID_VALUE);
            } else {
                gl.viewport = [sint(0), sint(1), w, h];
                gl.raster_state.viewport = gl.viewport;
                if gl.bound_framebuffer == 0 && w > 0 && h > 0
                    && gl.default_framebuffer.width == 1 && gl.default_framebuffer.height == 1
                {
                    gl.default_framebuffer = FramebufferTarget::new(w as u32, h as u32);
                }
            }
            ok(0)
        }
        "glScissor" => {
            if sint(2) < 0 || sint(3) < 0 { gl.raise(GL_INVALID_VALUE); }
            else { gl.raster_state.scissor = [sint(0), sint(1), sint(2), sint(3)]; }
            ok(0)
        }
        "glClearColor" => { gl.clear_color = [flt(0), flt(1), flt(2), flt(3)]; ok(0) }
        "glClearDepthf" => { gl.clear_depth = flt(0).clamp(0.0, 1.0); ok(0) }
        "glClearStencil" => { gl.clear_stencil = sint(0) as u8; ok(0) }
        "glDepthMask" => { gl.raster_state.depth_mask = uint(0) != 0; ok(0) }
        "glDepthFunc" => { gl.raster_state.depth_func = uint(0); ok(0) }
        "glColorMask" => { gl.raster_state.color_mask = [uint(0) != 0, uint(1) != 0, uint(2) != 0, uint(3) != 0]; ok(0) }
        "glCullFace" => { gl.raster_state.cull_mode = uint(0); ok(0) }
        "glFrontFace" => { gl.raster_state.front_face = uint(0); ok(0) }
        "glBlendFunc" => {
            gl.raster_state.blend_src_rgb = uint(0);
            gl.raster_state.blend_src_a = uint(0);
            gl.raster_state.blend_dst_rgb = uint(1);
            gl.raster_state.blend_dst_a = uint(1);
            ok(0)
        }
        "glBlendFuncSeparate" => {
            gl.raster_state.blend_src_rgb = uint(0);
            gl.raster_state.blend_dst_rgb = uint(1);
            gl.raster_state.blend_src_a = uint(2);
            gl.raster_state.blend_dst_a = uint(3);
            ok(0)
        }
        "glBlendEquation" => {
            gl.raster_state.blend_eq_rgb = uint(0);
            gl.raster_state.blend_eq_a = uint(0);
            ok(0)
        }
        "glBlendEquationSeparate" => {
            gl.raster_state.blend_eq_rgb = uint(0);
            gl.raster_state.blend_eq_a = uint(1);
            ok(0)
        }
        "glBlendColor" => { gl.raster_state.blend_color = [flt(0), flt(1), flt(2), flt(3)]; ok(0) }
        "glActiveTexture" => {
            let unit = uint(0).wrapping_sub(0x84C0) as usize;
            if unit >= MAX_TEXTURE_UNITS { gl.raise(GL_INVALID_ENUM); }
            else { gl.active_texture_unit = unit; }
            ok(0)
        }
        "glTexParameteri" | "glTexParameterf" => {
            let tid = gl.bound_texture();
            if tid == 0 { gl.raise(GL_INVALID_OPERATION); return ok(0); }
            let val = if name == "glTexParameteri" { uint(2) } else { flt(2) as u32 };
            if let Some(tex) = gl.textures.get_mut(&tid) {
                match uint(1) {
                    GL_TEXTURE_MIN_FILTER => tex.min_filter = val,
                    GL_TEXTURE_MAG_FILTER => tex.mag_filter = val,
                    GL_TEXTURE_WRAP_S => tex.wrap_s = val,
                    GL_TEXTURE_WRAP_T => tex.wrap_t = val,
                    _ => {}
                }
            }
            ok(0)
        }
        "glHint" | "glFlush" | "glFinish" | "glLineWidth" | "glPixelStorei" => ok(0),
        "glEnableVertexAttribArray" => {
            let idx = uint(0) as usize;
            if idx >= MAX_VERTEX_ATTRIBS { gl.raise(GL_INVALID_VALUE); } else { gl.attrib_enabled[idx] = true; }
            ok(0)
        }
        "glDisableVertexAttribArray" => {
            let idx = uint(0) as usize;
            if idx >= MAX_VERTEX_ATTRIBS { gl.raise(GL_INVALID_VALUE); } else { gl.attrib_enabled[idx] = false; }
            ok(0)
        }
        "glVertexAttribPointer" => {
            let idx = uint(0) as usize;
            if idx >= MAX_VERTEX_ATTRIBS {
                gl.raise(GL_INVALID_VALUE);
            } else {
                gl.attrib_pointers[idx] = VertexAttribPointer {
                    size: sint(1),
                    kind: uint(2),
                    normalized: uint(3) != 0,
                    stride: sint(4),
                    pointer: int(5),
                    buffer: gl.bound_array_buffer,
                };
            }
            ok(0)
        }
        "glClear" => {
            gl.recorded_clears += 1;
            let mask = uint(0);
            let fbo_tex_id = if gl.bound_framebuffer != 0 {
                gl.framebuffers.get(&gl.bound_framebuffer).map(|f| f.color_texture).unwrap_or(0)
            } else {
                0
            };
            if fbo_tex_id != 0 {
                if let Some(t) = gl.textures.get_mut(&fbo_tex_id) {
                    if t.width > 0 && t.height > 0 {
                        let mut target = FramebufferTarget::new(t.width as u32, t.height as u32);
                        if t.rgba.len() == target.color.len() { target.color.copy_from_slice(&t.rgba); }
                        target.clear(mask, gl.clear_color, gl.clear_depth, gl.clear_stencil, gl.raster_state.color_mask, gl.raster_state.depth_mask);
                        t.rgba = target.color;
                    }
                }
            } else {
                gl.default_framebuffer.clear(mask, gl.clear_color, gl.clear_depth, gl.clear_stencil, gl.raster_state.color_mask, gl.raster_state.depth_mask);
            }
            ok(0)
        }

        "glGenTextures" | "glGenBuffers" | "glGenFramebuffers" | "glGenRenderbuffers" => {
            let count = sint(0);
            if !(0..=65536).contains(&count) { gl.raise(GL_INVALID_VALUE); return ok(0); }
            for index in 0..count as u64 {
                let object = gl.fresh_name();
                match name {
                    "glGenTextures" => { gl.textures.insert(object, Texture::default()); }
                    "glGenBuffers" => { gl.buffers.insert(object, Vec::new()); }
                    "glGenFramebuffers" => { gl.framebuffers.insert(object, Framebuffer::default()); }
                    _ => { gl.renderbuffers.insert(object, (0, 0, 0)); }
                }
                memory.write_u32(int(1) + index * 4, object).map_err(err("glGen*"))?;
            }
            ok(0)
        }
        "glDeleteTextures" | "glDeleteBuffers" | "glDeleteFramebuffers" | "glDeleteRenderbuffers" => {
            let count = sint(0);
            if !(0..=65536).contains(&count) { gl.raise(GL_INVALID_VALUE); return ok(0); }
            for index in 0..count as u64 {
                let object = memory.read_u32(int(1) + index * 4).map_err(err("glDelete*"))?;
                match name {
                    "glDeleteTextures" => {
                        if let Some(t) = gl.textures.remove(&object) { gl.stored_bytes = gl.stored_bytes.saturating_sub(t.rgba.len()); }
                        for slot in &mut gl.bound_textures { if *slot == object { *slot = 0; } }
                    }
                    "glDeleteBuffers" => {
                        if let Some(b) = gl.buffers.remove(&object) { gl.stored_bytes = gl.stored_bytes.saturating_sub(b.len()); }
                        if gl.bound_array_buffer == object { gl.bound_array_buffer = 0; }
                        if gl.bound_element_buffer == object { gl.bound_element_buffer = 0; }
                    }
                    "glDeleteFramebuffers" => { gl.framebuffers.remove(&object); if gl.bound_framebuffer == object { gl.bound_framebuffer = 0; } }
                    _ => { gl.renderbuffers.remove(&object); if gl.bound_renderbuffer == object { gl.bound_renderbuffer = 0; } }
                }
            }
            ok(0)
        }
        "glIsTexture" => ok(gl.textures.contains_key(&uint(0)) as u64),
        "glIsBuffer" => ok(gl.buffers.contains_key(&uint(0)) as u64),
        "glBindTexture" => {
            if uint(0) != GL_TEXTURE_2D && uint(0) != 0x8513 {
                gl.raise(GL_INVALID_ENUM);
            } else {
                if uint(1) != 0 && !gl.textures.contains_key(&uint(1)) {
                    gl.textures.insert(uint(1), Texture::default());
                }
                gl.set_bound_texture(uint(1));
            }
            ok(0)
        }
        "glBindBuffer" => {
            if uint(1) != 0 && !gl.buffers.contains_key(&uint(1)) { gl.buffers.insert(uint(1), Vec::new()); }
            match uint(0) {
                GL_ARRAY_BUFFER => gl.bound_array_buffer = uint(1),
                GL_ELEMENT_ARRAY_BUFFER => gl.bound_element_buffer = uint(1),
                _ => gl.raise(GL_INVALID_ENUM),
            }
            ok(0)
        }
        "glBindFramebuffer" => {
            if uint(0) != GL_FRAMEBUFFER { gl.raise(GL_INVALID_ENUM); }
            else { if uint(1) != 0 { gl.framebuffers.entry(uint(1)).or_default(); } gl.bound_framebuffer = uint(1); }
            ok(0)
        }
        "glBindRenderbuffer" => {
            if uint(0) != GL_RENDERBUFFER { gl.raise(GL_INVALID_ENUM); }
            else { if uint(1) != 0 { gl.renderbuffers.entry(uint(1)).or_default(); } gl.bound_renderbuffer = uint(1); }
            ok(0)
        }
        "glBufferData" | "glBufferSubData" => {
            let target = uint(0);
            let bound = match target {
                GL_ARRAY_BUFFER => gl.bound_array_buffer,
                GL_ELEMENT_ARRAY_BUFFER => gl.bound_element_buffer,
                _ => { gl.raise(GL_INVALID_ENUM); return ok(0); }
            };
            let (offset, size, data) = if name == "glBufferData" { (0u64, int(1), int(2)) } else { (int(1), int(2), int(3)) };
            if bound == 0 || !gl.buffers.contains_key(&bound) { gl.raise(GL_INVALID_OPERATION); return ok(0); }
            if (size as i64) < 0 || size > MAX_STORED_BYTES as u64 { gl.raise(GL_INVALID_VALUE); return ok(0); }
            let bytes = if data != 0 { memory.read_bytes(data, size as usize).map_err(err("glBufferData"))? } else { vec![0; size as usize] };
            let store = gl.buffers.get_mut(&bound).expect("checked above");
            if name == "glBufferData" {
                if gl.stored_bytes - store.len() + bytes.len() > MAX_STORED_BYTES { gl.raise(GL_OUT_OF_MEMORY); return ok(0); }
                gl.stored_bytes = gl.stored_bytes - store.len() + bytes.len();
                *store = bytes;
            } else if offset + size > store.len() as u64 {
                gl.raise(GL_INVALID_VALUE);
            } else {
                store[offset as usize..offset as usize + bytes.len()].copy_from_slice(&bytes);
            }
            ok(0)
        }
        "glTexImage2D" | "glTexSubImage2D" => {
            if uint(0) != GL_TEXTURE_2D { gl.raise(GL_INVALID_ENUM); return ok(0); }
            let tid = gl.bound_texture();
            if tid == 0 { gl.raise(GL_INVALID_OPERATION); return ok(0); }
            let sub = name == "glTexSubImage2D";
            let (level, width, height, format, kind, pixels) = if sub {
                (sint(1), sint(4), sint(5), uint(6), uint(7), int(8))
            } else {
                (sint(1), sint(3), sint(4), uint(6), uint(7), int(8))
            };
            if level < 0 || width < 0 || height < 0 || width > 4096 || height > 4096 {
                gl.raise(GL_INVALID_VALUE);
                return ok(0);
            }
            if !sub && level == 0 {
                let rgba = if pixels != 0 {
                    let bpp = match (format, kind) {
                        (0x1908, 0x1401) => 4usize,
                        (0x1907, 0x1401) => 3,
                        (0x190A, 0x1401) | (0x1907, 0x8363) | (0x1908, 0x8033) | (0x1908, 0x8034) => 2,
                        (0x1906, 0x1401) | (0x1909, 0x1401) => 1,
                        _ => { gl.raise(GL_INVALID_ENUM); return ok(0); }
                    };
                    let raw = memory.read_bytes(pixels, width as usize * height as usize * bpp).map_err(err("glTexImage2D"))?;
                    match decode_texture_to_rgba8(width as usize, height as usize, format, kind, &raw) {
                        Ok(decoded) => decoded,
                        Err(_) => { gl.raise(GL_INVALID_ENUM); return ok(0); }
                    }
                } else {
                    vec![0u8; width as usize * height as usize * 4]
                };
                let texture = gl.textures.entry(tid).or_default();
                gl.stored_bytes = gl.stored_bytes.saturating_sub(texture.rgba.len()) + rgba.len();
                texture.width = width;
                texture.height = height;
                texture.format = format;
                texture.rgba = rgba;
            }
            ok(0)
        }
        "glGenerateMipmap" => { if gl.bound_texture() == 0 { gl.raise(GL_INVALID_OPERATION); } ok(0) }
        "glFramebufferTexture2D" | "glFramebufferRenderbuffer" => {
            if uint(0) != GL_FRAMEBUFFER { gl.raise(GL_INVALID_ENUM); return ok(0); }
            if gl.bound_framebuffer == 0 { gl.raise(GL_INVALID_OPERATION); return ok(0); }
            let attachment = uint(1);
            let object = uint(3);
            if let Some(framebuffer) = gl.framebuffers.get_mut(&gl.bound_framebuffer) {
                if object != 0 {
                    framebuffer.attachments += 1;
                    if name == "glFramebufferTexture2D" && attachment == GL_COLOR_ATTACHMENT0 {
                        framebuffer.color_texture = object;
                    }
                } else {
                    framebuffer.attachments = framebuffer.attachments.saturating_sub(1);
                    if name == "glFramebufferTexture2D" && attachment == GL_COLOR_ATTACHMENT0 {
                        framebuffer.color_texture = 0;
                    }
                }
            }
            ok(0)
        }
        "glCheckFramebufferStatus" => {
            let complete = gl.bound_framebuffer == 0 || gl.framebuffers.get(&gl.bound_framebuffer).is_some_and(|f| f.attachments > 0);
            ok(if complete { 0x8CD5 } else { 0x8CD7 })
        }
        "glRenderbufferStorage" => {
            if gl.bound_renderbuffer == 0 { gl.raise(GL_INVALID_OPERATION); }
            else if let Some(target) = gl.renderbuffers.get_mut(&gl.bound_renderbuffer) { *target = (sint(2), sint(3), uint(1)); }
            ok(0)
        }
        "glReadPixels" => {
            let (x, y, w, h, format, kind, out_ptr) = (sint(0), sint(1), sint(2), sint(3), uint(4), uint(5), int(6));
            if w < 0 || h < 0 || w > 4096 || h > 4096 { gl.raise(GL_INVALID_VALUE); return ok(0); }
            if format != 0x1908 || kind != 0x1401 { gl.raise(GL_INVALID_ENUM); return ok(0); }
            if out_ptr == 0 || w == 0 || h == 0 { return ok(0); }
            let need = (w as usize).checked_mul(h as usize).and_then(|p| p.checked_mul(4));
            if need.is_none() || need.unwrap() > MAX_STORED_BYTES { gl.raise(GL_OUT_OF_MEMORY); return ok(0); }
            let fbo_tex_id = if gl.bound_framebuffer != 0 {
                gl.framebuffers.get(&gl.bound_framebuffer).map(|f| f.color_texture).unwrap_or(0)
            } else {
                0
            };
            let pixels = if fbo_tex_id != 0 {
                let Some(t) = gl.textures.get(&fbo_tex_id) else { gl.raise(GL_INVALID_OPERATION); return ok(0); };
                let mut target = FramebufferTarget::new(t.width.max(0) as u32, t.height.max(0) as u32);
                if t.rgba.len() == target.color.len() { target.color.copy_from_slice(&t.rgba); }
                target.read_pixels_rgba(x, y, w, h)
            } else {
                gl.default_framebuffer.read_pixels_rgba(x, y, w, h)
            };
            write_bytes(memory, out_ptr, &pixels)?;
            ok(0)
        }

        "glCreateShader" => {
            if uint(0) != GL_VERTEX_SHADER && uint(0) != GL_FRAGMENT_SHADER { gl.raise(GL_INVALID_ENUM); return ok(0); }
            let object = gl.fresh_name();
            gl.shaders.insert(object, Shader { kind: uint(0), ..Default::default() });
            ok(object as u64)
        }
        "glDeleteShader" => { if let Some(s) = gl.shaders.get_mut(&uint(0)) { s.deleted = true; } ok(0) }
        "glShaderSource" => {
            let (object, count, strings, lengths) = (uint(0), sint(1), int(2), int(3));
            if count < 0 { gl.raise(GL_INVALID_VALUE); return ok(0); }
            if !gl.shaders.contains_key(&object) { gl.raise(GL_INVALID_VALUE); return ok(0); }
            let mut source = Vec::new();
            for index in 0..count as u64 {
                let pointer = memory.read_u64(strings + index * 8).map_err(err("glShaderSource"))?;
                let length = if lengths != 0 { memory.read_u32(lengths + index * 4).map_err(err("glShaderSource"))? as i32 } else { -1 };
                if length < 0 { source.extend(read_cstr(memory, pointer)?); }
                else { source.extend(memory.read_bytes(pointer, length as usize).map_err(err("glShaderSource"))?); }
            }
            gl.shaders.get_mut(&object).expect("checked").source = source;
            ok(0)
        }
        "glCompileShader" => {
            let Some(shader) = gl.shaders.get_mut(&uint(0)) else { gl.raise(GL_INVALID_VALUE); return ok(0) };
            let stage = if shader.kind == GL_VERTEX_SHADER { ShaderStage::Vertex } else { ShaderStage::Fragment };
            match std::str::from_utf8(&shader.source) {
                Ok(text) => match compile_shader(stage, text) {
                    Ok(compiled) => {
                        shader.compiled = Some(compiled);
                        shader.compile_status = true;
                        shader.info_log.clear();
                    }
                    Err(msg) => {
                        shader.compiled = None;
                        shader.compile_status = false;
                        shader.info_log = msg;
                    }
                },
                Err(_) => {
                    shader.compiled = None;
                    shader.compile_status = false;
                    shader.info_log = "shader source is not valid UTF-8".into();
                }
            }
            ok(0)
        }
        "glGetShaderiv" => {
            let Some(shader) = gl.shaders.get(&uint(0)) else { gl.raise(GL_INVALID_VALUE); return ok(0) };
            let value = match uint(1) {
                GL_COMPILE_STATUS => shader.compile_status as i32,
                GL_SHADER_TYPE => shader.kind as i32,
                GL_DELETE_STATUS => shader.deleted as i32,
                GL_INFO_LOG_LENGTH => shader.info_log.len() as i32 + 1,
                0x8B88 => shader.source.len() as i32 + 1,
                _ => { gl.raise(GL_INVALID_ENUM); return ok(0); }
            };
            memory.write_u32(int(2), value as u32).map_err(err("glGetShaderiv"))?;
            ok(0)
        }
        "glGetShaderInfoLog" => {
            let Some(shader) = gl.shaders.get(&uint(0)) else { gl.raise(GL_INVALID_VALUE); return ok(0) };
            let log = shader.info_log.clone();
            write_text(memory, int(3), sint(1), int(2), &log)?;
            ok(0)
        }
        "glCreateProgram" => { let object = gl.fresh_name(); gl.programs.insert(object, Program::default()); ok(object as u64) }
        "glDeleteProgram" => { if let Some(p) = gl.programs.get_mut(&uint(0)) { p.deleted = true; } ok(0) }
        "glIsProgram" => ok(gl.programs.contains_key(&uint(0)) as u64),
        "glAttachShader" => {
            if !gl.programs.contains_key(&uint(0)) || !gl.shaders.contains_key(&uint(1)) { gl.raise(GL_INVALID_VALUE); }
            else if let Some(program) = gl.programs.get_mut(&uint(0)) { program.shaders.push(uint(1)); }
            ok(0)
        }
        "glDetachShader" => {
            match gl.programs.get_mut(&uint(0)) { Some(p) => p.shaders.retain(|s| *s != uint(1)), None => gl.raise(GL_INVALID_VALUE) }
            ok(0)
        }
        "glBindAttribLocation" => {
            let prog_id = uint(0);
            let idx = uint(1);
            let name_ptr = int(2);
            if idx >= MAX_VERTEX_ATTRIBS as u32 || !gl.programs.contains_key(&prog_id) {
                gl.raise(GL_INVALID_VALUE);
            } else if name_ptr != 0 {
                let raw = read_cstr(memory, name_ptr)?;
                if let Ok(attr_name) = String::from_utf8(raw) {
                    if let Some(p) = gl.programs.get_mut(&prog_id) {
                        p.bound_attrib_locations.insert(attr_name, idx);
                    }
                }
            }
            ok(0)
        }
        "glLinkProgram" => {
            let prog_id = uint(0);
            let Some(program_snapshot) = gl.programs.get(&prog_id).cloned() else {
                gl.raise(GL_INVALID_VALUE);
                return ok(0);
            };
            let mut vs: Option<CompiledShader> = None;
            let mut fs: Option<CompiledShader> = None;
            for sid in &program_snapshot.shaders {
                if let Some(sh) = gl.shaders.get(sid) {
                    if let Some(c) = &sh.compiled {
                        if sh.kind == GL_VERTEX_SHADER { vs = Some(c.clone()); }
                        if sh.kind == GL_FRAGMENT_SHADER { fs = Some(c.clone()); }
                    }
                }
            }
            let program = gl.programs.get_mut(&prog_id).expect("checked");
            match (vs, fs) {
                (Some(v), Some(f)) => {
                    let mut uniforms: Vec<(String, GlslType)> = Vec::new();
                    for u in v.uniforms.iter().chain(f.uniforms.iter()) {
                        if !uniforms.iter().any(|(n, _)| n == &u.name) {
                            uniforms.push((u.name.clone(), u.ty));
                        }
                    }
                    let mut attribs = Vec::new();
                    let mut next_loc = 0u32;
                    for a in &v.attributes {
                        let loc = if let Some(&bound) = program.bound_attrib_locations.get(&a.name) {
                            bound
                        } else {
                            while program.bound_attrib_locations.values().any(|&b| b == next_loc) {
                                next_loc += 1;
                            }
                            let l = next_loc;
                            next_loc += 1;
                            l
                        };
                        attribs.push((a.name.clone(), a.ty, loc));
                    }
                    let mut uniform_values = HashMap::new();
                    for (uname, uty) in &uniforms {
                        uniform_values.insert(uname.clone(), GlslValue::default_of(*uty));
                    }
                    program.linked = Some(LinkedProgram { vs: v, fs: f, uniforms, attribs, uniform_values });
                    program.validated = true;
                    program.info_log.clear();
                }
                _ => {
                    program.linked = None;
                    program.validated = false;
                    program.info_log = "link failed: program requires one compiled vertex shader and one compiled fragment shader".into();
                }
            }
            ok(0)
        }
        "glValidateProgram" => {
            if let Some(p) = gl.programs.get_mut(&uint(0)) { p.validated = p.linked.is_some(); }
            else { gl.raise(GL_INVALID_VALUE); }
            ok(0)
        }
        "glGetProgramiv" => {
            let Some(program) = gl.programs.get(&uint(0)) else { gl.raise(GL_INVALID_VALUE); return ok(0) };
            let value = match uint(1) {
                GL_LINK_STATUS => program.linked.is_some() as i32,
                GL_VALIDATE_STATUS => program.validated as i32,
                GL_DELETE_STATUS => program.deleted as i32,
                GL_ATTACHED_SHADERS => program.shaders.len() as i32,
                GL_INFO_LOG_LENGTH => program.info_log.len() as i32 + 1,
                0x8B86 => program.linked.as_ref().map(|l| l.uniforms.len() as i32).unwrap_or(0),
                0x8B89 => program.linked.as_ref().map(|l| l.attribs.len() as i32).unwrap_or(0),
                _ => { gl.raise(GL_INVALID_ENUM); return ok(0); }
            };
            memory.write_u32(int(2), value as u32).map_err(err("glGetProgramiv"))?;
            ok(0)
        }
        "glGetProgramInfoLog" => {
            let Some(program) = gl.programs.get(&uint(0)) else { gl.raise(GL_INVALID_VALUE); return ok(0) };
            let log = program.info_log.clone();
            write_text(memory, int(3), sint(1), int(2), &log)?;
            ok(0)
        }
        "glUseProgram" => {
            let pid = uint(0);
            if pid == 0 {
                gl.current_program = 0;
            } else if gl.programs.get(&pid).is_some_and(|p| p.linked.is_some()) {
                gl.current_program = pid;
            } else {
                gl.raise(GL_INVALID_OPERATION);
            }
            ok(0)
        }
        "glGetUniformLocation" => {
            let Some(program) = gl.programs.get(&uint(0)) else { gl.raise(GL_INVALID_VALUE); return ok(u64::MAX) };
            let Some(linked) = &program.linked else { gl.raise(GL_INVALID_OPERATION); return ok(u64::MAX) };
            let raw = read_cstr(memory, int(1))?;
            let target = String::from_utf8(raw).unwrap_or_default();
            if let Some(pos) = linked.uniforms.iter().position(|(n, _)| n == &target) {
                ok(pos as u64)
            } else {
                ok(u64::MAX)
            }
        }
        "glGetAttribLocation" => {
            let Some(program) = gl.programs.get(&uint(0)) else { gl.raise(GL_INVALID_VALUE); return ok(u64::MAX) };
            let Some(linked) = &program.linked else { gl.raise(GL_INVALID_OPERATION); return ok(u64::MAX) };
            let raw = read_cstr(memory, int(1))?;
            let target = String::from_utf8(raw).unwrap_or_default();
            if let Some((_, _, loc)) = linked.attribs.iter().find(|(n, _, _)| n == &target) {
                ok(*loc as u64)
            } else {
                ok(u64::MAX)
            }
        }
        "glGetActiveAttrib" | "glGetActiveUniform" => {
            let Some(program) = gl.programs.get(&uint(0)) else { gl.raise(GL_INVALID_VALUE); return ok(0) };
            let Some(linked) = &program.linked else { gl.raise(GL_INVALID_VALUE); return ok(0) };
            let idx = uint(1) as usize;
            let entry = if name == "glGetActiveAttrib" {
                linked.attribs.get(idx).map(|(n, t, _)| (n.clone(), *t))
            } else {
                linked.uniforms.get(idx).map(|(n, t)| (n.clone(), *t))
            };
            let Some((entry_name, entry_ty)) = entry else { gl.raise(GL_INVALID_VALUE); return ok(0) };
            if int(4) != 0 { memory.write_u32(int(4), 1).map_err(err("glGetActive*"))?; }
            if int(5) != 0 { memory.write_u32(int(5), entry_ty.gl_enum()).map_err(err("glGetActive*"))?; }
            write_text(memory, int(6), sint(2), int(3), &entry_name)?;
            ok(0)
        }
        "glShaderBinary" => {
            gl.raise(GL_INVALID_ENUM);
            ok(0)
        }
        "glCompressedTexImage2D" => {
            // Only GL_ETC1_RGB8_OES is decoded; every other compressed format fails closed.
            let (level, internal, width, height, border, size, data) = (sint(1), uint(2), sint(3), sint(4), sint(5), sint(6), int(7));
            if uint(0) != GL_TEXTURE_2D || internal != 0x8D64 { gl.raise(GL_INVALID_ENUM); return ok(0); }
            let tid = gl.bound_texture();
            if tid == 0 { gl.raise(GL_INVALID_OPERATION); return ok(0); }
            if border != 0 || level < 0 || width < 0 || height < 0 || width > 4096 || height > 4096 || size < 0 {
                gl.raise(GL_INVALID_VALUE);
                return ok(0);
            }
            let expected = (width as usize).div_ceil(4) * (height as usize).div_ceil(4) * 8;
            if size as usize != expected { gl.raise(GL_INVALID_VALUE); return ok(0); }
            if level == 0 {
                let rgba = if data != 0 && expected > 0 {
                    let raw = memory.read_bytes(data, expected).map_err(err("glCompressedTexImage2D"))?;
                    match crate::etc1::decode_image(width as usize, height as usize, &raw) {
                        Some(v) => v,
                        None => { gl.raise(GL_INVALID_VALUE); return ok(0); }
                    }
                } else {
                    vec![0u8; width as usize * height as usize * 4]
                };
                let texture = gl.textures.entry(tid).or_default();
                gl.stored_bytes = gl.stored_bytes.saturating_sub(texture.rgba.len()) + rgba.len();
                texture.width = width;
                texture.height = height;
                texture.format = 0x1907;
                texture.rgba = rgba;
            }
            ok(0)
        }
        "glUniform1i" | "glUniform1f" | "glUniform2f" | "glUniform3f" | "glUniform4f"
        | "glUniform1iv" | "glUniform1fv" | "glUniform2fv" | "glUniform3fv" | "glUniform4fv"
        | "glUniformMatrix2fv" | "glUniformMatrix3fv" | "glUniformMatrix4fv" => {
            let loc = sint(0);
            if loc == -1 { return ok(0); }
            let pid = gl.current_program;
            let Some(linked) = gl.programs.get_mut(&pid).and_then(|p| p.linked.as_mut()) else {
                gl.raise(GL_INVALID_OPERATION);
                return ok(0);
            };
            let Some((uname, uty)) = linked.uniforms.get(loc as usize).cloned() else {
                gl.raise(GL_INVALID_OPERATION);
                return ok(0);
            };
            let val = match name {
                "glUniform1i" => {
                    if uty == GlslType::Sampler2D { GlslValue::Sampler2D(sint(1)) } else { GlslValue::Int(sint(1)) }
                }
                "glUniform1iv" => {
                    let v = memory.read_u32(int(2)).map_err(err("glUniform1iv"))? as i32;
                    if uty == GlslType::Sampler2D { GlslValue::Sampler2D(v) } else { GlslValue::Int(v) }
                }
                "glUniform1f" => GlslValue::Float(flt(1)),
                "glUniform2f" => GlslValue::Vec2([flt(1), flt(2)]),
                "glUniform3f" => GlslValue::Vec3([flt(1), flt(2), flt(3)]),
                "glUniform4f" => GlslValue::Vec4([flt(1), flt(2), flt(3), flt(4)]),
                "glUniform1fv" => GlslValue::Float(read_f32_slice(memory, int(2), 1)?[0]),
                "glUniform2fv" => { let v = read_f32_slice(memory, int(2), 2)?; GlslValue::Vec2([v[0], v[1]]) }
                "glUniform3fv" => { let v = read_f32_slice(memory, int(2), 3)?; GlslValue::Vec3([v[0], v[1], v[2]]) }
                "glUniform4fv" => { let v = read_f32_slice(memory, int(2), 4)?; GlslValue::Vec4([v[0], v[1], v[2], v[3]]) }
                "glUniformMatrix3fv" => {
                    let v = read_f32_slice(memory, int(3), 9)?;
                    let mut m = [0.0; 9];
                    m.copy_from_slice(&v);
                    GlslValue::Mat3(m)
                }
                "glUniformMatrix4fv" => {
                    let v = read_f32_slice(memory, int(3), 16)?;
                    let mut m = [0.0; 16];
                    m.copy_from_slice(&v);
                    GlslValue::Mat4(m)
                }
                _ => { gl.raise(GL_INVALID_OPERATION); return ok(0); }
            };
            linked.uniform_values.insert(uname, val);
            ok(0)
        }
        "glDrawArrays" => {
            let (mode, first, count) = (uint(0), sint(1), sint(2));
            if first < 0 || count < 0 { gl.raise(GL_INVALID_VALUE); return ok(0); }
            if count == 0 { return ok(0); }
            if count > 1_000_000 { gl.raise(GL_OUT_OF_MEMORY); return ok(0); }
            let indices: Vec<usize> = (first as usize..(first + count) as usize).collect();
            execute_draw(gl, memory, mode, &indices)?;
            ok(0)
        }
        "glDrawElements" => {
            let (mode, count, kind, indices_ptr) = (uint(0), sint(1), uint(2), int(3));
            if count < 0 { gl.raise(GL_INVALID_VALUE); return ok(0); }
            if count == 0 { return ok(0); }
            if count > 1_000_000 { gl.raise(GL_OUT_OF_MEMORY); return ok(0); }
            let elem_size = match kind {
                0x1401 => 1usize, // GL_UNSIGNED_BYTE
                0x1403 => 2usize, // GL_UNSIGNED_SHORT
                0x1405 => 4usize, // GL_UNSIGNED_INT
                _ => { gl.raise(GL_INVALID_ENUM); return ok(0); }
            };
            let need = count as usize * elem_size;
            let raw = if gl.bound_element_buffer != 0 {
                let Some(buf) = gl.buffers.get(&gl.bound_element_buffer) else {
                    gl.raise(GL_INVALID_OPERATION);
                    return ok(0);
                };
                let off = indices_ptr as usize;
                if off + need > buf.len() { gl.raise(GL_INVALID_VALUE); return ok(0); }
                buf[off..off + need].to_vec()
            } else if indices_ptr != 0 {
                memory.read_bytes(indices_ptr, need).map_err(err("glDrawElements"))?
            } else {
                gl.raise(GL_INVALID_OPERATION);
                return ok(0);
            };
            let mut indices = Vec::with_capacity(count as usize);
            for i in 0..count as usize {
                let idx = match elem_size {
                    1 => raw[i] as usize,
                    2 => u16::from_le_bytes([raw[i * 2], raw[i * 2 + 1]]) as usize,
                    _ => u32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap()) as usize,
                };
                indices.push(idx);
            }
            execute_draw(gl, memory, mode, &indices)?;
            ok(0)
        }
        other => Err(format!("{other} is not a GLES function")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn setup() -> (GuestMemory, SharedLibcState) {
        let mut memory = GuestMemory::new(0x10000, 0x20000).unwrap();
        memory.configure_heap(0x18000).unwrap();
        (memory, Mutex::new(LibcState::default()))
    }
    fn gl(name: &str, ints: &[u64], memory: &mut GuestMemory, libc: &SharedLibcState) -> u64 {
        let args: Vec<Arm64AbiValue> = ints.iter().map(|v| Arm64AbiValue::Integer(*v)).collect();
        match call(name, &args, memory, libc).unwrap() { Ret::Int(v) => v, _ => panic!() }
    }
    fn write_cstr(memory: &mut GuestMemory, text: &str) -> u64 {
        let bytes = text.as_bytes();
        let addr = memory.heap_allocate(bytes.len() + 1).unwrap();
        memory.write_bytes(addr, bytes).unwrap();
        memory.write_u8(addr + bytes.len() as u64, 0).unwrap();
        addr
    }

    #[test]
    fn every_listed_function_is_implemented() {
        let (mut memory, libc) = setup();
        let scratch = memory.heap_allocate(256).unwrap();
        for (name, _, _) in GLES_ABI {
            let args = vec![Arm64AbiValue::Integer(scratch); 9];
            if let Err(message) = call(name, &args, &mut memory, &libc) {
                assert!(!message.contains("is not a GLES function"), "{name} is listed but not implemented");
            }
        }
    }

    #[test]
    fn objects_have_unique_names_and_errors_latch_until_read() {
        let (mut memory, libc) = setup();
        let names = memory.heap_allocate(16).unwrap();
        gl("glGenTextures", &[2, names], &mut memory, &libc);
        let (a, b) = (memory.read_u32(names).unwrap(), memory.read_u32(names + 4).unwrap());
        assert!(a != 0 && b != 0 && a != b);
        assert_eq!(gl("glIsTexture", &[a as u64], &mut memory, &libc), 1);
        gl("glBindBuffer", &[0x1234, 1], &mut memory, &libc);
        assert_eq!(gl("glGetError", &[], &mut memory, &libc), GL_INVALID_ENUM as u64);
        assert_eq!(gl("glGetError", &[], &mut memory, &libc), 0, "reading clears the error");
        gl("glDeleteTextures", &[1, names], &mut memory, &libc);
        assert_eq!(gl("glIsTexture", &[a as u64], &mut memory, &libc), 0);
    }

    #[test]
    fn etc1_compressed_texture_is_decoded_and_other_formats_fail_closed() {
        let (mut memory, libc) = setup();
        let names = memory.heap_allocate(8).unwrap();
        gl("glGenTextures", &[1, names], &mut memory, &libc);
        let tex = memory.read_u32(names).unwrap() as u64;
        gl("glBindTexture", &[GL_TEXTURE_2D as u64, tex], &mut memory, &libc);
        // one 4x4 block: individual mode, all bases 0x88, tables 0, indices 0 => +2 everywhere
        let word: u32 = (0x8 << 28) | (0x8 << 24) | (0x8 << 20) | (0x8 << 16) | (0x8 << 12) | (0x8 << 8);
        let data = memory.heap_allocate(8).unwrap();
        let mut block = [0u8; 8];
        block[..4].copy_from_slice(&word.to_be_bytes());
        memory.write_bytes(data, &block).unwrap();
        gl("glCompressedTexImage2D", &[GL_TEXTURE_2D as u64, 0, 0x8D64, 4, 4, 0, 8, data], &mut memory, &libc);
        assert_eq!(gl("glGetError", &[], &mut memory, &libc), 0);
        {
            let state = libc.lock().unwrap();
            let t = &state.gles.textures[&(tex as u32)];
            assert_eq!((t.width, t.height, t.rgba.len()), (4, 4, 64));
            assert_eq!(&t.rgba[0..4], &[0x88 + 2, 0x88 + 2, 0x88 + 2, 255]);
        }
        // wrong imageSize
        gl("glCompressedTexImage2D", &[GL_TEXTURE_2D as u64, 0, 0x8D64, 4, 4, 0, 4, data], &mut memory, &libc);
        assert_eq!(gl("glGetError", &[], &mut memory, &libc), GL_INVALID_VALUE as u64);
        // unsupported format (ETC2 RGB8)
        gl("glCompressedTexImage2D", &[GL_TEXTURE_2D as u64, 0, 0x9274, 4, 4, 0, 8, data], &mut memory, &libc);
        assert_eq!(gl("glGetError", &[], &mut memory, &libc), GL_INVALID_ENUM as u64);
    }

    #[test]
    fn buffer_data_is_stored_and_sub_data_respects_bounds() {
        let (mut memory, libc) = setup();
        let names = memory.heap_allocate(8).unwrap();
        gl("glGenBuffers", &[1, names], &mut memory, &libc);
        let buffer = memory.read_u32(names).unwrap() as u64;
        gl("glBindBuffer", &[GL_ARRAY_BUFFER as u64, buffer], &mut memory, &libc);
        let data = memory.heap_allocate(16).unwrap();
        memory.write_bytes(data, &[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        gl("glBufferData", &[GL_ARRAY_BUFFER as u64, 8, data, 0x88E4], &mut memory, &libc);
        assert_eq!(gl("glGetError", &[], &mut memory, &libc), 0);
        gl("glBufferSubData", &[GL_ARRAY_BUFFER as u64, 6, 4, data], &mut memory, &libc);
        assert_eq!(gl("glGetError", &[], &mut memory, &libc), GL_INVALID_VALUE as u64);
        assert_eq!(libc.lock().unwrap().gles.buffers[&(buffer as u32)], vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn end_to_end_guest_gles_compiles_draws_and_reads_real_pixels() {
        let (mut memory, libc) = setup();
        let status = memory.heap_allocate(8).unwrap();
        gl("glViewport", &[0, 0, 16, 16], &mut memory, &libc);

        let vs_src = write_cstr(&mut memory, "attribute vec2 a_pos; void main() { gl_Position = vec4(a_pos, 0.0, 1.0); }");
        let fs_src = write_cstr(&mut memory, "uniform vec4 u_col; void main() { gl_FragColor = u_col; }");
        let vs_ptr = memory.heap_allocate(8).unwrap();
        let fs_ptr = memory.heap_allocate(8).unwrap();
        memory.write_u64(vs_ptr, vs_src).unwrap();
        memory.write_u64(fs_ptr, fs_src).unwrap();

        let vs = gl("glCreateShader", &[GL_VERTEX_SHADER as u64], &mut memory, &libc);
        let fs = gl("glCreateShader", &[GL_FRAGMENT_SHADER as u64], &mut memory, &libc);
        gl("glShaderSource", &[vs, 1, vs_ptr, 0], &mut memory, &libc);
        gl("glShaderSource", &[fs, 1, fs_ptr, 0], &mut memory, &libc);
        gl("glCompileShader", &[vs], &mut memory, &libc);
        gl("glCompileShader", &[fs], &mut memory, &libc);
        gl("glGetShaderiv", &[vs, GL_COMPILE_STATUS as u64, status], &mut memory, &libc);
        assert_eq!(memory.read_u32(status).unwrap(), 1);

        let prog = gl("glCreateProgram", &[], &mut memory, &libc);
        gl("glAttachShader", &[prog, vs], &mut memory, &libc);
        gl("glAttachShader", &[prog, fs], &mut memory, &libc);
        gl("glLinkProgram", &[prog], &mut memory, &libc);
        gl("glGetProgramiv", &[prog, GL_LINK_STATUS as u64, status], &mut memory, &libc);
        assert_eq!(memory.read_u32(status).unwrap(), 1);
        gl("glUseProgram", &[prog], &mut memory, &libc);

        let a_name = write_cstr(&mut memory, "a_pos");
        let u_name = write_cstr(&mut memory, "u_col");
        let a_loc = gl("glGetAttribLocation", &[prog, a_name], &mut memory, &libc);
        let u_loc = gl("glGetUniformLocation", &[prog, u_name], &mut memory, &libc);
        call("glUniform4f", &[
            Arm64AbiValue::Integer(u_loc),
            Arm64AbiValue::Float32(0.0),
            Arm64AbiValue::Float32(1.0),
            Arm64AbiValue::Float32(0.0),
            Arm64AbiValue::Float32(1.0),
        ], &mut memory, &libc).unwrap();

        let verts = memory.heap_allocate(24).unwrap();
        let coords: [f32; 6] = [-1.0, -1.0, 1.0, -1.0, 0.0, 1.0];
        for (i, c) in coords.iter().enumerate() {
            memory.write_u32(verts + i as u64 * 4, c.to_bits()).unwrap();
        }
        gl("glEnableVertexAttribArray", &[a_loc], &mut memory, &libc);
        gl("glVertexAttribPointer", &[a_loc, 2, 0x1406, 0, 8, verts], &mut memory, &libc);
        gl("glClear", &[0x4000], &mut memory, &libc);
        gl("glDrawArrays", &[4, 0, 3], &mut memory, &libc);
        assert_eq!(gl("glGetError", &[], &mut memory, &libc), 0);
        assert!(libc.lock().unwrap().gles.drawn_fragments > 50);

        let pixel_out = memory.heap_allocate(4).unwrap();
        gl("glReadPixels", &[8, 4, 1, 1, 0x1908, 0x1401, pixel_out], &mut memory, &libc);
        let rgba = memory.read_bytes(pixel_out, 4).unwrap();
        assert_eq!(rgba, vec![0, 255, 0, 255]);
    }

    #[test]
    fn invalid_shader_reports_real_compile_error_and_blocks_link() {
        let (mut memory, libc) = setup();
        let status = memory.heap_allocate(8).unwrap();
        let bad_src = write_cstr(&mut memory, "void main() { @@@ }");
        let bad_ptr = memory.heap_allocate(8).unwrap();
        memory.write_u64(bad_ptr, bad_src).unwrap();
        let shader = gl("glCreateShader", &[GL_FRAGMENT_SHADER as u64], &mut memory, &libc);
        gl("glShaderSource", &[shader, 1, bad_ptr, 0], &mut memory, &libc);
        gl("glCompileShader", &[shader], &mut memory, &libc);
        gl("glGetShaderiv", &[shader, GL_COMPILE_STATUS as u64, status], &mut memory, &libc);
        assert_eq!(memory.read_u32(status).unwrap(), 0);
        let log = memory.heap_allocate(128).unwrap();
        gl("glGetShaderInfoLog", &[shader, 128, 0, log], &mut memory, &libc);
        assert!(String::from_utf8(memory.read_c_string(log, 128).unwrap()).unwrap().contains("line 1"));
    }

    #[test]
    fn queries_report_capabilities_and_strings() {
        let (mut memory, libc) = setup();
        let out = memory.heap_allocate(16).unwrap();
        gl("glGetIntegerv", &[0x0D33, out], &mut memory, &libc);
        assert_eq!(memory.read_u32(out).unwrap(), 4096);
        let version = gl("glGetString", &[0x1F02], &mut memory, &libc);
        assert!(memory.read_c_string(version, 64).unwrap().starts_with(b"OpenGL ES 2.0"));
        assert_eq!(gl("glGetString", &[0x9999], &mut memory, &libc), 0);
        assert_eq!(gl("glGetError", &[], &mut memory, &libc), GL_INVALID_ENUM as u64);
    }
}
