//! Compatibility with the old name, amux: `AMUX_*` env vars and the
//! `~/.config/amux` config dir still work for now. Only reads fall back;
//! panes get `PERCH_*` and settings are saved to the new dir.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Once;

const NEW: &str = "PERCH_";
const LEGACY: &str = "AMUX_";
const LEGACY_DIR: &str = "amux";

/// `PERCH_<name>`, or `AMUX_<name>` if that is unset.
pub fn env_var_os(name: &str) -> Option<OsString> {
    std::env::var_os(format!("{NEW}{name}")).or_else(|| std::env::var_os(format!("{LEGACY}{name}")))
}

/// Like [`env_var_os`], for values that must be UTF-8.
pub fn env_var(name: &str) -> Option<String> {
    env_var_os(name).and_then(|v| v.into_string().ok())
}

/// Both spellings of an env var, to scrub it from a child's environment.
pub fn env_names(name: &str) -> [String; 2] {
    [format!("{NEW}{name}"), format!("{LEGACY}{name}")]
}

/// The config dir to read from under `base` (e.g. ~/.config): `new` unless it
/// is missing and the legacy dir exists. Returns the dir and whether it is legacy.
pub fn read_config_dir(base: &Path, new: &Path) -> (PathBuf, bool) {
    let legacy = base.join(LEGACY_DIR);
    if !new.exists() && legacy.is_dir() {
        (legacy, true)
    } else {
        (new.to_path_buf(), false)
    }
}

/// One stderr line per process (the daemon's goes to its log).
pub fn hint_legacy_config(legacy: &Path, new: &Path) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        eprintln!(
            "perch: using legacy config {}; move it to {}",
            crate::config::shorten_path(legacy),
            crate::config::shorten_path(new)
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_config_dir_only_when_new_is_missing() {
        let base = tempfile::tempdir().unwrap();
        let new = base.path().join("perch");
        let legacy = base.path().join(LEGACY_DIR);

        // Neither exists: the new dir.
        assert_eq!(read_config_dir(base.path(), &new), (new.clone(), false));

        // Only the legacy dir exists: read from it.
        std::fs::create_dir(&legacy).unwrap();
        assert_eq!(read_config_dir(base.path(), &new), (legacy.clone(), true));

        // Both exist: the new dir wins.
        std::fs::create_dir(&new).unwrap();
        assert_eq!(read_config_dir(base.path(), &new), (new.clone(), false));
    }

    #[test]
    fn env_names_cover_both_prefixes() {
        assert_eq!(env_names("SOCKET"), ["PERCH_SOCKET", "AMUX_SOCKET"]);
    }
}
