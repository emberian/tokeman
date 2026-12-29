//! `tokeman agy run`: an `agy` signed in to one account, side by side with the
//! normal login.
//!
//! `agy` keeps its login in the shared Keychain slot ([`super::seat`]) unless
//! its token storage decides on a file: it does when `SSH_TTY`, `SSH_CLIENT`
//! or `SSH_CONNECTION` is set (agy 1.5.6), and then every load, save,
//! refresh and logout goes to `$HOME/.gemini/antigravity-cli/antigravity-oauth-token`
//! and none to the Keychain. That decision runs under a 500 ms timer and
//! falls back to the Keychain when the timer wins, so the session also gets a
//! `HOME` without `Library`: there `/usr/bin/security`, which agy drives,
//! sees no login keychain, and a fallback cannot reach the slot.
//!
//! The per-account home ([`paths::agy_homes`]) holds that account's token
//! file, conversations and logs, a link to every entry of the real home but
//! `.gemini` and `Library` (so the commands agy runs find the user's git, ssh
//! and toolchain settings), links to what agy only reads from the real
//! `~/.gemini` ([`SHARED`]), and its own copy of the files agy writes
//! ([`SEEDED`]), taken from the real ones the first time. agy saves settings
//! by replacing the file, so a link there would follow the real settings
//! until the session's first save and then silently stop; a copy makes the
//! session's model and trust choices its own from the start and never
//! touches the normal login's. The home is refreshed on every run; only
//! links tokeman made are ever removed.
//!
//! A unified login can take precedence over the file above. Verify the
//! effective identity with agy itself before announcing or starting a run.
//!
//! A running session refreshes its access token into its own file. Google
//! does not rotate refresh tokens, so tokeman's stored grant stays valid.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::Local;
use reqwest::Client;

use super::clients::{self, ClientKind, Lookout};
use super::grant::{self, parse_cli_grant};
use super::seat::slot_values;
use crate::fs::{FileLock, read_if_present, set_mode, write_atomic};
use crate::paths;
use crate::providers::ServiceAccount;
use crate::quota::Service;

/// Entries of the real home a per-account home does not link: agy's own data
/// (the account's login lives there) and `Library` (the login keychain).
const NOT_LINKED: &[&str] = &[".gemini", "Library"];
/// What agy only reads under `~/.gemini`, linked into each per-account home
/// when it exists.
pub const SHARED: &[&str] = &[
    "GEMINI.md",
    "skills",
    "antigravity-cli/keybindings.json",
    "config/mcp_config.json",
    "config/hooks.json",
    "config/plugins",
];
/// What agy writes under `~/.gemini` (the model, trusted folders, onboarding,
/// user settings), copied into a per-account home once, when the home has none.
pub const SEEDED: &[&str] = &[
    "antigravity-cli/settings.json",
    "antigravity-cli/cache/onboarding.json",
    "config/config.json",
];
const TOKEN_FILE: &str = ".gemini/antigravity-cli/antigravity-oauth-token";

/// The directory name of `account`'s home under [`paths::agy_homes`].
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

/// An `agy` ready to start on `account`'s own home. Every run of one
/// account uses that home, whichever account the shared login holds, so the
/// conversations it starts are always found again by the next run.
#[derive(Debug)]
pub struct Launch {
    pub account: String,
    pub home: PathBuf,
    program: OsString,
    args: Vec<String>,
    env: Vec<(&'static str, OsString)>,
}

impl Launch {
    pub fn program(&self) -> &std::ffi::OsStr {
        &self.program
    }

    pub fn args(&self) -> &[String] {
        &self.args
    }

    fn command(&self) -> std::process::Command {
        let mut command = self.in_home();
        command.args(&self.args);
        command
    }

    fn in_home(&self) -> std::process::Command {
        let mut command = std::process::Command::new(&self.program);
        for (key, value) in &self.env {
            command.env(key, value);
        }
        command
    }

    /// Replace this process with `agy`, which takes over the terminal and
    /// its signals. Returns only when `agy` could not be started.
    #[cfg(unix)]
    pub fn exec(self) -> anyhow::Error {
        use std::os::unix::process::CommandExt;
        let error = self.command().exec();
        anyhow::Error::new(error)
            .context(format!("could not run {}", self.program.to_string_lossy()))
    }

