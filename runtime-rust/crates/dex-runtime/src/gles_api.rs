//! Native OpenGL ES 2.0 entry points (`libGLESv2.so`) for guest libraries.
//!
//! What is real: object names (textures, buffers, framebuffers, renderbuffers, shaders, programs), bound
//! state, buffer and texture storage, capability flags, `glGetError` semantics, and the queries games issue
//! at start-up (`glGetString`, `glGetIntegerv`, ...).
//!
//! What is not, and says so: Stride has no GLSL ES compiler or rasterizer yet. `glCompileShader` therefore
//! records `GL_COMPILE_STATUS = GL_FALSE` with an explanatory info log, `glLinkProgram` fails because no
//! shader compiled, and draw, uniform and `glReadPixels` calls that need a linked program or rendered pixels
//! raise `GL_INVALID_OPERATION` exactly as a driver would. No pixel is ever claimed to have been drawn.

use std::collections::HashMap;

use crate::arm64_guest::{Arm64AbiType as T, Arm64AbiValue, GuestMemory};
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

const COMPILER_LOG: &str = "Stride: no GLSL ES compiler is available yet, so this shader was not compiled";
const LINK_LOG: &str = "Stride: program not linked because no GLSL ES compiler is available yet";

#[derive(Debug, Default)]
struct Texture { width: i32, height: i32, format: u32, level0: Vec<u8> }
#[derive(Debug, Default)]
struct Shader { kind: u32, source: Vec<u8>, deleted: bool }
#[derive(Debug, Default)]
struct Program { shaders: Vec<u32>, deleted: bool, validated: bool }
#[derive(Debug, Default)]
struct Framebuffer { attachments: u32 }

#[derive(Debug, Default)]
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
    bound_texture: u32,
    bound_framebuffer: u32,
    bound_renderbuffer: u32,
    current_program: u32,
    viewport: [i32; 4],
    enabled: HashMap<u32, bool>,
    stored_bytes: usize,
    /// Draw calls refused because no linked program exists; surfaced for diagnostics.
    pub rejected_draw_calls: u64,
    /// `glClear` calls recorded; no pixels are written.
    pub recorded_clears: u64,
}

