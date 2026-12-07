pub fn stride_runtime_version() -> &'static str {
    "0.52.0-stride"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_runtime_version() {
        assert_eq!(stride_runtime_version(), "0.52.0-stride");
    }
}
