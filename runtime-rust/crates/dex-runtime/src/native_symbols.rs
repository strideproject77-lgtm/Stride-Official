//! JNI native symbol naming and descriptor validation.
//!
//! Implements the JNI specification's short and overloaded (long) native
//! symbol names. This module resolves names only; it never treats a guest
//! address as a host function pointer.

fn encode_jni_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for unit in value.encode_utf16() {
        match unit {
            0x2f => encoded.push('_'),       // /
            0x5f => encoded.push_str("_1"),  // _
            0x3b => encoded.push_str("_2"),  // ;
            0x5b => encoded.push_str("_3"),  // [
            ch if ch <= 0x7f && (ch as u8).is_ascii_alphanumeric() => encoded.push(ch as u8 as char),
            ch => encoded.push_str(&format!("_0{:04x}", ch)),
        }
    }
    encoded
}

fn consume_type(bytes: &[u8], cursor: &mut usize, allow_void: bool) -> Result<(), String> {
    let start = *cursor;
    while bytes.get(*cursor) == Some(&b'[') {
        *cursor += 1;
        if *cursor - start > 255 {
            return Err("JNI descriptor exceeds the 255-dimensional array limit".into());
        }
    }
    let kind = *bytes.get(*cursor).ok_or("truncated JNI type descriptor")?;
    *cursor += 1;
    match kind {
        b'V' if allow_void && *cursor == start + 1 => Ok(()),
        b'Z' | b'B' | b'C' | b'S' | b'I' | b'J' | b'F' | b'D' => Ok(()),
        b'L' => {
            let tail = bytes.get(*cursor..).ok_or("truncated object descriptor")?;
            let end = tail.iter().position(|byte| *byte == b';')
                .ok_or("unterminated object descriptor")?;
            if end == 0 || tail[..end].iter().any(|byte| {
                *byte == b'.' || *byte == b'[' || *byte == 0
            }) {
                return Err("invalid object descriptor in JNI signature".into());
            }
            *cursor += end + 1;
            Ok(())
        }
        _ => Err(format!("invalid JNI type descriptor byte 0x{kind:02x}")),
    }
}

/// Validates a JVM method descriptor and returns its parameter descriptor,
/// excluding the parentheses. Return types are not part of JNI long names.
pub fn method_parameter_descriptor(prototype: &str) -> Result<&str, String> {
    let bytes = prototype.as_bytes();
    if bytes.first() != Some(&b'(') {
        return Err("JNI method descriptor must start with '('".into());
    }
    let mut cursor = 1usize;
    let params_start = cursor;
    while bytes.get(cursor) != Some(&b')') {
        if cursor >= bytes.len() {
            return Err("JNI method descriptor is missing ')'".into());
        }
        consume_type(bytes, &mut cursor, false)?;
    }
    let params_end = cursor;
    cursor += 1;
    consume_type(bytes, &mut cursor, true)?;
    if cursor != bytes.len() {
        return Err("trailing bytes in JNI method descriptor".into());
    }
    Ok(&prototype[params_start..params_end])
}

/// Builds the JNI short symbol name for a class and method.
pub fn jni_short_symbol(class_descriptor: &str, method_name: &str) -> Result<String, String> {
    let internal = class_descriptor.strip_prefix('L')
        .and_then(|value| value.strip_suffix(';'))
        .filter(|value| !value.is_empty())
        .ok_or("JNI owner must be a non-array class descriptor such as Lpkg/Type;")?;
    if internal.contains('.') || internal.contains('[') || internal.as_bytes().contains(&0) {
        return Err("invalid JNI owner class descriptor".into());
    }
    if method_name.is_empty() || method_name.as_bytes().contains(&0) {
        return Err("JNI native method name cannot be empty or contain NUL".into());
    }
    Ok(format!(
        "Java_{}_{}",
        encode_jni_component(internal),
        encode_jni_component(method_name),
    ))
}

/// Builds the JNI long symbol name used to disambiguate overloaded methods.
/// The return type is intentionally omitted, as required by the JNI ABI.
pub fn jni_long_symbol(
    class_descriptor: &str,
    method_name: &str,
    prototype: &str,
) -> Result<String, String> {
    let short = jni_short_symbol(class_descriptor, method_name)?;
    let parameters = method_parameter_descriptor(prototype)?;
    Ok(format!("{short}__{}", encode_jni_component(parameters)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_jni_reserved_characters_and_arrays() {
        assert_eq!(
            jni_short_symbol("Lcom/example/My_Class;", "load_native").unwrap(),
            "Java_com_example_My_1Class_load_1native"
        );
        assert_eq!(
            jni_long_symbol("Lcom/example/Native;", "accept", "([Ljava/lang/String;I)V").unwrap(),
            "Java_com_example_Native_accept___3Ljava_lang_String_2I"
        );
    }

    #[test]
    fn encodes_non_ascii_names_as_utf16_code_units() {
        assert_eq!(
            jni_short_symbol("Lpkg/Å;", "méthod").unwrap(),
            "Java_pkg__000c5_m_000e9thod"
        );
    }

    #[test]
    fn validates_method_descriptors_before_mangling() {
        assert!(jni_long_symbol("Lpkg/Native;", "run", "(I)V").is_ok());
        assert!(jni_long_symbol("Lpkg/Native;", "run", "(I").is_err());
        assert!(jni_long_symbol("Lpkg/Native;", "run", "(V)V").is_err());
        assert!(jni_long_symbol("Lpkg/Native;", "run", "()VV").is_err());
        assert!(jni_long_symbol("[Lpkg/Native;", "run", "()V").is_err());
    }

    #[test]
    fn overloaded_symbols_include_parameters_but_not_return_type() {
        assert_eq!(
            jni_long_symbol("Lpkg/Native;", "convert", "(I)J").unwrap(),
            "Java_pkg_Native_convert__I"
        );
        assert_eq!(
            jni_long_symbol("Lpkg/Native;", "convert", "(Ljava/lang/String;)V").unwrap(),
            "Java_pkg_Native_convert__Ljava_lang_String_2"
        );
    }
}
