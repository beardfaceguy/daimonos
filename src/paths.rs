//! Process-level path resolution shared by configuration and runtimes.

use std::path::PathBuf;

/// User home directory from `$HOME`. Resolve it only here: a unit test then
/// gets the home of the test run, not the real one (vikunja #1619).
#[cfg(not(test))]
pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

#[cfg(test)]
pub(crate) fn home_dir() -> Option<PathBuf> {
    Some(crate::test_support::home().to_path_buf())
}

/// Base state directory: `$XDG_STATE_HOME`, else `$HOME/.local/state`. A unit
/// test ignores the variable, because it names a real directory.
pub(crate) fn state_home() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .filter(|_| !cfg!(test))
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".local/state")))
}

/// Base configuration directory: `$XDG_CONFIG_HOME`, else `$HOME/.config`.
pub(crate) fn config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".config")))
}

/// Expand a leading `~/` using the shared home-directory resolution.
pub(crate) fn expand_tilde(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home_dir()
            .map(|home| home.join(rest))
            .unwrap_or_else(|| PathBuf::from(path)),
        None => PathBuf::from(path),
    }
}

/// Global Daimonos state directory. Uses `~/.daimonos`, with a per-user temp
/// fallback when HOME is unavailable so evidence stores are never put inside
/// the workspace they fingerprint.
pub(crate) fn state_dir() -> PathBuf {
    if let Some(home) = home_dir() {
        return home.join(".daimonos");
    }
    let user = std::env::var("UID")
        .ok()
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| "unknown".to_string());
    // The per-process suffix avoids sharing a predictable directory when the
    // platform exposes neither UID nor USER. Evidence state is ephemeral.
    std::env::temp_dir().join(format!("daimonos-{user}-{}", std::process::id()))
}

/// Canonical durable store shared by ACP and daemon-owned agent sessions.
pub(crate) fn agent_sessions_dir() -> Option<PathBuf> {
    home_dir().map(|home| home.join(".daimonos").join("acp-sessions"))
}

/// Durable store of named one-shot `agent` sessions (ADR-036). Separate from
/// the chat store, so `chat --resume` cannot continue one with compaction or
/// another model.
pub(crate) fn oneshot_sessions_dir() -> Option<PathBuf> {
    home_dir().map(|home| home.join(".daimonos").join("oneshot-sessions"))
}

/// Durable store owned exclusively by the interactive session daemon.
pub(crate) fn daemon_sessions_dir() -> Option<PathBuf> {
    home_dir().map(|home| home.join(".daimonos").join("daemon-sessions"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Vikunja #1619: `cargo test` wrote to the `~/.daimonos` of the developer.
    #[test]
    fn unit_tests_keep_their_state_out_of_the_real_home() {
        let home = home_dir().unwrap();
        assert_ne!(
            Some(home.clone()),
            std::env::var_os("HOME").map(PathBuf::from)
        );
        let cfg = crate::config::Config::default();
        for path in [
            state_dir(),
            agent_sessions_dir().unwrap(),
            oneshot_sessions_dir().unwrap(),
            daemon_sessions_dir().unwrap(),
            cfg.analytics.resolved_db_path(),
            cfg.coordination.resolved_db_dir(),
            cfg.logging.resolved_directory(),
            crate::managed_process::artifact_directory(&cfg.process),
        ] {
            assert!(
                path.starts_with(&home),
                "{} is not in the test home",
                path.display()
            );
        }
    }

    #[test]
    fn path_without_tilde_is_unchanged() {
        assert_eq!(expand_tilde("/tmp/file"), PathBuf::from("/tmp/file"));
        assert_eq!(
            expand_tilde("relative/file"),
            PathBuf::from("relative/file")
        );
    }

    #[test]
    fn tilde_path_uses_shared_home() {
        if let Some(home) = home_dir() {
            assert_eq!(expand_tilde("~/file"), home.join("file"));
        }
    }

    #[test]
    fn agent_sessions_share_one_canonical_store() {
        if let Some(home) = home_dir() {
            assert_eq!(
                agent_sessions_dir(),
                Some(home.join(".daimonos").join("acp-sessions"))
            );
        }
    }

    #[test]
    fn daemon_sessions_use_an_exclusive_store() {
        if let Some(home) = home_dir() {
            assert_eq!(
                daemon_sessions_dir(),
                Some(home.join(".daimonos").join("daemon-sessions"))
            );
            assert_ne!(daemon_sessions_dir(), agent_sessions_dir());
        }
    }
}
