//! Shared text metrics for Stride's Android text rendering.
//!
//! One advance table backs every guest-visible measurement so text laid out
//! with `Paint.measureText` lands exactly where `Canvas.drawText` paints it:
//! the builtin 5x7 glyph rasterizer, the test-host renderer and the iOS
//! CoreGraphics path all consume the same numbers. Before this module,
//! `measureText` used a flat 0.6/0.56 em advance while `drawText` returned
//! 0.56 em and the builtin glyphs consumed 6/7 em, so centered text (score
//! labels, tile numbers, buttons) was systematically misaligned.
//!
//! The advances approximate a normal-weight sans-serif font (Helvetica-class,
//! the default UI face on both Android and the iOS text backend), expressed
//! as em fractions of the requested text size.

/// Em-fraction advance of one character.
fn char_advance(ch: char) -> f32 {
    // CJK, fullwidth forms and Hangul are full-width.
    let code = ch as u32;
    if (0x1100..=0x115F).contains(&code) // Hangul Jamo
        || (0x2E80..=0xA4CF).contains(&code) // CJK radicals .. Yi
        || (0xA960..=0xA97F).contains(&code) // Hangul Extended-A
        || (0xAC00..=0xD7A3).contains(&code) // Hangul syllables
        || (0xF900..=0xFAFF).contains(&code) // CJK compatibility ideographs
        || (0xFE30..=0xFE4F).contains(&code) // CJK compatibility forms
        || (0xFF00..=0xFF60).contains(&code) // fullwidth forms
        || (0xFFE0..=0xFFE6).contains(&code)
        || (0x20000..=0x3FFFD).contains(&code)
    // CJK extension planes
    {
        return 1.0;
    }
    match ch {
        ' ' | '\u{00A0}' | '\u{202F}' => 0.28,
        '.' | ',' | ':' | ';' | '\'' | '`' | '!' | '|' => 0.28,
        'i' | 'j' | 'l' | '·' => 0.28,
        'I' | '"' => 0.28,
        '(' | ')' | '[' | ']' | '{' | '}' => 0.33,
        't' | 'f' | 'r' | '¹' | '²' | '³' | '°' => 0.33,
        '—' | '–' | '-' | '−' => 0.33,
        'm' | 'M' | 'W' | 'w' => 0.83,
        '×' | '÷' | '±' => 0.55,
        '\t' => 1.12,
        '\r' | '\n' => 0.0,
        c if c.is_ascii_uppercase() => 0.66,
        c if c.is_ascii_lowercase() => 0.52,
        c if c.is_ascii_digit() => 0.55,
        c if c.is_whitespace() => 0.3,
        c if (0x80..0x2000).contains(&code) && !c.is_control() => 0.6,
        _ => 0.6,
    }
}

/// Total advance width of `text` rendered at `text_size` px, in guest pixels.
pub fn text_width(text: &str, text_size: f32) -> f32 {
    if text_size <= 0.0 {
        return 0.0;
    }
    let total: f32 = text.chars().map(char_advance).sum();
    total * text_size
}

/// Advance of a single character at `text_size` px (the per-glyph cursor step
/// used by the builtin rasterizer so its pen advance matches `text_width`).
pub fn char_width(ch: char, text_size: f32) -> f32 {
    if text_size <= 0.0 {
        return 0.0;
    }
    char_advance(ch) * text_size
}

/// Standard font-metric ratios for a normal-weight sans-serif face, matching
/// the ascent/descent defaults previously exposed through `Paint.ascent()` and
/// `Paint.descent()`.
pub mod ratios {
    /// Top of tall glyphs above the baseline, as a (negative) em fraction.
    pub const ASCENT: f32 = -0.8;
    /// Bottom of descenders below the baseline, as a positive em fraction.
    pub const DESCENT: f32 = 0.2;
    /// Recommended extra distance between two lines.
    pub const LEADING: f32 = 0.0;
    /// Total line height.
    pub const LINE_HEIGHT: f32 = DESCENT - ASCENT;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digits_have_consistent_monospaced_advance() {
        for digit in '0'..='9' {
            assert!(
                (char_advance(digit) - 0.55).abs() < 1e-6,
                "{} should share one advance",
                digit
            );
        }
        // All-digit strings measure exactly count * 0.55 em.
        assert_eq!(text_width("2048", 20.0), 4.0 * 0.55 * 20.0);
    }

    #[test]
    fn wide_characters_get_full_width() {
        assert_eq!(text_width("米", 16.0), 16.0);
        assert_eq!(text_width("Ａ", 16.0), 16.0);
        assert_eq!(text_width("안", 16.0), 16.0);
    }

    #[test]
    fn narrow_characters_do_not_inflate_layout() {
        // "iii" is far narrower than "m mm" at the same size.
        let narrow = text_width("iii", 10.0);
        let wide = text_width("m m", 10.0);
        assert!(narrow < wide * 0.75, "narrow={} wide={}", narrow, wide);
        assert!(narrow > 0.0);
    }

    #[test]
    fn measure_and_per_char_advance_agree() {
        for text in ["Score", "42", "Tap to start", "米4", "OK"] {
            let summed: f32 = text.chars().map(|ch| char_width(ch, 12.0)).sum();
            let measured = text_width(text, 12.0);
            assert!(
                (summed - measured).abs() < 0.001,
                "mismatch for {:?}: {} vs {}",
                text,
                summed,
                measured
            );
        }
    }

    #[test]
    fn zero_size_measures_zero() {
        assert_eq!(text_width("anything", 0.0), 0.0);
        assert_eq!(text_width("anything", -4.0), 0.0);
        assert_eq!(char_width('m', -4.0), 0.0);
    }

    #[test]
    fn newline_and_tab_are_not_double_counted() {
        assert_eq!(text_width("\n", 10.0), 0.0);
        assert_eq!(text_width("\r", 10.0), 0.0);
        assert_eq!(text_width("\t", 10.0), 1.12 * 10.0);
    }
}
