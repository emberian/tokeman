//! `tokeman claude run <name> [args]...`: start a `claude` process pinned to one
//! account, side by side with the global rotated default.
//!
//! Because Claude Code reloads `~/.claude/settings.json`'s `env` block whenever
//! the background rotation daemon rewrites it, env variables alone do not keep
//! a process on an explicit account unless its `CLAUDE_CONFIG_DIR` points at an
//! isolated config home with its own `settings.json`. Each account gets a `0700`
//! directory under [`paths::claude_homes`] holding its own `settings.json` and
//! symlinks to the user's shared `~/.claude` resources (`CLAUDE.md`, `skills`,
//! `commands`, `agents`, `projects`, `plugins`).
//!
//! The same reload is how a pinned session outlives its token. A login's
//! access token lasts eight hours and is revoked when the login is renewed;
//! the session sends whatever its home's `settings.json` offers, in
//! preference to the token it was started with, and waits
//! [`WAIT_401_MS`] on a refusal for the file to offer another. So the home
//! is re-offered the account's current credential after every renewal and
//! on every wake of the service ([`reoffer`]).

use std::path::Path;

use anyhow::{Context, Result};

use super::settings::{self, ACCOUNT, OAUTH_SCOPES, OAUTH_TOKEN, Settings, WAIT_401, WAIT_401_MS};
use crate::account::{Account, Credential, Fleet};
use crate::daemon;
use crate::daemon::lock::RotationLock;
use crate::fs::set_mode;
use crate::history::EventKind;
use crate::launch::Launch;
use crate::paths;
use crate::quota::Service;

/// Entries of `~/.claude` linked into each per-account `CLAUDE_CONFIG_DIR` when
/// present so skills, commands, project memory and user rules stay visible.
const SHARED: &[&str] = &[
    "CLAUDE.md",
    "skills",
    "commands",
    "agents",
    "projects",
    "plugins",
    "keybindings.json",
];

/// Filesystem-safe directory name for `account` under [`paths::claude_homes`].
pub fn home_name(account: &str) -> String {
    account
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "@.+-_".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_start_matches('.')
        .to_owned()
}

/// Remove `--model <m>` or `--model=<m>` from `base` when `extra` specifies its own.
fn strip_conflicting_model(base: &[String], extra: &[String]) -> Vec<String> {
    let extra_sets_model = extra
        .iter()
        .any(|arg| arg == "--model" || arg.starts_with("--model="));
    if !extra_sets_model {
        return base.to_vec();
    }
    let mut out = Vec::with_capacity(base.len());
    let mut skip_next = false;
    for arg in base {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == "--model" {
            skip_next = true;
            continue;
        }
        if arg.starts_with("--model=") {
            continue;
        }
        out.push(arg.clone());
    }
    out
}

fn explicit_model(args: &[String]) -> Option<&str> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--model" {
            return iter.next().map(String::as_str);
        }
        if let Some(val) = arg.strip_prefix("--model=") {
            return Some(val);
        }
    }
    None
}

/// Materialize `account`'s isolated `CLAUDE_CONFIG_DIR` at `home_dir`, seeded from
/// `real_claude_dir`, and build the [`Launch`] that seats the child on `account`.
pub fn prepare_in(
    fleet: &Fleet,
    account: &Account,
    now_ms: i64,
    real_claude_dir: &Path,
    homes_root: &Path,
    extra_args: Vec<String>,
) -> Result<Launch> {
    let home = homes_root.join(home_name(&account.name));
    std::fs::create_dir_all(&home)
        .with_context(|| format!("failed to create {}", home.display()))?;
    set_mode(&home, 0o700)?;

    #[cfg(unix)]
    for entry in SHARED {
        let src = real_claude_dir.join(entry);
        let dst = home.join(entry);
        if src.exists() && std::fs::symlink_metadata(&dst).is_err() {
            let _ = std::os::unix::fs::symlink(&src, &dst);
        }
    }

    let base_settings_path = real_claude_dir.join("settings.json");
    let mut settings: Settings = settings::load_from(&base_settings_path).unwrap_or_default();
    settings::clear(&mut settings);
    if let Some(m) = explicit_model(&extra_args) {
        settings.insert("model".into(), serde_json::Value::String(m.to_owned()));
    }
    settings::install(&mut settings, account, now_ms, EventKind::Activate)?;
    settings::save_to(&home.join("settings.json"), &settings)?;

    let credential = account.credential(now_ms).with_context(|| {
        format!(
            "{} has no usable credential; run `tokeman claude login {}`",
            account.name, account.name
        )
    })?;

    let (binary, _) = fleet.launch.command(std::iter::empty::<String>());
    let mut args = strip_conflicting_model(&fleet.launch.launch_args, &extra_args);
    args.extend(extra_args);
    const SKIP: &str = "--dangerously-skip-permissions";
    if fleet.launch.dangerous_mode && !args.iter().any(|arg| arg == SKIP) {
        args.push(SKIP.into());
    }

    let mut launch = Launch::new(Service::Claude, &account.name, None, binary, args)
        .unset("ANTHROPIC_API_KEY")
        .unset("ANTHROPIC_AUTH_TOKEN")
        .unset(OAUTH_SCOPES)
        .set("CLAUDE_CONFIG_DIR", home.into_os_string())
        .set(ACCOUNT, account.name.clone())
        .set(WAIT_401, WAIT_401_MS)
        .set_secret(OAUTH_TOKEN, credential.value());

    if let Credential::Login { scopes, .. } = credential
        && !scopes.is_empty()
    {
        launch = launch.set(OAUTH_SCOPES, scopes.join(" "));
    }
    Ok(launch)
}