    /// Run `agy` in this terminal and exit with its status.
    #[cfg(not(unix))]
    pub fn exec(self) -> anyhow::Error {
        match self.command().status() {
            Ok(status) => std::process::exit(status.code().unwrap_or(1)),
            Err(error) => anyhow::Error::new(error)
                .context(format!("could not run {}", self.program.to_string_lossy())),
        }
    }
}

/// Where a run is prepared; tests point every field at a temporary directory.
#[derive(Debug, Clone)]
struct Place {
    agy: OsString,
    token_url: String,
    homes: PathBuf,
    real_home: PathBuf,
    /// An `SSH_TTY` already in the environment, kept as it is.
    ssh_tty: Option<OsString>,
}

impl Place {
    fn live() -> Result<Self> {
        let real_home = paths::home();
        if !real_home.is_absolute() {
            bail!("no home directory");
        }
        let homes = paths::agy_homes();
        let shell_home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| real_home.clone());
        if real_home.starts_with(&homes) || shell_home.starts_with(&homes) {
            bail!(
                "this shell already runs on a per-account agy home ({}); run `tokeman agy run` from a shell on your own home",
                shell_home.display()
            );
        }
        Ok(Self {
            agy: std::env::var_os("TOKEMAN_AGY_BIN").unwrap_or_else(|| "agy".into()),
            token_url: grant::TOKEN_URL.into(),
            homes,
            real_home,
            ssh_tty: std::env::var_os("SSH_TTY").filter(|tty| !tty.is_empty()),
        })
    }
}

/// Get `agy` ready to run as `account` with `args`, on the account's own home.
pub async fn prepare(
    client: &Client,
    account: &ServiceAccount,
    args: Vec<String>,
) -> Result<Launch> {
    if !cfg!(target_os = "macos") {
        bail!(
            "`tokeman agy run` is macOS-only: elsewhere a HOME of its own does not keep agy away from the shared login"
        );
    }
    prepare_at(client, &Place::live()?, account, args).await
}

async fn prepare_at(
    client: &Client,
    place: &Place,
    account: &ServiceAccount,
    args: Vec<String>,
) -> Result<Launch> {
    if account.service != Service::Antigravity {
        bail!(
            "'{}' is a {} account; only Antigravity accounts run in agy",
            account.name,
            account.service.label()
        );
    }
    let name = home_name(&account.name);
    if name.is_empty() {
        bail!("'{}' cannot name a directory", account.name);
    }
    let home = place.homes.join(name);
    if let Some(id) = conversation_arg(&args) {
        check_conversation(place, &home, &account.name, id)?;
    }
    let refresh_token = account
        .refresh_token
        .clone()
        .filter(|token| !token.is_empty())
        .with_context(|| {
            format!(
                "'{}' has no refresh token; run `tokeman agy import` again",
                account.name
            )
        })?;
    let token_file = home.join(TOKEN_FILE);
    // A file on this grant is kept: agy refreshes its access token itself.
    let expected = [Some(account.name.as_str()), account.label.as_deref()]
        .into_iter()
        .flatten()
        .find(|name| name.contains('@'));
    let current = read_if_present(&token_file)?
        .and_then(|text| parse_cli_grant(&text).ok().flatten())
        .filter(|held| held.refresh_token.as_deref() == Some(refresh_token.as_str()))
        .filter(|held| expected.is_none_or(|email| email.eq_ignore_ascii_case(&held.name)));
    let (email, token_text) = if let Some(held) = current {
        (held.name, None)
    } else {
        let grant = grant::exchange(client, &place.token_url, &refresh_token)
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let email = grant
            .email()
            .or_else(|| expected.map(str::to_owned))
            .with_context(|| format!("Google did not say which account '{}' is", account.name))?;
        if let Some(wanted) = expected
            && !wanted.eq_ignore_ascii_case(&email)
        {
            bail!(
                "Google identified {email} for {wanted}. Check the registration with `tokeman agy login {wanted}`"
            );
        }
        let text = slot_values(&grant, &refresh_token, &email, Local::now())?.1;
        (email, Some(text))
    };
    let ssh_tty = place
        .ssh_tty
        .clone()
        .unwrap_or_else(|| OsString::from("/dev/tty"));
    let launch = Launch {
        account: account.name.clone(),
        home: home.clone(),
        program: place.agy.clone(),
        args,
        env: vec![
            ("HOME", home.into_os_string()),
            ("SSH_TTY", ssh_tty),
            (
                "TOKEMAN_REAL_HOME",
                place.real_home.clone().into_os_string(),
            ),
        ],
    };
    let place = place.clone();
    tokio::task::spawn_blocking(move || {
        furnish(&place, &launch, &email, token_text.as_deref())?;
        Ok(launch)
    })
    .await?
}

/// Where agy keeps a conversation, under a home.
fn conversation_db(home: &Path, id: &str) -> PathBuf {
    home.join(".gemini/antigravity-cli/conversations")
        .join(format!("{id}.db"))
}

