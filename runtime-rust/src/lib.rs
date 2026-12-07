pub use stride_dex_inspector as inspector;
pub use stride_dex_runtime as runtime;

pub fn version() -> &'static str {
    "0.1.0"
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_library_version() {
        assert_eq!(super::version(), "0.1.0");
    }
}
