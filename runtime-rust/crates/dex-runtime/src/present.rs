//! Host presentation sink for native (EGL/GLES) rendering.
//!
//! Native games render into the software GLES default framebuffer and call `eglSwapBuffers`.
//! This module publishes each swapped frame (converted to top-left-origin ARGB8888, the layout the
//! Swift host already consumes from `stride_runtime_copy_framebuffer`) so the host can show it.
//! It also records the host window size that `ANativeWindow_*` / `eglCreateWindowSurface` report.
//!
//! The sink is process-global because one iOS process hosts one runtime at a time; it is a plain
//! frame buffer and makes no claim that anything is visible on a physical screen.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

static WINDOW_WIDTH: AtomicU32 = AtomicU32::new(0);
static WINDOW_HEIGHT: AtomicU32 = AtomicU32::new(0);
static GENERATION: AtomicU64 = AtomicU64::new(0);
static FRAME: Mutex<Option<PresentedFrame>> = Mutex::new(None);

#[derive(Debug, Clone)]
struct PresentedFrame {
    width: u32,
    height: u32,
    argb: Vec<u32>,
}

/// Records the size of the host window (the Surface the Swift app displays).
pub fn set_host_window_size(width: u32, height: u32) {
    WINDOW_WIDTH.store(width, Ordering::SeqCst);
    WINDOW_HEIGHT.store(height, Ordering::SeqCst);
}

/// Host window size, or `None` when no host window has been registered.
pub fn host_window_size() -> Option<(u32, u32)> {
    let (w, h) = (WINDOW_WIDTH.load(Ordering::SeqCst), WINDOW_HEIGHT.load(Ordering::SeqCst));
    if w > 0 && h > 0 { Some((w, h)) } else { None }
}

/// Publishes a GL default-framebuffer snapshot (RGBA8, row 0 = bottom as in GL).
/// Returns the new frame generation, or `None` when the buffer is inconsistent with its size.
pub fn publish_gl_frame(width: u32, height: u32, rgba_bottom_up: &[u8]) -> Option<u64> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || rgba_bottom_up.len() != w.checked_mul(h)?.checked_mul(4)? {
        return None;
    }
    let mut argb = vec![0u32; w * h];
    for row in 0..h {
        let src_row = h - 1 - row; // flip: GL origin is bottom-left, the host expects top-left
        let src = &rgba_bottom_up[src_row * w * 4..(src_row + 1) * w * 4];
        let dst = &mut argb[row * w..(row + 1) * w];
        for (px, out) in src.chunks_exact(4).zip(dst.iter_mut()) {
            *out = ((px[3] as u32) << 24) | ((px[0] as u32) << 16) | ((px[1] as u32) << 8) | px[2] as u32;
        }
    }
    let mut slot = FRAME.lock().unwrap_or_else(|p| p.into_inner());
    *slot = Some(PresentedFrame { width, height, argb });
    Some(GENERATION.fetch_add(1, Ordering::SeqCst) + 1)
}

/// Publishes a top-left-origin RGBA8 frame (e.g. an `ANativeWindow_lock` buffer; alpha is forced opaque
/// because Android RGBX/RGBA window contents are displayed without blending against the host).
pub fn publish_top_down_rgba(width: u32, height: u32, rgba: &[u8]) -> Option<u64> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || rgba.len() != w.checked_mul(h)?.checked_mul(4)? {
        return None;
    }
    let argb: Vec<u32> = rgba
        .chunks_exact(4)
        .map(|px| 0xFF00_0000 | ((px[0] as u32) << 16) | ((px[1] as u32) << 8) | px[2] as u32)
        .collect();
    let mut slot = FRAME.lock().unwrap_or_else(|p| p.into_inner());
    *slot = Some(PresentedFrame { width, height, argb });
    Some(GENERATION.fetch_add(1, Ordering::SeqCst) + 1)
}

/// Number of frames published since process start (0 = nothing was ever presented by native GL).
pub fn frame_generation() -> u64 {
    GENERATION.load(Ordering::SeqCst)
}

/// Drops any published GL frame (call when a new runtime/activity starts).
pub fn clear_gl_frame() {
    *FRAME.lock().unwrap_or_else(|p| p.into_inner()) = None;
}

/// Dimensions of the frame the host should display: the latest native GL frame when one exists,
/// otherwise the Java/Canvas surface size passed in.
pub fn host_frame_dimensions(surface_width: u32, surface_height: u32) -> (u32, u32) {
    match FRAME.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
        Some(frame) => (frame.width, frame.height),
        None => (surface_width, surface_height),
    }
}

/// Copies the frame the host should display into `out` (ARGB8888).
/// `Ok((w, h))` on success; `Err(required_pixels)` when `out` is too small.
pub fn copy_host_frame(surface_width: u32, surface_height: u32, surface_pixels: &[u32], out: &mut [u32]) -> Result<(u32, u32), usize> {
    let slot = FRAME.lock().unwrap_or_else(|p| p.into_inner());
    let (w, h, pixels): (u32, u32, &[u32]) = match slot.as_ref() {
        Some(frame) => (frame.width, frame.height, &frame.argb),
        None => (surface_width, surface_height, surface_pixels),
    };
    let required = (w as usize).saturating_mul(h as usize);
    if out.len() < required || pixels.len() < required {
        return Err(required);
    }
    out[..required].copy_from_slice(&pixels[..required]);
    Ok((w, h))
}

#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_gl_frame_is_flipped_to_top_left_origin_argb() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        clear_gl_frame();
        // 2x2 frame in GL order: bottom row first. Bottom-left red, bottom-right green, top-left blue, top-right white.
        let rgba = [
            255, 0, 0, 255, 0, 255, 0, 255, // bottom row
            0, 0, 255, 255, 255, 255, 255, 128, // top row (top-right half alpha)
        ];
        let before = frame_generation();
        assert_eq!(publish_gl_frame(2, 2, &rgba), Some(before + 1));
        assert_eq!(host_frame_dimensions(10, 10), (2, 2));
        let mut out = [0u32; 4];
        assert_eq!(copy_host_frame(10, 10, &[], &mut out), Ok((2, 2)));
        // Host row 0 is the GL top row.
        assert_eq!(out, [0xFF00_00FF, 0x80FF_FFFF, 0xFFFF_0000, 0xFF00_FF00]);
        clear_gl_frame();
    }

    #[test]
    fn without_a_gl_frame_the_canvas_surface_is_presented_and_small_buffers_report_size() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        clear_gl_frame();
        let surface = [0xFF11_2233u32; 6];
        assert_eq!(host_frame_dimensions(3, 2), (3, 2));
        let mut small = [0u32; 2];
        assert_eq!(copy_host_frame(3, 2, &surface, &mut small), Err(6));
        let mut out = [0u32; 6];
        assert_eq!(copy_host_frame(3, 2, &surface, &mut out), Ok((3, 2)));
        assert_eq!(out, surface);
    }

    #[test]
    fn inconsistent_gl_buffers_are_rejected_and_window_size_is_reported() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(publish_gl_frame(2, 2, &[0u8; 15]), None);
        assert_eq!(publish_gl_frame(0, 2, &[]), None);
        set_host_window_size(0, 0);
        assert_eq!(host_window_size(), None);
        set_host_window_size(1080, 1920);
        assert_eq!(host_window_size(), Some((1080, 1920)));
        set_host_window_size(0, 0);
    }
}