/// A pinned home that was pointed at its account's current credential, or
/// why it could not be.
pub type Reoffered = (String, Result<EventKind>);

/// The pinned home of `account` when it does not offer the account's
/// current credential: its `settings.json`, what that holds, and why it
/// needs rewriting. `None` for an account that was never pinned, one that is
/// idle (nothing is renewed or sent for it), and one with nothing to offer.
fn stale_home(
    account: &Account,
    homes_root: &Path,
    now_ms: i64,
) -> Option<(std::path::PathBuf, Result<(Settings, EventKind)>)> {
    if account.is_idle() {
        return None;
    }
    let path = homes_root
        .join(home_name(&account.name))
        .join("settings.json");
    if !path.is_file() {
        return None;
    }
    let stale = settings::load_from(&path).map(|settings| {
        settings::reinstall_reason(&settings, account, now_ms).map(|kind| (settings, kind))
    });
    match stale {
        Ok(None) => None,
        Ok(Some(found)) => Some((path, Ok(found))),
        Err(error) => Some((path, Err(error))),
    }
}

/// Whether any pinned home under `homes_root` is behind its account in
/// `fleet`. Reads only; the service asks this before taking the lock.
pub fn any_stale_in(fleet: &Fleet, homes_root: &Path, now_ms: i64) -> bool {
    fleet
        .accounts
        .iter()
        .any(|account| stale_home(account, homes_root, now_ms).is_some())
}

/// Point the pinned home of `only` (every account's, when `None`) at its
/// account's current credential, keeping everything else in its
/// `settings.json`. A session running on that home sends the new credential
/// from its next request.
///
/// The caller holds the rotation lock and read `fleet` under it: a home
/// written from an account file read before a renewal would offer the
/// revoked token again.
pub fn reoffer_in(
    fleet: &Fleet,
    only: Option<&str>,
    homes_root: &Path,
    now_ms: i64,
) -> Vec<Reoffered> {
    fleet
        .accounts
        .iter()
        .filter(|account| only.is_none_or(|name| account.name == name))
        .filter_map(|account| {
            let (path, stale) = stale_home(account, homes_root, now_ms)?;
            let outcome = stale.and_then(|(mut settings, kind)| {
                settings::install(&mut settings, account, now_ms, kind)?;
                settings::save_to(&path, &settings)?;
                Ok(kind)
            });
            Some((account.name.clone(), outcome))
        })
        .collect()
}

/// One log line for a home [`reoffer_in`] visited.
pub fn describe_reoffer(fleet: &Fleet, (name, outcome): &Reoffered, now_ms: i64) -> String {
    match outcome {
        Ok(kind) => format!(
            "{}: the pinned home of {name} now offers {}",
            kind.label(),
            fleet.account(name).map_or_else(
                || "nothing".to_owned(),
                |account| settings::describe_credential(account, now_ms)
            )
        ),
        Err(error) => format!(
            "ERROR could not re-offer {name}'s credential to its pinned home; its `tokeman claude run` sessions are refused once their token is: {error:#}"
        ),
    }
}

/// Catch every pinned home up with its account, when one is behind: after a
/// login, a renewal made by another build, or a write that failed. Returns
/// the lines to log. `fleet` is only the hint that there is work; the write
/// is made from the account file as it is once the rotation lock is held.
pub fn reoffer(fleet: &Fleet) -> Result<Vec<String>> {
    let homes = paths::claude_homes();
    if !any_stale_in(fleet, &homes, chrono::Utc::now().timestamp_millis()) {
        return Ok(Vec::new());
    }
    let _rotation = RotationLock::acquire()?;
    let fleet = Fleet::load()?;
    let now_ms = chrono::Utc::now().timestamp_millis();
    Ok(reoffer_in(&fleet, None, &homes, now_ms)
        .iter()
        .map(|reoffered| describe_reoffer(&fleet, reoffered, now_ms))
        .collect())
}

