//! Pure fallback for Wine's conventional host-root mapping.
use std::path::PathBuf;

pub fn unix_to_z(path: &str) -> Option<PathBuf> {
    if !path.starts_with('/') || path.contains('\0') { return None; }
    Some(PathBuf::from(format!("Z:{}", path.replace('/', "\\"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_absolute_host_paths_without_shell_interpolation() {
        assert_eq!(unix_to_z("/home/a b/music's/$song").unwrap(),
                   PathBuf::from("Z:\\home\\a b\\music's\\$song"));
        assert_eq!(unix_to_z("/").unwrap(), PathBuf::from("Z:\\"));
    }

    #[test]
    fn rejects_relative_or_nul_paths() {
        for path in ["", "home/a", "C:\\x", "/a\0b"] {
            assert!(unix_to_z(path).is_none());
        }
    }
}
