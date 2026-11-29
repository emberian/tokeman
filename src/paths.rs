//! Every location tokeman reads or writes, in one place.
//!
//! Config (`$XDG_CONFIG_HOME/tokeman`, default `~/.config/tokeman`) holds the
//! account file and every piece of daemon state, because all of it derives
//! from credentials. Data (`$XDG_DATA_HOME/tokeman`) holds the probe history.

use std::path::PathBuf;

/// Where every location resolves in a unit test: a home that does not
/// exist, whatever the environment says. A test that needs a file passes its
/// own path; one that forgets fails to open this instead of reading or
/// writing the user's files.
#[cfg(test)]
pub(crate) const TEST_HOME: &str = "/nonexistent/tokeman-test-home";

/// The user's home directory. Every module asks here, so a unit test never
/// learns the real one. Inside a `tokeman agy run` session, `HOME` is that
/// account's directory under [`agy_homes`] and `TOKEMAN_REAL_HOME` carries
/// the user's own.
#[cfg(not(test))]
pub fn home() -> PathBuf {
    resolve_home(
        std::env::var_os("TOKEMAN_REAL_HOME").as_deref(),
        dirs::home_dir(),
    )
}

fn resolve_home(real_home: Option<&std::ffi::OsStr>, detected: Option<PathBuf>) -> PathBuf {
    real_home
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or(detected)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(not(test))]
fn non_empty_abs_env(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

#[cfg(test)]
pub fn home() -> PathBuf {
    PathBuf::from(TEST_HOME)
}

/// The platform's per-user configuration directory (`~/Library/Application
/// Support` on macOS, `$XDG_CONFIG_HOME` or `~/.config` elsewhere), where
/// other applications keep their state.
#[cfg(not(test))]
pub fn platform_config_dir() -> Option<PathBuf> {
    if let Some(real_home) = non_empty_abs_env("TOKEMAN_REAL_HOME") {
        #[cfg(target_os = "macos")]
        {
            return Some(real_home.join("Library/Application Support"));
        }
        #[cfg(not(target_os = "macos"))]
        {
            return non_empty_abs_env("XDG_CONFIG_HOME")
                .or_else(|| Some(real_home.join(".config")));
        }
    }
    dirs::config_dir()
}

#[cfg(test)]
pub fn platform_config_dir() -> Option<PathBuf> {
    Some(home().join("platform-config"))
}

#[cfg(not(test))]
fn xdg(var: &str, default: &str) -> PathBuf {
    non_empty_abs_env(var)
        .unwrap_or_else(|| home().join(default))
        .join("tokeman")
}

#[cfg(test)]
fn xdg(_var: &str, default: &str) -> PathBuf {
    home().join(default).join("tokeman")
}

pub fn config_dir() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config")
}

pub fn data_dir() -> PathBuf {
    xdg("XDG_DATA_HOME", ".local/share")
}

pub fn cache_dir() -> PathBuf {
    xdg("XDG_CACHE_HOME", ".cache")
}

/// Whether `path` lives inside one of tokeman's own private trees (`config`,
/// `data`, or `cache`), whose directories are always kept `0700`.
pub fn is_private_dir(path: &std::path::Path) -> bool {
    path.starts_with(config_dir()) || path.starts_with(data_dir()) || path.starts_with(cache_dir())
}

/// `tokens.toml`: accounts, launch settings, policy, Codex profiles.
pub fn accounts_file() -> PathBuf {
    config_dir().join("tokens.toml")
}

pub fn accounts_lock() -> PathBuf {
    config_dir().join("tokens.lock")
}

/// Which credential settings.json offered, and when (JSONL of fingerprints).
pub fn credential_history() -> PathBuf {
    config_dir().join("claude-credential-history.jsonl")
}

/// Sessions bound by the SessionStart hook and the limits seen in their transcripts.
pub fn admission_state() -> PathBuf {
    config_dir().join("claude-admission-state.json")
}

pub fn admission_lock() -> PathBuf {
    config_dir().join("claude-admission-state.lock")
}

/// Held by the daemon for as long as it runs; whether it is held is how a
/// surface knows the background service is alive.
pub fn daemon_lock() -> PathBuf {
    config_dir().join("daemon.lock")
}

/// Serializes every change to Claude's settings and to rotation state.
pub fn rotation_lock() -> PathBuf {
    config_dir().join("claude-rotate.lock")
}

/// Serializes redeeming Claude refresh tokens, which are single-use.
pub fn refresh_lock() -> PathBuf {
    config_dir().join("claude-refresh.lock")
}

/// Present while rotation is paused.
pub fn pause_marker() -> PathBuf {
    config_dir().join("claude-rotate.paused")
}

pub fn cadence_state() -> PathBuf {
    config_dir().join("claude-rotate-state.json")
}

pub fn rotation_log() -> PathBuf {
    config_dir().join("claude-rotate.log")
}

pub fn launchd_log() -> PathBuf {
    config_dir().join("claude-rotate-launchd.log")
}

pub fn daemon_launcher() -> PathBuf {
    config_dir().join("launch-rotate-daemon.sh")
}

/// The /login Keychain record rotation set aside, so pause can put it back.
pub fn login_backup() -> PathBuf {
    config_dir().join("claude-login-keychain-backup.json")
}

/// Cached `/api/oauth/usage` answers and their backoff.
pub fn profile_cache() -> PathBuf {
    config_dir().join("claude-profile-reads.json")
}

pub fn profile_cache_lock() -> PathBuf {
    config_dir().join("claude-profile-reads.lock")
}

/// Antigravity access tokens tokeman minted from its own refresh tokens;
/// written only by `providers::antigravity`.
pub fn antigravity_tokens() -> PathBuf {
    config_dir().join("antigravity-access-tokens.json")
}