/// The conversation `args` ask agy to resume: `--conversation`, `--resume`
/// or `-r`, with the id as the next argument or after `=`.
fn conversation_arg(args: &[String]) -> Option<&str> {
    const FLAGS: &[&str] = &["--conversation", "--resume", "-r"];
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            return None;
        }
        if FLAGS.contains(&arg.as_str()) {
            return args.next().map(String::as_str);
        }
        if let Some((flag, id)) = arg.split_once('=')
            && FLAGS.contains(&flag)
        {
            return Some(id);
        }
    }
    None
}

/// Refuse to resume conversation `id` on `home` when it is not there but in
/// the normal home or another account's home, and say how to resume it
/// where it is. agy would otherwise start in a home that never had it.
fn check_conversation(place: &Place, home: &Path, account: &str, id: &str) -> Result<()> {
    if id.is_empty() || id.contains(['/', '\\']) || present(&conversation_db(home, id))? {
        return Ok(());
    }
    if present(&conversation_db(&place.real_home, id))? {
        bail!(
            "conversation {id} is in agy's normal home ({}), not {account}'s; resume it with plain `agy --conversation {id}` (`tokeman agy use {account}` first to run it as {account})",
            paths::tilde(&place.real_home.join(".gemini"))
        );
    }
    if let Ok(entries) = std::fs::read_dir(&place.homes) {
        for entry in entries.flatten() {
            let other = entry.path();
            if other != home && other.is_dir() && present(&conversation_db(&other, id))? {
                bail!(
                    "conversation {id} is in the home of {}, not {account}'s; resume it with `tokeman agy run {} --conversation {id}`",
                    entry.file_name().to_string_lossy(),
                    entry.file_name().to_string_lossy()
                );
            }
        }
    }
    Ok(())
}

/// Make `home` current: owner-only directories, the links, and the token file
/// when `token_text` is given. One tokeman at a time per home.
fn furnish(place: &Place, launch: &Launch, email: &str, token_text: Option<&str>) -> Result<()> {
    let home = &launch.home;
    std::fs::create_dir_all(&place.homes)
        .with_context(|| format!("failed to create {}", place.homes.display()))?;
    set_mode(&place.homes, 0o700)?;
    let name = home.file_name().context("a home has a name")?;
    let lock = place.homes.join(format!("{}.lock", name.to_string_lossy()));
    let _lock = FileLock::acquire_announced(&lock, "another tokeman preparing this agy home")?;
    for dir in [
        home.to_path_buf(),
        home.join(".gemini"),
        home.join(".gemini/antigravity-cli"),
    ] {
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create {}", dir.display()))?;
        set_mode(&dir, 0o700)?;
    }
    link_real_home(&place.real_home, home)?;
    link_shared(&place.real_home.join(".gemini"), &home.join(".gemini"))?;
    seed_copies(&place.real_home.join(".gemini"), &home.join(".gemini"))?;
    if let Some(text) = token_text {
        write_atomic(&home.join(TOKEN_FILE), text.as_bytes(), 0o600)?;
    }
    verify_login(launch, email)
}

/// Use the same executable and environment as the real run, without passing
/// any of the user's arguments. Never echo unrecognized subprocess output.
fn login_email(launch: &Launch) -> Result<Option<String>> {
    let output = launch
        .in_home()
        .args(["login", "--status"])
        .output()
        .context("could not run `agy login --status`")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.success() {
        for line in stdout.lines().chain(stderr.lines()) {
            if let Some(email) = line
                .trim()
                .strip_prefix("Signed in as ")
                .and_then(|rest| rest.split_whitespace().next())
                .filter(|email| email.contains('@'))
            {
                return Ok(Some(email.to_owned()));
            }
        }
    } else if stderr.contains("not signed in") || stdout.contains("not signed in") {
        return Ok(None);
    }
    bail!(
        "could not verify {} with `agy login --status` ({})",
        launch.account,
        output.status
    )
}

/// agy 1.6.5 consults the unified login ahead of the private token. Leaving
/// just its marker makes agy report “not signed in”. Preserve the pair in
/// the same home, under the home lock, and require a fresh positive check.
fn verify_login(launch: &Launch, expected: &str) -> Result<()> {
    let matches = |email: &Option<String>| {
        email
            .as_ref()
            .is_some_and(|e| e.eq_ignore_ascii_case(expected))
    };
    let mut actual = login_email(launch)?;
    if matches(&actual) {
        return Ok(());
    }
    let dir = launch.home.join(".gemini/antigravity-cli");
    let files = [
        "antigravity-oauth-token-unified",
        "antigravity-oauth-token-unified-session",
    ];
    if present(&dir.join(files[0]))? || present(&dir.join(files[1]))? {
        let backup = tempfile::Builder::new()
            .prefix(".prior-login.")
            .tempdir_in(&dir)?;
        set_mode(backup.path(), 0o700)?;
        let backup = backup.keep();
        for name in files {
            let path = dir.join(name);
            if present(&path)? {
                std::fs::rename(&path, backup.join(name)).with_context(|| {
                    format!("could not move {} to {}", path.display(), backup.display())
                })?;
            }
        }
        eprintln!(
            "Saved the conflicting agy login in {}",
            paths::tilde(&backup)
        );
        actual = login_email(launch)?;
    }
    if !matches(&actual) {
        bail!(
            "refusing to start agy for {expected}: `agy login --status` reports {} in {}",
            actual.as_deref().unwrap_or("no login"),
            paths::tilde(&launch.home)
        );
    }
    Ok(())
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, link)
        .with_context(|| format!("failed to link {}", link.display()))
}