impl GlesObjects {
    fn fresh_name(&mut self) -> u32 {
        self.next_name += 1;
        self.next_name
    }
    fn raise(&mut self, error: u32) {
        if self.error == 0 { self.error = error; }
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
            0x1F00 => "Stride", 0x1F01 => "Stride GLES object layer (no rasterizer)", 0x1F02 => "OpenGL ES 2.0 Stride",
            0x8B8C => "OpenGL ES GLSL ES 1.00", 0x1F03 => "",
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
                0x8869 => vec![16], 0x8872 | 0x8B4D => vec![8], 0x8B4C => vec![0],
                0x8DFB => vec![128], 0x8DFD => vec![16], 0x8DFC => vec![8],
                0x8CA6 => vec![gl.bound_framebuffer as i64], 0x8CA7 => vec![gl.bound_renderbuffer as i64],
                0x8894 => vec![gl.bound_array_buffer as i64], 0x8895 => vec![gl.bound_element_buffer as i64],
                0x8069 => vec![gl.bound_texture as i64], 0x8B8D => vec![gl.current_program as i64],
                0x86A2 => vec![0], 0x846E => vec![1, 1],
                _ => { gl.raise(GL_INVALID_ENUM); return ok(0); }
            };
            for (index, value) in values.iter().enumerate() {
                match name {
                    "glGetIntegerv" => memory.write_u32(out + index as u64 * 4, *value as i32 as u32),
                    "glGetFloatv" => memory.write_u32(out + index as u64 * 4, (*value as f32).to_bits()),
                    _ => memory.write_u8(out + index as u64, (*value != 0) as u8),
                }.map_err(err("glGet*"))?;
            }
            ok(0)
        }
        "glIsEnabled" => ok(*gl.enabled.get(&uint(0)).unwrap_or(&false) as u64),
        "glEnable" | "glDisable" => { gl.enabled.insert(uint(0), name == "glEnable"); ok(0) }
        "glViewport" => {
            if sint(2) < 0 || sint(3) < 0 { gl.raise(GL_INVALID_VALUE); } else { gl.viewport = [sint(0), sint(1), sint(2), sint(3)]; }
            ok(0)
        }
        "glHint" | "glFlush" | "glFinish" | "glScissor" | "glClearColor" | "glClearDepthf" | "glClearStencil" | "glDepthMask"
        | "glDepthFunc" | "glColorMask" | "glCullFace" | "glFrontFace" | "glBlendFunc" | "glBlendFuncSeparate"
        | "glBlendEquation" | "glLineWidth" | "glPixelStorei" | "glActiveTexture" | "glTexParameteri" | "glTexParameterf"
        | "glEnableVertexAttribArray" | "glDisableVertexAttribArray" | "glVertexAttribPointer" => {
            if matches!(name, "glEnableVertexAttribArray" | "glDisableVertexAttribArray" | "glVertexAttribPointer") && uint(0) >= 16 {
                gl.raise(GL_INVALID_VALUE);
            }
            ok(0)
        }
        "glClear" => { gl.recorded_clears += 1; ok(0) }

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
                    "glDeleteTextures" => { if let Some(t) = gl.textures.remove(&object) { gl.stored_bytes -= t.level0.len(); } if gl.bound_texture == object { gl.bound_texture = 0; } }
                    "glDeleteBuffers" => {
                        if let Some(b) = gl.buffers.remove(&object) { gl.stored_bytes -= b.len(); }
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
            if uint(0) != GL_TEXTURE_2D && uint(0) != 0x8513 { gl.raise(GL_INVALID_ENUM); }
            else if uint(1) != 0 && !gl.textures.contains_key(&uint(1)) { gl.textures.insert(uint(1), Texture::default()); gl.bound_texture = uint(1); }
            else { gl.bound_texture = uint(1); }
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
            let bound = match target { GL_ARRAY_BUFFER => gl.bound_array_buffer, GL_ELEMENT_ARRAY_BUFFER => gl.bound_element_buffer, _ => { gl.raise(GL_INVALID_ENUM); return ok(0); } };
            let (offset, size, data) = if name == "glBufferData" { (0u64, int(1), int(2)) } else { (int(1), int(2), int(3)) };
            if bound == 0 || !gl.buffers.contains_key(&bound) { gl.raise(GL_INVALID_OPERATION); return ok(0); }
            if (size as i64) < 0 || size > MAX_STORED_BYTES as u64 { gl.raise(GL_INVALID_VALUE); return ok(0); }
            let bytes = if data != 0 { memory.read_bytes(data, size as usize).map_err(err("glBufferData"))? } else { vec![0; size as usize] };
            let store = gl.buffers.get_mut(&bound).expect("checked above");
            if name == "glBufferData" {
                if gl.stored_bytes - store.len() + bytes.len() > MAX_STORED_BYTES { gl.raise(GL_OUT_OF_MEMORY); return ok(0); }
                gl.stored_bytes = gl.stored_bytes - store.len() + bytes.len();
                *store = bytes;
            } else if offset + size > store.len() as u64 { gl.raise(GL_INVALID_VALUE); }
            else { store[offset as usize..offset as usize + bytes.len()].copy_from_slice(&bytes); }
            ok(0)
        }
        "glTexImage2D" | "glTexSubImage2D" => {
            if uint(0) != GL_TEXTURE_2D { gl.raise(GL_INVALID_ENUM); return ok(0); }
            if gl.bound_texture == 0 { gl.raise(GL_INVALID_OPERATION); return ok(0); }
            let sub = name == "glTexSubImage2D";
            let (level, width, height, format, kind, pixels) = if sub { (sint(1), sint(4), sint(5), uint(6), uint(7), int(8)) } else { (sint(1), sint(3), sint(4), uint(6), uint(7), int(8)) };
            if level < 0 || width < 0 || height < 0 || width > 4096 || height > 4096 { gl.raise(GL_INVALID_VALUE); return ok(0); }
            // Only level 0 of tightly packed RGBA8 data is retained; other levels and formats are accepted
            // as parameters but their texels are not stored.
            let keep = level == 0 && !sub && pixels != 0 && format == 0x1908 && kind == 0x1401;
            let data = if keep { memory.read_bytes(pixels, width as usize * height as usize * 4).map_err(err("glTexImage2D"))? } else { Vec::new() };
            if !sub && level == 0 {
                let texture = gl.textures.entry(gl.bound_texture).or_default();
                gl.stored_bytes = gl.stored_bytes - texture.level0.len() + data.len();
                *texture = Texture { width, height, format, level0: data };
            }
            ok(0)
        }
        "glGenerateMipmap" => { if gl.bound_texture == 0 { gl.raise(GL_INVALID_OPERATION); } ok(0) }
        "glFramebufferTexture2D" | "glFramebufferRenderbuffer" => {
            if uint(0) != GL_FRAMEBUFFER { gl.raise(GL_INVALID_ENUM); return ok(0); }
            if gl.bound_framebuffer == 0 { gl.raise(GL_INVALID_OPERATION); return ok(0); }
            let object = if name == "glFramebufferTexture2D" { uint(3) } else { uint(3) };
            if let Some(framebuffer) = gl.framebuffers.get_mut(&gl.bound_framebuffer) {
                if object != 0 { framebuffer.attachments += 1; } else { framebuffer.attachments = framebuffer.attachments.saturating_sub(1); }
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
        // No pixels are ever rendered, so there is nothing to read back.
        "glReadPixels" => { gl.raise(GL_INVALID_OPERATION); ok(0) }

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
        "glCompileShader" => { if !gl.shaders.contains_key(&uint(0)) { gl.raise(GL_INVALID_VALUE); } ok(0) }
        "glGetShaderiv" => {
            let Some(shader) = gl.shaders.get(&uint(0)) else { gl.raise(GL_INVALID_VALUE); return ok(0) };
            let value = match uint(1) {
                GL_COMPILE_STATUS => 0,
                GL_SHADER_TYPE => shader.kind as i32,
                GL_DELETE_STATUS => shader.deleted as i32,
                GL_INFO_LOG_LENGTH => COMPILER_LOG.len() as i32 + 1,
                0x8B88 => shader.source.len() as i32 + 1,
                _ => { gl.raise(GL_INVALID_ENUM); return ok(0); }
            };
            memory.write_u32(int(2), value as u32).map_err(err("glGetShaderiv"))?;
            ok(0)
        }
        "glGetShaderInfoLog" => {
            if !gl.shaders.contains_key(&uint(0)) { gl.raise(GL_INVALID_VALUE); return ok(0); }
            write_text(memory, int(3), sint(1), int(2), COMPILER_LOG)?;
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
        "glBindAttribLocation" => { if !gl.programs.contains_key(&uint(0)) { gl.raise(GL_INVALID_VALUE); } ok(0) }
        "glLinkProgram" => { if !gl.programs.contains_key(&uint(0)) { gl.raise(GL_INVALID_VALUE); } ok(0) }
        "glValidateProgram" => { if let Some(p) = gl.programs.get_mut(&uint(0)) { p.validated = false; } else { gl.raise(GL_INVALID_VALUE); } ok(0) }
        "glGetProgramiv" => {
            let Some(program) = gl.programs.get(&uint(0)) else { gl.raise(GL_INVALID_VALUE); return ok(0) };
            let value = match uint(1) {
                GL_LINK_STATUS | GL_VALIDATE_STATUS => 0,
                GL_DELETE_STATUS => program.deleted as i32,
                GL_ATTACHED_SHADERS => program.shaders.len() as i32,
                GL_INFO_LOG_LENGTH => LINK_LOG.len() as i32 + 1,
                0x8B86 | 0x8B89 => 0,
                _ => { gl.raise(GL_INVALID_ENUM); return ok(0); }
            };
            memory.write_u32(int(2), value as u32).map_err(err("glGetProgramiv"))?;
            ok(0)
        }
        "glGetProgramInfoLog" => {
            if !gl.programs.contains_key(&uint(0)) { gl.raise(GL_INVALID_VALUE); return ok(0); }
            write_text(memory, int(3), sint(1), int(2), LINK_LOG)?;
            ok(0)
        }
        // A program can never link, so it is never current.
        "glUseProgram" => {
            if uint(0) != 0 { gl.raise(GL_INVALID_OPERATION); } else { gl.current_program = 0; }
            ok(0)
        }
        "glGetUniformLocation" | "glGetAttribLocation" => {
            if !gl.programs.contains_key(&uint(0)) { gl.raise(GL_INVALID_VALUE); } else { gl.raise(GL_INVALID_OPERATION); }
            ok(u64::MAX)
        }
        // No shader compiler exists, so there is never an active attribute/uniform, no shader
        // binary format is accepted and no compressed texture format is advertised.
        "glGetActiveAttrib" | "glGetActiveUniform" | "glShaderBinary" | "glCompressedTexImage2D" => {
            gl.raise(if name == "glGetActiveAttrib" || name == "glGetActiveUniform" { GL_INVALID_VALUE } else { GL_INVALID_ENUM });
            ok(0)
        }
        "glBlendColor" | "glBlendEquationSeparate" => ok(0),
        "glUniform1iv" => { if sint(0) != -1 { gl.raise(GL_INVALID_OPERATION); } ok(0) }
        "glUniform1i" | "glUniform1f" | "glUniform2f" | "glUniform3f" | "glUniform4f" | "glUniform1fv" | "glUniform2fv"
        | "glUniform3fv" | "glUniform4fv" | "glUniformMatrix2fv" | "glUniformMatrix3fv" | "glUniformMatrix4fv" => {
            // Location -1 is silently ignored by the spec; anything else needs a current program.
            if sint(0) != -1 { gl.raise(GL_INVALID_OPERATION); }
            ok(0)
        }
        "glDrawArrays" | "glDrawElements" => {
            gl.rejected_draw_calls += 1;
            gl.raise(GL_INVALID_OPERATION);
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
        let mut memory = GuestMemory::new(0x10000, 0x10000).unwrap();
        memory.configure_heap(0xC000).unwrap();
        (memory, Mutex::new(LibcState::default()))
    }
    fn gl(name: &str, ints: &[u64], memory: &mut GuestMemory, libc: &SharedLibcState) -> u64 {
        let args: Vec<Arm64AbiValue> = ints.iter().map(|v| Arm64AbiValue::Integer(*v)).collect();
        match call(name, &args, memory, libc).unwrap() { Ret::Int(v) => v, _ => panic!() }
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
    fn shaders_report_the_missing_compiler_instead_of_pretending_to_compile() {
        let (mut memory, libc) = setup();
        let shader = gl("glCreateShader", &[GL_FRAGMENT_SHADER as u64], &mut memory, &libc);
        let status = memory.heap_allocate(8).unwrap();
        gl("glCompileShader", &[shader], &mut memory, &libc);
        gl("glGetShaderiv", &[shader, GL_COMPILE_STATUS as u64, status], &mut memory, &libc);
        assert_eq!(memory.read_u32(status).unwrap(), 0);
        let log = memory.heap_allocate(128).unwrap();
        gl("glGetShaderInfoLog", &[shader, 128, 0, log], &mut memory, &libc);
        assert!(String::from_utf8(memory.read_c_string(log, 128).unwrap()).unwrap().contains("no GLSL ES compiler"));
        let program = gl("glCreateProgram", &[], &mut memory, &libc);
        gl("glAttachShader", &[program, shader], &mut memory, &libc);
        gl("glLinkProgram", &[program], &mut memory, &libc);
        gl("glGetProgramiv", &[program, GL_LINK_STATUS as u64, status], &mut memory, &libc);
        assert_eq!(memory.read_u32(status).unwrap(), 0);
        gl("glDrawArrays", &[4, 0, 3], &mut memory, &libc);
        assert_eq!(gl("glGetError", &[], &mut memory, &libc), GL_INVALID_OPERATION as u64);
        assert_eq!(libc.lock().unwrap().gles.rejected_draw_calls, 1);
        gl("glReadPixels", &[0, 0, 1, 1, 0x1908, 0x1401, status], &mut memory, &libc);
        assert_eq!(gl("glGetError", &[], &mut memory, &libc), GL_INVALID_OPERATION as u64, "no rendered pixels to read");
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