pub fn antigravity_tokens_lock() -> PathBuf {
    config_dir().join("antigravity-access-tokens.lock")
}

/// Reset claims (Claude grants, Codex credits) sent without a definite
/// answer; written only by `claims`.
pub fn claims_journal() -> PathBuf {
    config_dir().join("claims.json")
}

/// The unrecognised items the daemon has logged; written only by `drift`.
pub fn drift_ledger() -> PathBuf {
    config_dir().join("drift.json")
}

pub fn drift_lock() -> PathBuf {
    config_dir().join("drift.lock")
}

/// Which attention items the daemon has notified; written only by
/// `daemon::notify`.
pub fn notified_ledger() -> PathBuf {
    config_dir().join("notified.json")
}

pub fn claims_lock() -> PathBuf {
    config_dir().join("claims.lock")
}

/// Where 0.3.x kept pending Codex credit claims; read by `claims`, never written.
pub fn legacy_codex_reset_journal() -> PathBuf {
    config_dir().join("codex-reset-pending.json")
}

/// Where 0.3.x kept pending Claude grant claims, one file per account; read
/// by `claims`, never written.
pub fn legacy_reset_claims_dir() -> PathBuf {
    config_dir().join("reset-claims")
}

/// The seats tokeman pushed to running Codexes and when each token expires;
/// written only by `codex::seats`.
pub fn codex_seats() -> PathBuf {
    config_dir().join("codex-seats.json")
}

pub fn codex_seats_lock() -> PathBuf {
    config_dir().join("codex-seats.lock")
}

/// Every move of a running Codex between accounts (JSONL); written only by
/// `codex::mover`.
pub fn codex_moves() -> PathBuf {
    config_dir().join("codex-moves.jsonl")
}

pub fn codex_moves_lock() -> PathBuf {
    config_dir().join("codex-moves.lock")
}

/// The agy Keychain value the last `tokeman agy use` replaced (0600).
pub fn agy_login_backup() -> PathBuf {
    config_dir().join("agy-login-backup.json")
}

/// Serializes seatings of the agy login.
pub fn agy_seat_lock() -> PathBuf {
    config_dir().join("agy-seat.lock")
}

/// `tokeman agy run`'s per-account homes (0700), one directory per account:
/// that account's agy token file, conversations and logs, and links into the
/// real home. Written only by `providers::antigravity::run`.
pub fn agy_homes() -> PathBuf {
    data_dir().join("agy-homes")
}

/// `tokeman claude run`'s per-account config directories (0700), one directory
/// per account: its own `settings.json` carrying that account's credential, and
/// links to shared entries in `~/.claude`. Written only by `claude::run`.
pub fn claude_homes() -> PathBuf {
    data_dir().join("claude-homes")
}

pub fn snapshots_db() -> PathBuf {
    data_dir().join("snapshots.db")
}

pub fn default_chart() -> PathBuf {
    cache_dir().join("chart.png")
}

pub const LAUNCH_AGENT_LABEL: &str = "com.ember.tokeman-claude-rotate";

pub fn launch_agent_plist() -> PathBuf {
    home()
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCH_AGENT_LABEL}.plist"))
}

pub fn claude_dir() -> PathBuf {
    home().join(".claude")
}

/// `~/.claude/settings.json`, or `$CLAUDE_SETTINGS` for tests and odd layouts.
#[cfg(not(test))]
pub fn claude_settings() -> PathBuf {
    non_empty_abs_env("CLAUDE_SETTINGS").unwrap_or_else(|| claude_dir().join("settings.json"))
}

#[cfg(test)]
pub fn claude_settings() -> PathBuf {
    claude_dir().join("settings.json")
}

/// Expand `~` or a leading `~/` to the home directory.
pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        return home();
    }
    match path.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None => PathBuf::from(path),
    }
}

/// The inverse of [`expand_tilde`], for display and for portable config values.
pub fn tilde(path: &std::path::Path) -> String {
    let display = path.display().to_string();
    let home_raw = home().display().to_string();
    let home = if home_raw.len() > 1 {
        home_raw.trim_end_matches('/')
    } else {
        home_raw.as_str()
    };
    if home == "/" {
        return display;
    }
    match display.strip_prefix(home) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("~{rest}"),
        _ => display,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_location_of_a_test_run_is_under_a_home_that_does_not_exist() {
        let home = std::path::Path::new(TEST_HOME);
        assert!(!home.exists());
        for path in [
            accounts_file(),
            profile_cache(),
            claims_journal(),
            rotation_log(),
            codex_moves(),
            snapshots_db(),
            agy_homes(),
            default_chart(),
            launch_agent_plist(),
            claude_settings(),
            expand_tilde("~/x"),
            super::home(),
            platform_config_dir().unwrap(),
        ] {
            assert!(
                path.starts_with(home),
                "{} is outside the test home",
                path.display()
            );
        }
        assert_eq!(tilde(&home.join(".codex")), "~/.codex");
        assert_eq!(tilde(home), "~");
        assert_eq!(expand_tilde("~"), home);
    }

    #[test]
    fn real_home_overrides_a_per_account_home_only_when_absolute() {
        use std::ffi::OsStr;
        let detected = || Some(PathBuf::from("/local/agy-homes/b@example.com"));
        assert_eq!(
            resolve_home(Some(OsStr::new("/Users/real")), detected()),
            PathBuf::from("/Users/real")
        );
        for ignored in [None, Some(OsStr::new("")), Some(OsStr::new("relative/dir"))] {
            assert_eq!(
                resolve_home(ignored, detected()),
                PathBuf::from("/local/agy-homes/b@example.com")
            );
        }
        assert_eq!(resolve_home(None, None), PathBuf::from("."));
    }
}