#[cfg(not(unix))]
fn symlink(_target: &Path, link: &Path) -> Result<()> {
    bail!("cannot link {} on this platform", link.display())
}

/// Whether `path` exists, without following a link.
fn present(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
    }
}

/// Link every entry of `real` but [`NOT_LINKED`] into `home`, and drop the
/// links tokeman made to entries that are gone. Anything else in `home` is
/// agy's or a tool's and stays.
fn link_real_home(real: &Path, home: &Path) -> Result<()> {
    let entries =
        std::fs::read_dir(real).with_context(|| format!("failed to list {}", real.display()))?;
    for entry in entries {
        let name = entry?.file_name();
        if NOT_LINKED.iter().any(|skip| name == **skip) {
            continue;
        }
        let link = home.join(&name);
        if !present(&link)? {
            symlink(&real.join(&name), &link)?;
        }
    }
    for entry in std::fs::read_dir(home)? {
        let link = entry?.path();
        let Ok(target) = std::fs::read_link(&link) else {
            continue;
        };
        let ours = target.parent() == Some(real);
        let unwanted = target
            .file_name()
            .is_some_and(|name| NOT_LINKED.iter().any(|skip| name == *skip));
        if ours && (unwanted || !present(&target)?) {
            std::fs::remove_file(&link)
                .with_context(|| format!("failed to remove {}", link.display()))?;
        }
    }
    Ok(())
}

/// Link each [`SHARED`] entry of `real_gemini` that exists into `gemini`,
/// where nothing is in its place yet, and remove broken links left when a
/// shared entry was removed from `real_gemini`.
fn link_shared(real_gemini: &Path, gemini: &Path) -> Result<()> {
    for relative in SHARED {
        let target = real_gemini.join(relative);
        let link = gemini.join(relative);
        if !present(&target)? {
            if std::fs::read_link(&link).is_ok_and(|existing| existing == target) {
                std::fs::remove_file(&link)
                    .with_context(|| format!("failed to remove {}", link.display()))?;
            }
            continue;
        }
        if present(&link)? {
            continue;
        }
        if let Some(parent) = link.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
            set_mode(parent, 0o700)?;
        }
        symlink(&target, &link)?;
    }
    Ok(())
}

/// Copy each [`SEEDED`] file of `real_gemini` that exists into `gemini` (0600)
/// where the home has none. A link to the real file, as earlier builds made,
/// becomes a copy; a file of the home's own is kept.
fn seed_copies(real_gemini: &Path, gemini: &Path) -> Result<()> {
    for relative in SEEDED {
        let source = real_gemini.join(relative);
        let copy = gemini.join(relative);
        if std::fs::read_link(&copy).is_ok_and(|target| target == source) {
            std::fs::remove_file(&copy)
                .with_context(|| format!("failed to remove {}", copy.display()))?;
        }
        if present(&copy)? {
            continue;
        }
        let Some(bytes) = read_if_present(&source)? else {
            continue;
        };
        write_atomic(&copy, bytes.as_bytes(), 0o600)?;
    }
    Ok(())
}

/// An `agy` running on a per-account home, with the account it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub pid: u32,
    pub kind: ClientKind,
    /// The registered account whose home it runs on; `None` for a home no
    /// registered account has.
    pub account: Option<String>,
    pub home: String,
    pub cwd: Option<PathBuf>,
}

/// The `agy` processes running on per-account homes (macOS; empty
/// elsewhere). Read-only: `ps` and `lsof` with bounded waits.
pub async fn sessions(accounts: &[ServiceAccount]) -> Result<Vec<Session>> {
    if !cfg!(target_os = "macos") {
        return Ok(Vec::new());
    }
    sessions_at(&Lookout::live(), accounts).await
}

