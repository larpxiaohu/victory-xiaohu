//! Single source of truth for the Xiaohu release version, read at compile time
//! from the repository root `VERSION` file.

use std::sync::OnceLock;

/// Release version string (for example `"3.1.1"`), trimmed from the root `VERSION` file.
pub const VERSION: &str = include_str!("../../../VERSION").trim_ascii();

/// Display tag with a leading `v` (for example `"v3.1.1"`).
pub fn vtag() -> &'static str {
    static TAG: OnceLock<String> = OnceLock::new();
    TAG.get_or_init(|| format!("v{VERSION}")).as_str()
}

/// Full display name (for example `"Xiaohu v3.1.1"`).
pub fn brand() -> &'static str {
    static BRAND: OnceLock<String> = OnceLock::new();
    BRAND.get_or_init(|| format!("Xiaohu v{VERSION}")).as_str()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn version_constant_matches_root_version_file() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("crates/xiaohu-core has repository root two levels up");
        let file = std::fs::read_to_string(root.join("VERSION"))
            .expect("root VERSION file must exist");
        let expected = file.trim();
        assert!(!expected.is_empty(), "root VERSION file must not be empty");
        assert_eq!(VERSION, expected);
        assert_eq!(vtag(), format!("v{expected}"));
        assert_eq!(brand(), format!("Xiaohu v{expected}"));
        let parts: Vec<&str> = VERSION.split('.').collect();
        assert_eq!(parts.len(), 3, "VERSION must be major.minor.patch: {VERSION:?}");
        assert!(
            parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())),
            "VERSION parts must be ASCII digits: {VERSION:?}"
        );
    }
}
