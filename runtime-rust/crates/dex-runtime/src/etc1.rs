//! ETC1 (GL_ETC1_RGB8_OES) texture decoder, implemented from the Khronos
//! OES_compressed_ETC1_RGB8_texture specification. Output is tightly packed
//! RGBA8 with opaque alpha.

const MODIFIERS: [[i32; 2]; 8] = [[2, 8], [5, 17], [9, 29], [13, 42], [18, 60], [24, 80], [33, 106], [47, 183]];

fn clamp(v: i32) -> u8 { v.clamp(0, 255) as u8 }
fn ext4(v: u32) -> i32 { ((v << 4) | v) as i32 }
fn ext5(v: u32) -> i32 { ((v << 3) | (v >> 2)) as i32 }
fn sext3(v: u32) -> i32 { if v >= 4 { v as i32 - 8 } else { v as i32 } }

/// Decode one 8-byte block (big-endian bit layout) into 16 RGB pixels, index = y*4+x.
pub fn decode_block(block: &[u8; 8]) -> [[u8; 3]; 16] {
    let word = u32::from_be_bytes([block[0], block[1], block[2], block[3]]);
    let idx = u32::from_be_bytes([block[4], block[5], block[6], block[7]]);
    let diff = (word >> 1) & 1 == 1;
    let flip = word & 1 == 1;
    let table = [((word >> 5) & 7) as usize, ((word >> 2) & 7) as usize];
    let (base0, base1) = if diff {
        let r = (word >> 27) & 31;
        let g = (word >> 19) & 31;
        let b = (word >> 11) & 31;
        let r2 = (r as i32 + sext3((word >> 24) & 7)).clamp(0, 31) as u32;
        let g2 = (g as i32 + sext3((word >> 16) & 7)).clamp(0, 31) as u32;
        let b2 = (b as i32 + sext3((word >> 8) & 7)).clamp(0, 31) as u32;
        ([ext5(r), ext5(g), ext5(b)], [ext5(r2), ext5(g2), ext5(b2)])
    } else {
        (
            [ext4((word >> 28) & 15), ext4((word >> 20) & 15), ext4((word >> 12) & 15)],
            [ext4((word >> 24) & 15), ext4((word >> 16) & 15), ext4((word >> 8) & 15)],
        )
    };
    let mut out = [[0u8; 3]; 16];
    for x in 0..4usize {
        for y in 0..4usize {
            let sub = if flip { usize::from(y >= 2) } else { usize::from(x >= 2) };
            let base = if sub == 0 { base0 } else { base1 };
            let bit = x * 4 + y; // pixel index counted column-major in the spec
            let lsb = (idx >> bit) & 1;
            let msb = (idx >> (16 + bit)) & 1;
            let magnitude = MODIFIERS[table[sub]][lsb as usize];
            let modifier = if msb == 1 { -magnitude } else { magnitude };
            out[y * 4 + x] = [clamp(base[0] + modifier), clamp(base[1] + modifier), clamp(base[2] + modifier)];
        }
    }
    out
}

/// Decode a whole image. `data` must hold ceil(w/4)*ceil(h/4)*8 bytes.
pub fn decode_image(width: usize, height: usize, data: &[u8]) -> Option<Vec<u8>> {
    let bw = width.div_ceil(4);
    let bh = height.div_ceil(4);
    if data.len() != bw.checked_mul(bh)?.checked_mul(8)? { return None; }
    let mut rgba = vec![255u8; width.checked_mul(height)?.checked_mul(4)?];
    for by in 0..bh {
        for bx in 0..bw {
            let off = (by * bw + bx) * 8;
            let mut block = [0u8; 8];
            block.copy_from_slice(&data[off..off + 8]);
            let px = decode_block(&block);
            for y in 0..4 {
                for x in 0..4 {
                    let (ix, iy) = (bx * 4 + x, by * 4 + y);
                    if ix < width && iy < height {
                        let o = (iy * width + ix) * 4;
                        rgba[o..o + 3].copy_from_slice(&px[y * 4 + x]);
                    }
                }
            }
        }
    }
    Some(rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_modifier_pixels_equal_base_color_individual_mode() {
        // individual mode: R0=0xF,G0=0x0,B0=0x8 ; R1=0x1,G1=0x2,B1=0x3; table 0/0; indices 0 => +2
        let word: u32 = (0xF << 28) | (0x1 << 24) | (0x0 << 20) | (0x2 << 16) | (0x8 << 12) | (0x3 << 8);
        let mut b = [0u8; 8];
        b[..4].copy_from_slice(&word.to_be_bytes());
        let px = decode_block(&b);
        // flip=0 => left half uses base0 (+2), right half base1 (+2)
        assert_eq!(px[0], [255, 2, 0x88 + 2]);
        assert_eq!(px[3], [0x11 + 2, 0x22 + 2, 0x33 + 2]);
    }

    #[test]
    fn negative_modifier_from_msb_index_bit() {
        let word: u32 = (0x8 << 28) | (0x8 << 24) | (0x8 << 20) | (0x8 << 16) | (0x8 << 12) | (0x8 << 8) | (7 << 5) | (7 << 2);
        let mut b = [0u8; 8];
        b[..4].copy_from_slice(&word.to_be_bytes());
        // pixel bit 0: msb=1 lsb=1 => -183 ; base 0x88=136 -> clamp 0
        b[4..].copy_from_slice(&(((1u32 << 16) | 1).to_be_bytes()));
        let px = decode_block(&b);
        assert_eq!(px[0], [0, 0, 0]);
        // other pixels: lsb=0,msb=0 => +47
        assert_eq!(px[5], [136 + 47, 136 + 47, 136 + 47]);
    }

    #[test]
    fn differential_mode_applies_signed_delta_and_flip_splits_rows() {
        // base5 = (10,10,10); delta (+1,-1,0) ; diff=1 ; flip=1 ; table0 -> +2
        let word: u32 = (10 << 27) | (1 << 24) | (10 << 19) | (7 << 16) | (10 << 11) | (0 << 8) | 0b11;
        let mut b = [0u8; 8];
        b[..4].copy_from_slice(&word.to_be_bytes());
        let px = decode_block(&b);
        assert_eq!(px[0][0] as i32, ext5(10) + 2); // top rows use base0
        assert_eq!(px[8][0] as i32, ext5(11) + 2); // bottom rows use base1
        assert_eq!(px[8][1] as i32, ext5(9) + 2);
        assert_eq!(px[8][2] as i32, ext5(10) + 2);
    }

    #[test]
    fn image_decode_crops_partial_blocks_and_checks_size() {
        let data = vec![0u8; 2 * 8];
        let img = decode_image(5, 3, &data).unwrap();
        assert_eq!(img.len(), 5 * 3 * 4);
        assert!(img.chunks(4).all(|p| p[3] == 255));
        assert!(decode_image(5, 3, &data[..8]).is_none());
        assert_eq!(decode_image(0, 0, &[]).unwrap().len(), 0);
    }
}