async fn sessions_at(lookout: &Lookout, accounts: &[ServiceAccount]) -> Result<Vec<Session>> {
    Ok(clients::sessions(lookout)
        .await?
        .into_iter()
        .map(|session| Session {
            pid: session.pid,
            kind: session.kind,
            account: accounts
                .iter()
                .filter(|account| account.service == Service::Antigravity)
                .find(|account| home_name(&account.name) == session.home)
                .map(|account| account.name.clone()),
            home: session.home,
            cwd: session.cwd,
        })
        .collect())
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::clients::tests::{Proc, lookout, proc};
    use super::super::seat::tests::{account, token_server};
    use super::*;

    struct Fixture {
        dir: tempfile::TempDir,
        place: Place,
    }

    async fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        for sub in [
            ".gemini/antigravity-cli/cache",
            ".gemini/config/plugins",
            ".gemini/skills",
            "Library/Keychains",
            ".ssh",
        ] {
            std::fs::create_dir_all(real.join(sub)).unwrap();
        }
        std::fs::write(real.join(".gitconfig"), "[user]\n").unwrap();
        std::fs::write(real.join(".gemini/GEMINI.md"), "rules").unwrap();
        std::fs::write(real.join(".gemini/antigravity-cli/settings.json"), "{}").unwrap();
        std::fs::write(
            real.join(".gemini/antigravity-cli/keybindings.json"),
            r#"{"cli.clear_screen":["ctrl+l"]}"#,
        )
        .unwrap();
        std::fs::write(
            real.join(".gemini/antigravity-cli/cache/onboarding.json"),
            r#"{"completed":true}"#,
        )
        .unwrap();
        std::fs::write(real.join(".gemini/config/hooks.json"), "{}").unwrap();
        std::fs::write(
            real.join(".gemini/config/config.json"),
            r#"{"userSettings":{"useAiCredits":false}}"#,
        )
        .unwrap();
        std::fs::write(
            real.join(".gemini/antigravity-cli/antigravity-oauth-token"),
            "the normal login",
        )
        .unwrap();
        let agy = dir.path().join("agy");
        std::fs::write(
            &agy,
            r#"#!/bin/sh
if [ "$*" != "login --status" ]; then
    printf '%s|%s|%s\n' "$HOME" "$SSH_TTY" "$*"
    exit 0
fi
cd "$HOME/.gemini/antigravity-cli" || exit 2
login=antigravity-oauth-token-unified
if [ -f "$login-session" ] && [ ! -f "$login" ]; then
    echo 'Error: not signed in' >&2
    exit 1
fi
if [ -f "$login" ]; then
    email=$(cat "$login")
else
    email=b@example.com
fi
echo "Signed in as $email (Google OAuth)."
"#,
        )
        .unwrap();
        set_mode(&agy, 0o755).unwrap();
        let place = Place {
            agy: agy.into(),
            token_url: token_server().await,
            homes: dir.path().join("homes"),
            real_home: real,
            ssh_tty: None,
        };
        Fixture { dir, place }
    }

    fn env(launch: &Launch) -> Vec<(&str, String)> {
        launch
            .env
            .iter()
            .map(|(key, value)| (*key, value.to_string_lossy().into_owned()))
            .collect()
    }

    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[tokio::test]
    async fn an_account_gets_a_private_home_with_its_own_token_and_the_users_settings() {
        let f = fixture().await;
        let client = Client::new();
        let launch = prepare_at(
            &client,
            &f.place,
            &account("b@example.com", "1//b"),
            vec!["models".into()],
        )
        .await
        .unwrap();
        let home = f.place.homes.join("b@example.com");
        assert_eq!(launch.home, home);
        assert_eq!(
            env(&launch),
            vec![
                ("HOME", home.display().to_string()),
                ("SSH_TTY", "/dev/tty".into()),
                ("TOKEMAN_REAL_HOME", f.place.real_home.display().to_string()),
            ]
        );
        assert_eq!(launch.args(), ["models"]);
        assert_eq!(launch.program(), f.place.agy);

        let token = home.join(TOKEN_FILE);
        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&token).unwrap()).unwrap();
        assert_eq!(file["token"]["access_token"], "ya29.b");
        assert_eq!(file["token"]["refresh_token"], "1//b");
        assert_eq!(file["id_token_email"], "b@example.com");
        assert_eq!(file["auth_method"], "consumer");
        assert_eq!(mode(&token), 0o600);
        for dir in [&f.place.homes, &home, &home.join(".gemini")] {
            assert_eq!(mode(dir), 0o700, "{}", dir.display());
        }

        let real = &f.place.real_home;
        assert_eq!(
            std::fs::read_link(home.join(".gitconfig")).unwrap(),
            real.join(".gitconfig")
        );
        assert_eq!(
            std::fs::read_link(home.join(".ssh")).unwrap(),
            real.join(".ssh")
        );
        // The login keychain and agy's own data stay out of reach.
        assert!(!present(&home.join("Library")).unwrap());
        assert!(std::fs::read_link(home.join(".gemini")).is_err());
        assert_eq!(
            std::fs::read_link(home.join(".gemini/GEMINI.md")).unwrap(),
            real.join(".gemini/GEMINI.md")
        );
        // The settings agy writes are the home's own copy, seeded from the real ones.
        let settings = home.join(".gemini/antigravity-cli/settings.json");
        assert!(std::fs::read_link(&settings).is_err());
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), "{}");
        assert_eq!(mode(&settings), 0o600);
        std::fs::write(&settings, "{\"model\":\"other\"}").unwrap();
        assert_eq!(
            std::fs::read_to_string(real.join(".gemini/antigravity-cli/settings.json")).unwrap(),
            "{}"
        );
        assert_eq!(
            std::fs::read_link(home.join(".gemini/skills")).unwrap(),
            real.join(".gemini/skills")
        );
        for linked in [
            ".gemini/antigravity-cli/keybindings.json",
            ".gemini/config/hooks.json",
            ".gemini/config/plugins",
        ] {
            assert_eq!(
                std::fs::read_link(home.join(linked)).unwrap(),
                real.join(linked),
                "{linked}"
            );
        }
        for seeded in [
            ".gemini/antigravity-cli/cache/onboarding.json",
            ".gemini/config/config.json",
        ] {
            let copy = home.join(seeded);
            assert!(std::fs::read_link(&copy).is_err(), "{seeded}");
            assert_eq!(
                std::fs::read_to_string(&copy).unwrap(),
                std::fs::read_to_string(real.join(seeded)).unwrap(),
                "{seeded}"
            );
            assert_eq!(mode(&copy), 0o600, "{seeded}");
        }
        // Absent in the real home, so not linked.
        assert!(!present(&home.join(".gemini/config/mcp_config.json")).unwrap());
        // The normal login is not touched.
        assert_eq!(
            std::fs::read_to_string(real.join(".gemini/antigravity-cli/antigravity-oauth-token"))
                .unwrap(),
            "the normal login"
        );
    }

    #[tokio::test]
    async fn a_second_run_keeps_the_file_agy_refreshed_and_follows_the_real_home() {
        let mut f = fixture().await;
        let client = Client::new();
        let b = account("b@example.com", "1//b");
        prepare_at(&client, &f.place, &b, vec![]).await.unwrap();
        let home = f.place.homes.join("b@example.com");
        let token = home.join(TOKEN_FILE);
        // What agy writes after a refresh of the same grant.
        let refreshed = r#"{"token":{"access_token":"ya29.agy","token_type":"Bearer","refresh_token":"1//b","expiry":"2026-11-11T18:00:00-08:00","expires_in":3599},"auth_method":"consumer","id_token_email":"b@example.com"}"#;
        std::fs::write(&token, refreshed).unwrap();
        // Entries agy and its tools made in the home are theirs, a link
        // that leads nowhere included.
        std::fs::write(home.join(".zsh_history"), "ls").unwrap();
        let elsewhere = f.dir.path().join("gone-tool-cache");
        std::os::unix::fs::symlink(&elsewhere, home.join(".tool-cache")).unwrap();
        std::fs::remove_file(home.join(".gemini/antigravity-cli/settings.json")).unwrap();
        std::fs::write(
            home.join(".gemini/antigravity-cli/settings.json"),
            "{\"model\":1}",
        )
        .unwrap();
        // The real home changed meanwhile.
        let real = f.place.real_home.clone();
        std::fs::remove_file(real.join(".gitconfig")).unwrap();
        std::fs::create_dir(real.join(".cargo")).unwrap();
        // A grant that no longer answers is never asked: the file is current.
        f.place.token_url = "http://127.0.0.1:9/token".into();

        prepare_at(&client, &f.place, &b, vec![]).await.unwrap();
        assert_eq!(std::fs::read_to_string(&token).unwrap(), refreshed);
        assert!(!present(&home.join(".gitconfig")).unwrap());
        assert_eq!(
            std::fs::read_link(home.join(".cargo")).unwrap(),
            real.join(".cargo")
        );
        assert_eq!(
            std::fs::read_to_string(home.join(".zsh_history")).unwrap(),
            "ls"
        );
        assert_eq!(
            std::fs::read_link(home.join(".tool-cache")).unwrap(),
            elsewhere
        );
        assert_eq!(
            std::fs::read_to_string(home.join(".gemini/antigravity-cli/settings.json")).unwrap(),
            "{\"model\":1}"
        );
    }

    #[tokio::test]
    async fn settings_are_seeded_once_and_an_earlier_link_to_the_real_file_becomes_a_copy() {
        let f = fixture().await;
        let client = Client::new();
        let b = account("b@example.com", "1//b");
        let real = f
            .place
            .real_home
            .join(".gemini/antigravity-cli/settings.json");
        let home = f.place.homes.join("b@example.com");
        let settings = home.join(".gemini/antigravity-cli/settings.json");
        // A home an earlier build made: settings linked to the real file.
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, &settings).unwrap();
        std::fs::write(&real, r#"{"model":"normal"}"#).unwrap();

        prepare_at(&client, &f.place, &b, vec![]).await.unwrap();
        assert!(std::fs::read_link(&settings).is_err());
        assert_eq!(
            std::fs::read_to_string(&settings).unwrap(),
            r#"{"model":"normal"}"#
        );

        // The normal login changes its model; the session keeps its own.
        std::fs::write(&real, r#"{"model":"changed"}"#).unwrap();
        prepare_at(&client, &f.place, &b, vec![]).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&settings).unwrap(),
            r#"{"model":"normal"}"#
        );
        // What agy only reads stays linked.
        assert_eq!(
            std::fs::read_link(home.join(".gemini/GEMINI.md")).unwrap(),
            f.place.real_home.join(".gemini/GEMINI.md")
        );
    }

    #[tokio::test]
    async fn a_file_on_another_grant_is_replaced_and_a_dead_grant_is_refused_first() {
        let f = fixture().await;
        let client = Client::new();
        let home = f.place.homes.join("b@example.com");
        std::fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
        std::fs::write(
            home.join(TOKEN_FILE),
            r#"{"token":{"refresh_token":"1//old"},"id_token_email":"b@example.com"}"#,
        )
        .unwrap();
        prepare_at(&client, &f.place, &account("b@example.com", "1//b"), vec![])
            .await
            .unwrap();
        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(home.join(TOKEN_FILE)).unwrap()).unwrap();
        assert_eq!(file["token"]["refresh_token"], "1//b");

        let error = prepare_at(&client, &f.place, &account("dead", "1//dead"), vec![])
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("revoked"), "{error:#}");
        assert!(!present(&f.place.homes.join("dead")).unwrap());
    }

    #[tokio::test]
    async fn unified_login_is_checked_even_when_the_private_file_is_current() {
        let f = fixture().await;
        let client = Client::new();
        let b = account("b@example.com", "1//b");
        let launch = prepare_at(&client, &f.place, &b, vec![]).await.unwrap();
        let dir = launch.home.join(".gemini/antigravity-cli");
        let unified = dir.join("antigravity-oauth-token-unified");
        let marker = dir.join("antigravity-oauth-token-unified-session");
        std::fs::write(&unified, "a@example.com").unwrap();
        std::fs::write(&marker, "").unwrap();
        let run = prepare_at(&client, &f.place, &b, vec!["--no-server".into()])
            .await
            .unwrap();
        assert_eq!(login_email(&run).unwrap().as_deref(), Some("b@example.com"));
        assert!(!unified.exists() && !marker.exists());
        let backup = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_string_lossy().starts_with(".prior-login."))
            .unwrap()
            .path();
        assert_eq!(mode(&backup), 0o700);
        assert_eq!(
            std::fs::read_to_string(backup.join(unified.file_name().unwrap())).unwrap(),
            "a@example.com"
        );
        assert!(backup.join(marker.file_name().unwrap()).exists());

        std::fs::write(&marker, "").unwrap();
        prepare_at(&client, &f.place, &b, vec![]).await.unwrap();
        assert!(!marker.exists());
        std::fs::write(&unified, "B@example.com").unwrap();
        std::fs::write(&marker, "").unwrap();
        prepare_at(&client, &f.place, &b, vec![]).await.unwrap();
        assert!(unified.exists() && marker.exists());
    }

    #[tokio::test]
    async fn a_mismatch_after_repair_or_in_the_registration_blocks_launch() {
        let f = fixture().await;
        let client = Client::new();
        let dir = f.place.homes.join("a@example.com/.gemini/antigravity-cli");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("antigravity-oauth-token-unified"), "c@example.com").unwrap();
        let error = prepare_at(&client, &f.place, &account("a@example.com", "1//a"), vec![])
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("reports b@example.com"),
            "{error}"
        );
        let error = prepare_at(&client, &f.place, &account("a@example.com", "1//b"), vec![])
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Google identified b@example.com"),
            "{error}"
        );
        let mut alias = account("work", "1//b");
        alias.label = Some("b@example.com".into());
        prepare_at(&client, &f.place, &alias, vec![]).await.unwrap();
    }

    fn place_conversation(home: &Path, id: &str) {
        let db = conversation_db(home, id);
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        std::fs::write(db, "").unwrap();
    }

    #[test]
    fn the_conversation_to_resume_is_read_from_each_spelling() {
        let args = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        assert_eq!(
            conversation_arg(&args(&["--conversation", "c1"])),
            Some("c1")
        );
        assert_eq!(
            conversation_arg(&args(&[
                "--dangerously-skip-permissions",
                "--conversation=c2"
            ])),
            Some("c2")
        );
        assert_eq!(conversation_arg(&args(&["-r", "c3"])), Some("c3"));
        assert_eq!(conversation_arg(&args(&["--resume=c4"])), Some("c4"));
        assert_eq!(conversation_arg(&args(&["-c"])), None);
        assert_eq!(
            conversation_arg(&args(&["--", "--conversation", "c5"])),
            None
        );
    }

    #[tokio::test]
    async fn a_conversation_kept_elsewhere_is_refused_with_where_it_is() {
        let f = fixture().await;
        let a = account("a@example.com", "1//a");
        place_conversation(&f.place.real_home, "in-normal");
        place_conversation(&f.place.homes.join("b@example.com"), "in-b");
        let refused = |id: &str| {
            let place = f.place.clone();
            let a = a.clone();
            let id = id.to_owned();
            async move {
                prepare_at(
                    &Client::new(),
                    &place,
                    &a,
                    vec!["--conversation".into(), id],
                )
                .await
                .unwrap_err()
                .to_string()
            }
        };
        let normal = refused("in-normal").await;
        assert!(normal.contains("agy's normal home"), "{normal}");
        assert!(normal.contains("agy --conversation in-normal"), "{normal}");
        let other = refused("in-b").await;
        assert!(
            other.contains("tokeman agy run b@example.com --conversation in-b"),
            "{other}"
        );
        // Refused before anything is written for a.
        assert!(!present(&f.place.homes.join("a@example.com")).unwrap());
    }

    #[tokio::test]
    async fn a_conversation_in_the_accounts_own_home_or_nowhere_goes_through() {
        let f = fixture().await;
        let home = f.place.homes.join("a@example.com");
        place_conversation(&home, "mine");
        // Also in the normal home: the account's own copy wins.
        place_conversation(&f.place.real_home, "mine");
        check_conversation(&f.place, &home, "a@example.com", "mine").unwrap();
        check_conversation(&f.place, &home, "a@example.com", "unknown").unwrap();
    }

    #[tokio::test]
    async fn an_ssh_tty_already_set_is_kept_and_other_services_are_refused() {
        let mut f = fixture().await;
        f.place.ssh_tty = Some("/dev/ttys004".into());
        let launch = prepare_at(
            &Client::new(),
            &f.place,
            &account("b@example.com", "1//b"),
            vec![],
        )
        .await
        .unwrap();
        assert_eq!(env(&launch)[1], ("SSH_TTY", "/dev/ttys004".into()));
        let glm = ServiceAccount {
            service: Service::Zai,
            ..account("glm", "1//b")
        };
        assert!(
            prepare_at(&Client::new(), &f.place, &glm, vec![])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn the_started_agy_gets_exactly_the_home_and_tty_and_the_arguments() {
        let f = fixture().await;
        let place = f.place;
        let launch = prepare_at(
            &Client::new(),
            &place,
            &account("b@example.com", "1//b"),
            vec!["models".into(), "--x".into()],
        )
        .await
        .unwrap();
        let output = launch.command().output().unwrap();
        let home = place.homes.join("b@example.com");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("{}|/dev/tty|models --x\n", home.display())
        );
    }

    #[tokio::test]
    async fn sessions_name_the_account_whose_home_they_run_on() {
        let dir = tempfile::tempdir().unwrap();
        let lookout = lookout(
            dir.path(),
            &[
                Proc {
                    cwd: Some("/work"),
                    ..proc(20, "agy")
                },
                proc(30, "agy"),
                proc(40, "agy"),
            ],
        );
        let homes = lookout.homes.display().to_string();
        std::fs::write(
            dir.path().join("ps-args"),
            format!(
                "   20 agy HOME={homes}/b@example.com\n   30 agy HOME={homes}/gone\n   40 agy HOME=/real\n"
            ),
        )
        .unwrap();
        let accounts = [
            account("a@example.com", "1//a"),
            account("b@example.com", "1//b"),
        ];
        let sessions = sessions_at(&lookout, &accounts).await.unwrap();
        assert_eq!(
            sessions
                .iter()
                .map(|s| (s.pid, s.account.clone(), s.home.as_str(), s.cwd.clone()))
                .collect::<Vec<_>>(),
            vec![
                (
                    20,
                    Some("b@example.com".into()),
                    "b@example.com",
                    Some("/work".into())
                ),
                (30, None, "gone", None),
            ]
        );
        assert_eq!(home_name("we/ird name"), "we_ird_name");
        assert_eq!(home_name("..up"), "up");
    }
}