/// Refresh `name` if due, prepare its isolated config home, and return the [`Launch`].
pub async fn prepare(name: &str, extra_args: Vec<String>) -> Result<Launch> {
    if let Some(idle) = Fleet::load()?
        .account(name)
        .and_then(|account| account.idle.clone())
    {
        anyhow::bail!(
            "{name} is idle ({}); `tokeman claude wake {name}` to use it again",
            idle.reason
        );
    }
    // The stored grant may still be good, so a failed renewal is reported
    // and the launch goes ahead on it.
    match daemon::refresh::refresh_if_due(name).await {
        Ok(summary) => {
            for (account, reason) in summary
                .permanent_failures
                .iter()
                .chain(&summary.transient_failures)
            {
                crate::notice::notice(&format!("could not renew {account}'s login: {reason}"));
            }
        }
        Err(error) => crate::notice::notice(&format!("could not renew {name}'s login: {error:#}")),
    }
    // Read and write under the lock a renewal re-offers under, so the home
    // never ends up on a token read just before a renewal replaced it.
    let _rotation = RotationLock::acquire()?;
    let fleet = Fleet::load()?;
    let account = fleet
        .account(name)
        .with_context(|| format!("account '{name}' is not configured"))?;
    let now_ms = chrono::Utc::now().timestamp_millis();
    prepare_in(
        &fleet,
        account,
        now_ms,
        &paths::claude_dir(),
        &paths::claude_homes(),
        extra_args,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolated_run_writes_per_account_settings_without_touching_global() {
        let dir = tempfile::tempdir().unwrap();
        let real_claude = dir.path().join("real-claude");
        let homes = dir.path().join("homes");
        std::fs::create_dir_all(&real_claude).unwrap();
        std::fs::write(
            real_claude.join("settings.json"),
            r#"{"model":"claude-fable-5-2","env":{"TOKEMAN_ACCOUNT":"bobb@ember.software","CLAUDE_CODE_OAUTH_TOKEN":"sk-bobb"}}"#,
        )
        .unwrap();
        std::fs::write(real_claude.join("CLAUDE.md"), "# rules\n").unwrap();

        let mut fleet = Fleet::default();
        fleet.launch.launch_args = vec!["--model".into(), "claude-fable-5-2".into()];
        fleet.add_setup_key("tobb@ember.software", "sk-tobb-token".into());
        let account = fleet.account("tobb@ember.software").unwrap();
        let launch = prepare_in(
            &fleet,
            account,
            1_500_000,
            &real_claude,
            &homes,
            vec!["-p".into(), "--model".into(), "claude-opus-5-5".into()],
        )
        .unwrap();

        // Global settings.json stays on bobb@ember.software.
        let global = settings::load_from(&real_claude.join("settings.json")).unwrap();
        assert_eq!(settings::env(&global, ACCOUNT), Some("bobb@ember.software"));

        // Isolated settings.json carries tobb@ember.software and updated model.
        let isolated_dir = homes.join("tobb@ember.software");
        let isolated = settings::load_from(&isolated_dir.join("settings.json")).unwrap();
        assert_eq!(
            settings::env(&isolated, ACCOUNT),
            Some("tobb@ember.software")
        );
        assert_eq!(settings::configured_token(&isolated), Some("sk-tobb-token"));
        assert_eq!(settings::target_model(&isolated), Some("claude-opus-5-5"));
        assert!(isolated_dir.join("CLAUDE.md").exists());

        // Conflicting --model from launch_args was stripped in favor of explicit --model.
        assert_eq!(launch.args(), ["-p", "--model", "claude-opus-5-5"]);
    }

    use crate::testing::{HOUR_MS, login_account, setup_account};

    /// A fleet of `accounts`, each pinned as a launch pins it; returns the
    /// homes directory (keep the guard) and the fleet.
    fn pinned(accounts: Vec<Account>, now_ms: i64) -> (tempfile::TempDir, Fleet) {
        let dir = tempfile::tempdir().unwrap();
        let fleet = Fleet {
            accounts,
            ..Fleet::default()
        };
        for account in &fleet.accounts {
            prepare_in(
                &fleet,
                account,
                now_ms,
                &dir.path().join("no-claude-dir"),
                dir.path(),
                Vec::new(),
            )
            .unwrap();
        }
        (dir, fleet)
    }

    fn offered(homes: &Path, name: &str) -> Option<String> {
        let settings = settings::load_from(&homes.join(name).join("settings.json")).unwrap();
        settings::configured_token(&settings).map(str::to_owned)
    }

    fn renew(fleet: &mut Fleet, name: &str, token: &str, now_ms: i64) {
        fleet.account_mut(name).unwrap().apply_grant(
            crate::account::Grant {
                access_token: token.into(),
                expires_at: Some(now_ms + 8 * HOUR_MS),
                ..Default::default()
            },
            now_ms,
        );
    }

    #[test]
    fn a_pinned_home_follows_its_account_and_only_its_account() {
        let now_ms = 100 * HOUR_MS;
        let (homes, mut fleet) = pinned(
            vec![
                login_account("a@x", now_ms + HOUR_MS),
                login_account("b@x", now_ms + HOUR_MS),
            ],
            now_ms,
        );
        fleet.accounts.push(login_account("never-run@x", now_ms));
        assert!(!any_stale_in(&fleet, homes.path(), now_ms));
        assert!(reoffer_in(&fleet, None, homes.path(), now_ms).is_empty());

        renew(&mut fleet, "a@x", "sk-ant-oat01-a2", now_ms);
        renew(&mut fleet, "b@x", "sk-ant-oat01-b2", now_ms);
        renew(&mut fleet, "never-run@x", "sk-ant-oat01-n2", now_ms);
        assert!(any_stale_in(&fleet, homes.path(), now_ms));

        // One account's renewal re-offers that account's home.
        let done = reoffer_in(&fleet, Some("a@x"), homes.path(), now_ms);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].0, "a@x");
        assert_eq!(*done[0].1.as_ref().unwrap(), EventKind::Refresh);
        assert_eq!(
            offered(homes.path(), "a@x").as_deref(),
            Some("sk-ant-oat01-a2")
        );
        assert_eq!(
            offered(homes.path(), "b@x").as_deref(),
            Some("sk-ant-oat01-access-b@x")
        );

        // The catch-up takes the rest, and makes no home for an account
        // nobody ran.
        let done = reoffer_in(&fleet, None, homes.path(), now_ms);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].0, "b@x");
        assert_eq!(
            offered(homes.path(), "b@x").as_deref(),
            Some("sk-ant-oat01-b2")
        );
        assert!(!homes.path().join("never-run@x").exists());
        assert!(!any_stale_in(&fleet, homes.path(), now_ms));
    }

    #[test]
    fn a_home_that_cannot_be_read_is_reported_and_the_others_still_follow() {
        let now_ms = 100 * HOUR_MS;
        let (homes, mut fleet) = pinned(
            vec![
                login_account("broken@x", now_ms + HOUR_MS),
                login_account("fine@x", now_ms + HOUR_MS),
                login_account("idle@x", now_ms + HOUR_MS),
                setup_account("setup@x"),
            ],
            now_ms,
        );
        let broken = homes.path().join("broken@x/settings.json");
        std::fs::write(&broken, "{ not json").unwrap();
        for name in ["broken@x", "fine@x", "idle@x"] {
            renew(&mut fleet, name, &format!("sk-ant-oat01-{name}-2"), now_ms);
        }
        fleet.account_mut("idle@x").unwrap().idle = Some(crate::account::Idle {
            reason: "not paid for".into(),
            since: 0,
        });

        let done = reoffer_in(&fleet, None, homes.path(), now_ms);
        let names: Vec<&str> = done.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["broken@x", "fine@x"]);
        assert!(done[0].1.is_err());
        assert!(describe_reoffer(&fleet, &done[0], now_ms).starts_with("ERROR "));
        assert_eq!(std::fs::read_to_string(&broken).unwrap(), "{ not json");
        assert_eq!(
            offered(homes.path(), "fine@x").as_deref(),
            Some("sk-ant-oat01-fine@x-2")
        );
        assert_eq!(
            describe_reoffer(&fleet, &done[1], now_ms),
            "refresh: the pinned home of fine@x now offers a full-scope login token (valid 480m)"
        );
        // Nothing is renewed or sent for an idle account, and a setup key
        // does not change.
        assert_eq!(
            offered(homes.path(), "idle@x").as_deref(),
            Some("sk-ant-oat01-access-idle@x")
        );
        assert_eq!(
            offered(homes.path(), "setup@x").as_deref(),
            Some("sk-ant-oat01-setup-setup@x")
        );
    }
}
