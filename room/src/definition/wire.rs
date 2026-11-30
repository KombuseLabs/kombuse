//! The names room writes on records and in definition files, and the names
//! of kai, where this code started, which readers keep accepting so that
//! existing definitions, catalog texts, prepared copies and clients stay valid.
//!
//! Not renamed, ever: the source revision's domain separator
//! (`kai-environment-sources/1`), since every revision would change.

/// Supported field semantics written on resolved records.
pub const SUPPORT_PROFILE: &str = "room-devcontainer/1";
/// The same profile under its first name, still accepted.
pub const LEGACY_SUPPORT_PROFILE: &str = "kai-devcontainer/1";
/// The composition namespace in `customizations` that new files use.
pub const NAMESPACE: &str = "room";
/// The namespace of existing files, still read.
pub const LEGACY_NAMESPACE: &str = "kai";

/// The record format `room-environment-<name>/1`, which room writes.
pub fn format(name: &str) -> String {
    format!("room-environment-{name}/1")
}

/// Whether `value` is the record format `<name>` under either name.
pub fn is_format(value: &str, name: &str) -> bool {
    value == format(name) || value == format!("kai-environment-{name}/1")
}

/// Whether `value` names the supported profile under either name.
pub fn is_support_profile(value: &str) -> bool {
    value == SUPPORT_PROFILE || value == LEGACY_SUPPORT_PROFILE
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn both_names_are_read_and_the_new_one_is_written() {
        assert_eq!(format("prepared"), "room-environment-prepared/1");
        assert!(is_format("kai-environment-prepared/1", "prepared"));
        assert!(is_format("room-environment-prepared/1", "prepared"));
        assert!(!is_format("room-environment-list/1", "prepared"));
        assert!(is_support_profile("kai-devcontainer/1"));
        assert!(is_support_profile(SUPPORT_PROFILE));
    }
}
