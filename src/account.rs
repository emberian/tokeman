//! The fleet: every account tokeman may hand to Claude, the Codex profiles it
//! keeps alive, the services it only reads quota from, and the two settings
//! tables, all in `tokens.toml`.
//!
//! Every write is a locked read-modify-write through [`Fleet::update`]. A
//! login's refresh token is single-use, so a save from a stale copy would lose
//! the account for good. Writes edit the existing document rather than
//! re-serialize it, so comments survive.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::fs::{FileLock, read_if_present, write_atomic};
use crate::paths;
use crate::providers::{ServiceAccount, held};
use crate::settings::{LaunchSettings, PolicySettings};

/// Refresh this long before expiry. Claude keeps its cached token until it is
/// refused, then adopts whatever settings.json holds, so the replacement only
/// has to be in place before the old one dies.
pub const REFRESH_MARGIN_MS: i64 = 30 * 60 * 1000;
/// Never refresh a token younger than this, whatever its expiry says.
const MIN_REFRESH_AGE_MS: i64 = 5 * 60 * 1000;
/// An installed access token must outlive this, or a session would adopt a
/// credential refused before its first request completes.
const MIN_INSTALL_LIFETIME_MS: i64 = 2 * 60 * 1000;

/// A browser login: full scope, refreshable, short-lived access token.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct Login {
    pub access_token: Option<String>,
    /// Single-use: every refresh returns a replacement.
    pub refresh_token: Option<String>,
    /// Epoch milliseconds.
    pub expires_at: Option<i64>,
    /// Epoch milliseconds when the access token was minted.
    pub obtained_at: Option<i64>,
    /// Epoch milliseconds of the browser login this grant descends from.
    pub logged_in_at: Option<i64>,
    /// Epoch milliseconds when the refresh token dies, from the token
    /// endpoint's `refresh_token_expires_in`. Fixed at login: refreshes do
    /// not extend it.
    pub refresh_expires_at: Option<i64>,
    pub scopes: Vec<String>,
    /// Why the refresh token was refused for good. While set, the account
    /// falls back to its setup key until `tokeman claude login` runs again.
    pub error: Option<String>,
}

// The types that hold a credential say `<set>` for it when formatted.

impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Login")
            .field("access_token", &held(&self.access_token))
            .field("refresh_token", &held(&self.refresh_token))
            .field("expires_at", &self.expires_at)
            .field("obtained_at", &self.obtained_at)
            .field("logged_in_at", &self.logged_in_at)
            .field("refresh_expires_at", &self.refresh_expires_at)
            .field("scopes", &self.scopes)
            .field("error", &self.error)
            .finish()
    }
}

impl Login {
    pub fn is_refreshable(&self) -> bool {
        self.refresh_token.is_some() && self.error.is_none()
    }

    /// Whole days since the browser login, when known.
    pub fn age_days(&self, now_ms: i64) -> Option<i64> {
        self.logged_in_at
            .map(|at| now_ms.saturating_sub(at).max(0) / 86_400_000)
    }
}

/// Without a reported expiry, warn this many days after a login; refresh
/// tokens have lasted 28 to 30 days.
pub const LOGIN_WARNING_DAYS: i64 = 21;
/// With a reported expiry, warn this long before it, as Claude Code does.
pub const REFRESH_WARNING_MS: i64 = 3 * 86_400_000;

impl Login {
    /// Whether the login should be renewed soon: within
    /// [`REFRESH_WARNING_MS`] of its reported expiry, or, when none was
    /// reported, [`LOGIN_WARNING_DAYS`] after the browser login.
    pub fn is_ageing(&self, now_ms: i64) -> bool {
        match self.refresh_expires_at {
            Some(expires_at) => now_ms >= expires_at.saturating_sub(REFRESH_WARNING_MS),
            None => self
                .age_days(now_ms)
                .is_some_and(|days| days >= LOGIN_WARNING_DAYS),
        }
    }
}

/// What the token endpoint returns for a login or a refresh.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct Grant {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<i64>,
    /// Epoch milliseconds when the refresh token dies, when reported.
    pub refresh_expires_at: Option<i64>,
    pub scopes: Vec<String>,
}

impl std::fmt::Debug for Grant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Grant")
            .field("access_token", &"<set>")
            .field("refresh_token", &held(&self.refresh_token))
            .field("expires_at", &self.expires_at)
            .field("refresh_expires_at", &self.refresh_expires_at)
            .field("scopes", &self.scopes)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Default)]
pub struct Account {
    pub name: String,
    /// A `claude setup-token`: long-lived, inference-only.
    pub setup_key: Option<String>,
    pub login: Option<Login>,
    /// Set aside: tokeman sends nothing for this account (no probe, usage
    /// read or grant renewal) and never seats it, until `tokeman claude wake`.
    pub idle: Option<Idle>,
}

/// Why and since when an account is idle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Idle {
    pub reason: String,
    /// Epoch seconds.
    pub since: i64,
}

impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Account")
            .field("name", &self.name)
            .field("setup_key", &held(&self.setup_key))
            .field("login", &self.login)
            .field("idle", &self.idle)
            .finish()
    }
}

/// The credential tokeman hands Claude, or probes with.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Credential<'a> {
    Setup(&'a str),
    Login {
        token: &'a str,
        /// Epoch milliseconds.
        expires_at: Option<i64>,
        scopes: &'a [String],
    },
}

impl std::fmt::Debug for Credential<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Setup(_) => f.write_str("Setup(<set>)"),
            Self::Login {
                expires_at, scopes, ..
            } => f
                .debug_struct("Login")
                .field("token", &"<set>")
                .field("expires_at", expires_at)
                .field("scopes", scopes)
                .finish(),
        }
    }
}

impl<'a> Credential<'a> {
    pub fn value(self) -> &'a str {
        match self {
            Self::Setup(value) | Self::Login { token: value, .. } => value,
        }
    }

    pub fn is_login(self) -> bool {
        matches!(self, Self::Login { .. })
    }

    pub fn expires_at(self) -> Option<i64> {
        match self {
            Self::Setup(_) => None,
            Self::Login { expires_at, .. } => expires_at,
        }
    }

    pub fn scopes(self) -> &'a [String] {
        match self {
            Self::Setup(_) => &[],
            Self::Login { scopes, .. } => scopes,
        }
    }
}

impl Account {
    /// The fingerprint of the credential this account offers at `now_ms`.
    pub fn fingerprint(&self, now_ms: i64) -> Option<crate::history::Fingerprint> {
        self.credential(now_ms)
            .map(|credential| crate::history::Fingerprint::of(credential.value()))
    }

    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    /// The login access token, if the grant is refreshable and the token has
    /// room left to be adopted by a session.
    fn login_credential(&self, now_ms: i64) -> Option<Credential<'_>> {
        let login = self.login.as_ref().filter(|login| login.is_refreshable())?;
        let token = login.access_token.as_deref().filter(|t| !t.is_empty())?;
        if login
            .expires_at
            .is_some_and(|expires_at| expires_at.saturating_sub(now_ms) < MIN_INSTALL_LIFETIME_MS)
        {
            return None;
        }
        Some(Credential::Login {
            token,
            expires_at: login.expires_at,
            scopes: &login.scopes,
        })
    }

    /// What rotation installs: the full-scope login when one is live,
    /// otherwise the setup key.
    pub fn credential(&self, now_ms: i64) -> Option<Credential<'_>> {
        self.login_credential(now_ms)
            .or_else(|| self.setup_key.as_deref().map(Credential::Setup))
    }

    /// A token for the read-only profile endpoint. A captured access token
    /// without refresh material still counts until it expires, unless the
    /// login has failed permanently or lacks `user:profile` scope.
    pub fn profile_token(&self, now_ms: i64) -> Option<&str> {
        let login = self.login.as_ref()?;
        if login.error.is_some() {
            return None;
        }
        if !login.scopes.is_empty() && !login.scopes.iter().any(|scope| scope == "user:profile") {
            return None;
        }
        if login
            .expires_at
            .is_some_and(|expires_at| expires_at <= now_ms)
        {
            return None;
        }
        login.access_token.as_deref().filter(|t| !t.is_empty())
    }

    pub fn is_refreshable(&self) -> bool {
        self.login.as_ref().is_some_and(Login::is_refreshable)
    }

    pub fn is_idle(&self) -> bool {
        self.idle.is_some()
    }

    pub fn needs_refresh(&self, now_ms: i64) -> bool {
        let Some(login) = self.login.as_ref().filter(|login| login.is_refreshable()) else {
            return false;
        };
        let Some(expires_at) = login.expires_at else {
            // No recorded expiry: refresh once so the sweep learns it.
            return login.access_token.is_none() || login.obtained_at.is_none();
        };
        let old_enough = login
            .obtained_at
            .is_none_or(|obtained_at| now_ms.saturating_sub(obtained_at) >= MIN_REFRESH_AGE_MS);
        expires_at <= now_ms
            || (expires_at.saturating_sub(now_ms) <= REFRESH_MARGIN_MS && old_enough)
    }

    /// Whether `value` is one of this account's current credentials.
    pub fn holds(&self, value: &str) -> bool {
        self.setup_key.as_deref() == Some(value)
            || self
                .login
                .as_ref()
                .and_then(|login| login.access_token.as_deref())
                == Some(value)
    }

    /// Store a grant. The provider may or may not rotate the refresh token;
    /// the old one is kept only when no new one came. The refresh-token
    /// expiry keeps the earlier of the stored and reported dates.
    pub fn apply_grant(&mut self, grant: Grant, now_ms: i64) {
        let login = self.login.get_or_insert_with(Login::default);
        login.refresh_expires_at = match (login.refresh_expires_at, grant.refresh_expires_at) {
            (Some(stored), Some(reported)) => Some(stored.min(reported)),
            (stored, reported) => reported.or(stored),
        };
        login.access_token = Some(grant.access_token);
        if let Some(refresh_token) = grant.refresh_token.filter(|token| !token.is_empty()) {
            login.refresh_token = Some(refresh_token);
        }
        login.expires_at = grant.expires_at;
        login.obtained_at = Some(now_ms);
        if !grant.scopes.is_empty() {
            login.scopes = grant.scopes;
        }
        login.error = None;
    }

    /// Store the grant of a fresh browser login and remember when it was
    /// made. A new login starts a new refresh-token lifetime.
    pub fn record_login(&mut self, grant: Grant, now_ms: i64) {
        let refresh_expires_at = grant.refresh_expires_at;
        self.apply_grant(grant, now_ms);
        if let Some(login) = self.login.as_mut() {
            login.logged_in_at = Some(now_ms);
            login.refresh_expires_at = refresh_expires_at;
        }
    }
}

/// A Codex profile directory (a `CODEX_HOME`) tokeman probes, refreshes and
/// seats accounts into. Only the directory is stored: Codex owns `auth.json`
/// and rotates the single-use refresh token inside it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CodexAccount {
    pub name: String,
    /// Used as `CODEX_HOME`; may start with `~/`.
    pub codex_home: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Excluded from automatic seating; still probed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub parked: bool,
    /// Seeded from an access token with no refresh token: cannot be renewed,
    /// so its eventual 401 is not a revocation to refresh away.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub access_only: bool,
}

impl CodexAccount {
    pub fn home(&self) -> PathBuf {
        paths::expand_tilde(&self.codex_home)
    }
}

/// The whole of tokens.toml.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Fleet {
    pub accounts: Vec<Account>,
    pub codex: Vec<CodexAccount>,
    /// `[[services]]`: read-only quota (GLM, Kimi, Antigravity).
    pub services: Vec<ServiceAccount>,
    pub launch: LaunchSettings,
    pub policy: PolicySettings,
}

/// Held while a [`Fleet`] loaded with it may be saved.
pub struct FleetLock {
    _lock: FileLock,
}

impl Fleet {
    /// Every configured account of every service, in configured order:
    /// Claude, then Codex, then the others.
    pub fn account_keys(&self) -> Vec<(crate::quota::Service, &str)> {
        use crate::quota::Service;
        let claude = self
            .accounts
            .iter()
            .map(|a| (Service::Claude, a.name.as_str()));
        let codex = self.codex.iter().map(|a| (Service::Codex, a.name.as_str()));
        let services = self.services.iter().map(|a| (a.service, a.name.as_str()));
        claude.chain(codex).chain(services).collect()
    }

    pub fn account(&self, name: &str) -> Option<&Account> {
        self.accounts.iter().find(|account| account.name == name)
    }

    pub fn account_mut(&mut self, name: &str) -> Option<&mut Account> {
        self.accounts
            .iter_mut()
            .find(|account| account.name == name)
    }

    /// The account holding this credential value.
    pub fn account_holding(&self, value: &str) -> Option<&Account> {
        self.accounts.iter().find(|account| account.holds(value))
    }

    /// Add an account, or replace the setup key of one that exists. A login
    /// grant on the existing account is kept: its refresh token is the only copy.
    pub fn add_setup_key(&mut self, name: &str, key: String) {
        match self.account_mut(name) {
            Some(account) => account.setup_key = Some(key),
            None => self.accounts.push(Account {
                setup_key: Some(key),
                ..Account::new(name)
            }),
        }
    }

    pub fn ensure_account(&mut self, name: &str) -> &mut Account {
        if self.account(name).is_none() {
            self.accounts.push(Account::new(name));
        }
        self.account_mut(name).expect("account was just ensured")
    }

    /// The fleet without its idle accounts: what rotation reads and seats.
    pub fn without_idle(&self) -> Self {
        Self {
            accounts: self
                .accounts
                .iter()
                .filter(|account| !account.is_idle())
                .cloned()
                .collect(),
            ..self.clone()
        }
    }

    pub fn remove_account(&mut self, name: &str) -> bool {
        let before = self.accounts.len();
        self.accounts.retain(|account| account.name != name);
        self.accounts.len() < before
    }

    pub fn codex_account(&self, name: &str) -> Option<&CodexAccount> {
        self.codex.iter().find(|account| account.name == name)
    }

    pub fn upsert_codex(&mut self, account: CodexAccount) {
        self.codex.retain(|existing| existing.name != account.name);
        self.codex.push(account);
    }

    pub fn remove_codex(&mut self, name: &str) -> bool {
        let before = self.codex.len();
        self.codex.retain(|account| account.name != name);
        self.codex.len() < before
    }

    pub fn service_account(&self, name: &str) -> Option<&ServiceAccount> {
        self.services.iter().find(|account| account.name == name)
    }

    /// Add a service account, or replace the one with the same name.
    pub fn upsert_service(&mut self, account: ServiceAccount) {
        match self
            .services
            .iter_mut()
            .find(|existing| existing.name == account.name)
        {
            Some(existing) => *existing = account,
            None => self.services.push(account),
        }
    }

    pub fn remove_service(&mut self, name: &str) -> bool {
        let before = self.services.len();
        self.services.retain(|account| account.name != name);
        self.services.len() < before
    }

    pub fn load() -> Result<Self> {
        Self::load_from(&paths::accounts_file())
    }

    pub(crate) fn load_from(path: &Path) -> Result<Self> {
        let Some(contents) = read_if_present(path)? else {
            return Ok(Self::default());
        };
        Self::parse(&contents).with_context(|| format!("failed to parse {}", path.display()))
    }

    fn lock_at(lock: &Path) -> Result<FleetLock> {
        Ok(FleetLock {
            _lock: FileLock::acquire_announced(
                lock,
                "the account file lock (another tokeman is writing tokens.toml)",
            )?,
        })
    }

    pub fn load_locked() -> Result<(Self, FleetLock)> {
        let lock = Self::lock_at(&paths::accounts_lock())?;
        Ok((Self::load()?, lock))
    }

    /// Change the fleet under the lock and save it.
    pub fn update<T>(mutate: impl FnOnce(&mut Self) -> Result<T>) -> Result<(Self, T)> {
        Self::update_at(&paths::accounts_file(), &paths::accounts_lock(), mutate)
    }

    /// [`Fleet::update`] of the account file at `path` under the lock at
    /// `lock`: the file is read after the lock is held and written before
    /// it is released.
    pub(crate) fn update_at<T>(
        path: &Path,
        lock: &Path,
        mutate: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<(Self, T)> {
        let lock = Self::lock_at(lock)?;
        let mut fleet = Self::load_from(path)?;
        let result = mutate(&mut fleet)?;
        fleet.save_to(path, &lock)?;
        Ok((fleet, result))
    }

    pub fn save(&self, lock: &FleetLock) -> Result<()> {
        self.save_to(&paths::accounts_file(), lock)
    }

    fn save_to(&self, path: &Path, _lock: &FleetLock) -> Result<()> {
        self.validate()?;
        let existing = read_if_present(path)?.unwrap_or_default();
        write_atomic(path, self.render(&existing)?.as_bytes(), 0o600)
    }

    pub fn validate(&self) -> Result<()> {
        self.launch.validate()?;
        self.policy.validate()?;
        validate_names("tokens", self.accounts.iter().map(|a| a.name.as_str()))?;
        validate_names("codex_accounts", self.codex.iter().map(|a| a.name.as_str()))?;
        validate_names("services", self.services.iter().map(|a| a.name.as_str()))?;
        Ok(())
    }

    pub fn parse(contents: &str) -> Result<Self> {
        let file: File = toml::from_str(contents)?;
        let fleet = Self {
            accounts: file.tokens.into_iter().map(Account::from).collect(),
            codex: file.codex_accounts,
            services: file.services,
            launch: file.settings,
            policy: file.policy,
        };
        fleet.validate()?;
        Ok(fleet)
    }

    /// Render over the existing document so comments and unknown keys stay.
    pub fn render(&self, existing: &str) -> Result<String> {
        use toml_edit::{DocumentMut, value};
        let mut doc: DocumentMut = existing.parse().unwrap_or_default();
        sync_tables(
            &mut doc,
            "tokens",
            &self.accounts,
            |account| &account.name,
            |account, table| {
                let record = Record::from(account.clone());
                set(table, "name", value(&record.name));
                set_opt(table, "key", record.key.as_deref().map(value));
                set_opt(
                    table,
                    "access_token",
                    record.access_token.as_deref().map(value),
                );
                set_opt(
                    table,
                    "refresh_token",
                    record.refresh_token.as_deref().map(value),
                );
                set_opt(table, "expires_at", record.expires_at.map(value));
                set_opt(table, "obtained_at", record.obtained_at.map(value));
                set_opt(table, "logged_in_at", record.logged_in_at.map(value));
                set_opt(
                    table,
                    "refresh_expires_at",
                    record.refresh_expires_at.map(value),
                );
                set_opt(
                    table,
                    "scopes",
                    record.scopes.as_ref().map(|scopes| {
                        value(toml_edit::Array::from_iter(
                            scopes.iter().map(String::as_str),
                        ))
                    }),
                );
                set_opt(
                    table,
                    "login_error",
                    record.login_error.as_deref().map(value),
                );
                set_opt(table, "idle", record.idle.as_deref().map(value));
                set_opt(table, "idle_since", record.idle_since.map(value));
            },
        );
        sync_tables(
            &mut doc,
            "codex_accounts",
            &self.codex,
            |account| &account.name,
            |account, table| {
                set(table, "name", value(&account.name));
                set(table, "codex_home", value(&account.codex_home));
                set_opt(table, "label", account.label.as_deref().map(value));
                set_opt(table, "parked", account.parked.then(|| value(true)));
                set_opt(
                    table,
                    "access_only",
                    account.access_only.then(|| value(true)),
                );
            },
        );
        sync_tables(
            &mut doc,
            "services",
            &self.services,
            |account| &account.name,
            |account, table| {
                set(table, "name", value(&account.name));
                set(table, "service", value(account.service.name()));
                set_opt(table, "key", account.key.as_deref().map(value));
                set_opt(table, "key_file", account.key_file.as_deref().map(value));
                set_opt(
                    table,
                    "refresh_token",
                    account.refresh_token.as_deref().map(value),
                );
                set_opt(
                    table,
                    "access_token",
                    account.access_token.as_deref().map(value),
                );
                set_opt(table, "expires_at", account.expires_at.map(value));
                set_opt(table, "label", account.label.as_deref().map(value));
            },
        );
        let settings = ensure_section_table(&mut doc, "settings")?;
        set(
            settings,
            "launch_args",
            value(toml_edit::Array::from_iter(
                self.launch.launch_args.iter().map(String::as_str),
            )),
        );
        set(
            settings,
            "dangerous_mode",
            value(self.launch.dangerous_mode),
        );
        set(
            settings,
            "probe_interval_secs",
            value(
                i64::try_from(self.launch.probe_interval_secs)
                    .context("probe_interval_secs exceeds TOML integer range")?,
            ),
        );
        set(
            settings,
            "services_interval_secs",
            value(
                i64::try_from(self.launch.services_interval_secs)
                    .context("services_interval_secs exceeds TOML integer range")?,
            ),
        );
        set(settings, "notifications", value(self.launch.notifications));
        set_opt(
            settings,
            "terminal",
            self.launch.terminal.as_deref().map(value),
        );
        set_opt(
            settings,
            "claude_bin",
            self.launch.claude_bin.as_deref().map(value),
        );
        let rotation = ensure_section_table(&mut doc, "rotation")?;
        let policy = &self.policy;
        for (key, number) in [
            ("normal_min_5h_remaining", policy.normal_min_5h_remaining),
            ("normal_min_7d_remaining", policy.normal_min_7d_remaining),
            ("sip_min_5h_remaining", policy.sip_min_5h_remaining),
            ("sip_min_7d_remaining", policy.sip_min_7d_remaining),
            ("land_min_5h_remaining", policy.land_min_5h_remaining),
            ("land_min_7d_remaining", policy.land_min_7d_remaining),
            ("codex_min_5h_remaining", policy.codex_min_5h_remaining),
            ("codex_min_7d_remaining", policy.codex_min_7d_remaining),
            (
                "codex_land_min_5h_remaining",
                policy.codex_land_min_5h_remaining,
            ),
            (
                "codex_land_min_7d_remaining",
                policy.codex_land_min_7d_remaining,
            ),
        ] {
            set(rotation, key, value(number));
        }
        set(rotation, "codex_auto_move", value(policy.codex_auto_move));
        set(
            rotation,
            "normal_probe_interval_secs",
            value(
                i64::try_from(policy.normal_probe_interval_secs)
                    .context("normal_probe_interval_secs exceeds TOML integer range")?,
            ),
        );
        set(
            rotation,
            "sip_probe_interval_secs",
            value(
                i64::try_from(policy.sip_probe_interval_secs)
                    .context("sip_probe_interval_secs exceeds TOML integer range")?,
            ),
        );
        set(
            rotation,
            "target_model_sample_secs",
            value(
                i64::try_from(policy.target_model_sample_secs)
                    .context("target_model_sample_secs exceeds TOML integer range")?,
            ),
        );
        Ok(doc.to_string())
    }
}

/// tokens.toml as it is on disk.
#[derive(Default, Deserialize)]
struct File {
    #[serde(default)]
    tokens: Vec<Record>,
    #[serde(default)]
    settings: LaunchSettings,
    #[serde(default, rename = "rotation")]
    policy: PolicySettings,
    #[serde(default)]
    codex_accounts: Vec<CodexAccount>,
    #[serde(default)]
    services: Vec<ServiceAccount>,
}

/// One `[[tokens]]` table: an account's fields, flat.
#[derive(Default, Deserialize)]
struct Record {
    name: String,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_at: Option<i64>,
    #[serde(default)]
    obtained_at: Option<i64>,
    #[serde(default)]
    logged_in_at: Option<i64>,
    #[serde(default)]
    refresh_expires_at: Option<i64>,
    #[serde(default)]
    scopes: Option<Vec<String>>,
    #[serde(default)]
    login_error: Option<String>,
    /// The reason an account is idle; present only while it is.
    #[serde(default)]
    idle: Option<String>,
    #[serde(default)]
    idle_since: Option<i64>,
}

impl From<Record> for Account {
    fn from(record: Record) -> Self {
        let has_login = record.access_token.is_some()
            || record.refresh_token.is_some()
            || record.login_error.is_some();
        Self {
            name: record.name,
            setup_key: record.key.filter(|key| !key.is_empty()),
            login: has_login.then(|| Login {
                access_token: record.access_token,
                refresh_token: record.refresh_token,
                expires_at: record.expires_at,
                obtained_at: record.obtained_at,
                logged_in_at: record.logged_in_at,
                refresh_expires_at: record.refresh_expires_at,
                scopes: record.scopes.unwrap_or_default(),
                error: record.login_error,
            }),
            idle: record.idle.map(|reason| Idle {
                reason,
                since: record.idle_since.unwrap_or(0),
            }),
        }
    }
}

impl From<Account> for Record {
    fn from(account: Account) -> Self {
        let login = account.login.unwrap_or_default();
        Self {
            name: account.name,
            key: account.setup_key,
            access_token: login.access_token,
            refresh_token: login.refresh_token,
            expires_at: login.expires_at,
            obtained_at: login.obtained_at,
            logged_in_at: login.logged_in_at,
            refresh_expires_at: login.refresh_expires_at,
            scopes: (!login.scopes.is_empty()).then_some(login.scopes),
            login_error: login.error,
            idle: account.idle.as_ref().map(|idle| idle.reason.clone()),
            idle_since: account.idle.map(|idle| idle.since),
        }
    }
}

fn validate_names<'a>(section: &str, names: impl IntoIterator<Item = &'a str>) -> Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    for name in names {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
            anyhow::bail!("[[{section}]] has an invalid account name {name:?}");
        }
        if !seen.insert(name) {
            anyhow::bail!("[[{section}]] has duplicate account name {name:?}");
        }
    }
    Ok(())
}

fn ensure_section_table<'a>(
    doc: &'a mut toml_edit::DocumentMut,
    name: &str,
) -> Result<&'a mut toml_edit::Table> {
    use toml_edit::{Item, Table, Value};
    if matches!(doc.get(name), Some(Item::Value(Value::InlineTable(_))))
        && let Some(Item::Value(Value::InlineTable(inline))) = doc.remove(name)
    {
        let mut table = inline.into_table();
        table.set_implicit(false);
        doc.insert(name, Item::Table(table));
    }
    doc.entry(name)
        .or_insert(Item::Table(Table::new()))
        .as_table_mut()
        .with_context(|| format!("[{name}] is not a table"))
}

fn set(table: &mut toml_edit::Table, key: &str, item: impl Into<toml_edit::Item>) {
    let mut item = item.into();
    match table.get_mut(key) {
        Some(existing) => {
            if let (Some(old_val), Some(new_val)) = (existing.as_value(), item.as_value_mut()) {
                *new_val.decor_mut() = old_val.decor().clone();
            }
            *existing = item;
        }
        None => {
            table.insert(key, item);
        }
    }
}

fn set_opt(table: &mut toml_edit::Table, key: &str, item: Option<toml_edit::Item>) {
    match item {
        Some(item) => set(table, key, item),
        None => {
            table.remove(key);
        }
    }
}

/// Rewrite an array of tables from `entries`, keeping each existing table
/// (and its comments) paired with the entry of the same name.
fn sync_tables<T>(
    doc: &mut toml_edit::DocumentMut,
    key: &str,
    entries: &[T],
    name_of: impl Fn(&T) -> &str,
    fill: impl Fn(&T, &mut toml_edit::Table),
) {
    use toml_edit::{ArrayOfTables, Item, Table};
    if entries.is_empty() {
        doc.remove(key);
        return;
    }
    let existing = match doc.remove(key) {
        Some(Item::ArrayOfTables(tables)) => tables,
        _ => ArrayOfTables::new(),
    };
    let mut by_name: Vec<(Option<String>, Table)> = existing
        .into_iter()
        .map(|table| {
            let name = table
                .get("name")
                .and_then(|item| item.as_str())
                .map(str::to_owned);
            (name, table)
        })
        .collect();
    let mut rebuilt = ArrayOfTables::new();
    for entry in entries {
        let wanted = name_of(entry);
        let mut table = match by_name
            .iter()
            .position(|(name, _)| name.as_deref() == Some(wanted))
        {
            Some(index) => by_name.remove(index).1,
            None => Table::new(),
        };
        fill(entry, &mut table);
        rebuilt.push(table);
    }
    doc.insert(key, Item::ArrayOfTables(rebuilt));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{HOUR_MS, codex_account, login_account, profile_only_account};

    #[test]
    fn a_live_login_is_preferred_over_the_setup_key() {
        let account = login_account("acct", 10 * HOUR_MS);
        let credential = account.credential(0).unwrap();
        assert!(credential.is_login());
        assert_eq!(credential.value(), "sk-ant-oat01-access-acct");
        assert!(
            credential
                .scopes()
                .iter()
                .any(|scope| scope == "user:profile")
        );
    }

    #[test]
    fn a_refused_or_expiring_login_falls_back_to_the_setup_key() {
        let mut refused = login_account("acct", 10 * HOUR_MS);
        refused.login.as_mut().unwrap().error = Some("invalid_grant".into());
        assert_eq!(
            refused.credential(0),
            Some(Credential::Setup("sk-ant-oat01-setup-acct"))
        );
        // One minute left is too little to hand to a session.
        let expiring = login_account("acct", 60_000);
        assert!(!expiring.credential(0).unwrap().is_login());
        let mut login_only = login_account("acct", 60_000);
        login_only.setup_key = None;
        assert!(login_only.credential(0).is_none());
    }

    #[test]
    fn a_captured_access_token_without_refresh_is_never_installed() {
        let account = profile_only_account("acct", "captured");
        assert!(!account.credential(0).unwrap().is_login());
        assert_eq!(account.profile_token(0), Some("captured"));
        assert!(!account.needs_refresh(0));
        // It reads the profile until it expires, and not after.
        let mut dated = profile_only_account("acct", "captured");
        dated.login.as_mut().unwrap().expires_at = Some(HOUR_MS);
        assert_eq!(dated.profile_token(HOUR_MS - 1), Some("captured"));
        assert_eq!(dated.profile_token(HOUR_MS), None);
    }

    #[test]
    fn refresh_is_due_inside_the_margin_but_not_for_a_fresh_token() {
        let expires_at = 10 * HOUR_MS;
        let account = login_account("acct", expires_at);
        assert!(!account.needs_refresh(expires_at - REFRESH_MARGIN_MS - 1));
        assert!(account.needs_refresh(expires_at - REFRESH_MARGIN_MS + 1));
        assert!(account.needs_refresh(expires_at + 1));
        let mut young = login_account("acct", expires_at);
        young.login.as_mut().unwrap().obtained_at = Some(expires_at - 20 * 60_000);
        assert!(!young.needs_refresh(expires_at - 19 * 60_000));
        assert!(young.needs_refresh(expires_at));
        // An expired token is renewed however young it is.
        let mut expired = login_account("acct", expires_at);
        expired.login.as_mut().unwrap().obtained_at = Some(expires_at - 60_000);
        assert!(!expired.needs_refresh(expires_at - 1));
        assert!(expired.needs_refresh(expires_at));
    }

    #[test]
    fn a_grant_without_a_refresh_token_keeps_the_old_one() {
        let mut account = login_account("acct", HOUR_MS);
        account.login.as_mut().unwrap().error = Some("stale".into());
        account.apply_grant(
            Grant {
                access_token: "new-access".into(),
                refresh_token: None,
                expires_at: Some(9 * HOUR_MS),
                refresh_expires_at: None,
                scopes: Vec::new(),
            },
            HOUR_MS,
        );
        let login = account.login.as_ref().unwrap();
        assert_eq!(login.refresh_token.as_deref(), Some("sk-ant-ort01-refresh"));
        assert_eq!(login.access_token.as_deref(), Some("new-access"));
        assert!(
            !login.scopes.is_empty(),
            "an empty scope list must not erase known scopes"
        );
        assert!(login.error.is_none());
    }

    #[test]
    fn rendering_keeps_comments() {
        let existing = "# fleet notes\n[[tokens]]\n# minted 2026-07-01\nname = \"acct\"\nkey = \"sk-ant-oat01-setup\"\naccess_token = \"old-captured\"\n";
        let mut fleet = Fleet::parse(existing).unwrap();
        let login = fleet.accounts[0].login.as_mut().unwrap();
        assert_eq!(login.access_token.as_deref(), Some("old-captured"));
        login.refresh_token = Some("r".into());
        let rendered = fleet.render(existing).unwrap();
        assert!(rendered.contains("# fleet notes"), "{rendered}");
        assert!(rendered.contains("# minted 2026-07-01"), "{rendered}");
        assert!(rendered.contains("access_token = \"old-captured\""));
        assert!(rendered.contains("refresh_token = \"r\""));
        let reparsed = Fleet::parse(&rendered).unwrap();
        assert_eq!(
            reparsed.accounts[0]
                .login
                .as_ref()
                .unwrap()
                .refresh_token
                .as_deref(),
            Some("r")
        );
        assert_eq!(reparsed.policy, PolicySettings::default());
    }

    #[test]
    fn an_empty_key_is_no_setup_key_and_an_unknown_rotation_key_is_ignored() {
        let fleet = Fleet::parse(
            "[[tokens]]\nname = \"a\"\nkey = \"\"\n[rotation]\nper_session_reserve = 0.02\n",
        )
        .unwrap();
        assert_eq!(fleet.accounts[0].setup_key, None);
        assert_eq!(fleet.accounts[0].login, None);
    }

    #[test]
    fn re_adding_an_account_keeps_its_login_grant() {
        let mut fleet = Fleet::default();
        fleet.accounts.push(login_account("acct", HOUR_MS));
        fleet.add_setup_key("acct", "sk-ant-oat01-new-setup".into());
        assert_eq!(fleet.accounts.len(), 1);
        assert_eq!(
            fleet.accounts[0].setup_key.as_deref(),
            Some("sk-ant-oat01-new-setup")
        );
        assert!(fleet.accounts[0].is_refreshable());
    }

    #[test]
    fn a_login_remembers_its_date_and_ages_out_of_warning_range() {
        let mut account = Account::new("acct");
        account.record_login(
            Grant {
                access_token: "a".into(),
                refresh_token: Some("r".into()),
                expires_at: Some(9 * HOUR_MS),
                refresh_expires_at: None,
                scopes: Vec::new(),
            },
            HOUR_MS,
        );
        let login = account.login.as_ref().unwrap();
        assert_eq!(login.logged_in_at, Some(HOUR_MS));
        assert_eq!(login.age_days(HOUR_MS + 20 * 24 * HOUR_MS), Some(20));
        assert!(!login.is_ageing(HOUR_MS + 20 * 24 * HOUR_MS));
        assert!(login.is_ageing(HOUR_MS + 21 * 24 * HOUR_MS));
        // A refresh keeps the login date.
        account.apply_grant(
            Grant {
                access_token: "b".into(),
                ..Grant::default()
            },
            5 * HOUR_MS,
        );
        assert_eq!(account.login.as_ref().unwrap().logged_in_at, Some(HOUR_MS));
        let mut fleet = Fleet::default();
        fleet.accounts.push(account);
        let reparsed = Fleet::parse(&fleet.render("").unwrap()).unwrap();
        assert_eq!(
            reparsed.accounts[0].login.as_ref().unwrap().logged_in_at,
            Some(HOUR_MS)
        );
    }

    #[test]
    fn services_keep_their_comments_and_replace_by_name() {
        use crate::quota::Service;
        let existing = "[[services]]\n# the GLM coding plan\nname = \"glm\"\nservice = \"zai\"\nkey_file = \"~/.zai-key\"\n";
        let mut fleet = Fleet::parse(existing).unwrap();
        assert_eq!(
            fleet.services,
            [ServiceAccount::with_key_file(
                Service::Zai,
                "glm",
                "~/.zai-key"
            )]
        );
        fleet.upsert_service(ServiceAccount::with_key_file(
            Service::Kimi,
            "kimi",
            "~/.kimikey",
        ));
        fleet.upsert_service(ServiceAccount {
            label: Some("work".into()),
            ..ServiceAccount::with_key_file(Service::Zai, "glm", "~/.zai-key-2")
        });
        let names: Vec<&str> = fleet.services.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["glm", "kimi"], "a replaced account keeps its place");
        let rendered = fleet.render(existing).unwrap();
        assert!(rendered.contains("# the GLM coding plan"), "{rendered}");
        let reparsed = Fleet::parse(&rendered).unwrap();
        assert_eq!(reparsed.services, fleet.services);
        assert_eq!(
            reparsed.service_account("glm").unwrap().key_file.as_deref(),
            Some("~/.zai-key-2")
        );
        assert!(fleet.remove_service("glm"));
        assert!(!fleet.remove_service("glm"));
        let rendered = fleet.render(&rendered).unwrap();
        assert!(!rendered.contains("glm"), "{rendered}");
        assert!(Fleet::parse("[[services]]\nname = \"x\"\nservice = \"openai\"\n").is_err());
    }

    #[test]
    fn a_reported_refresh_expiry_wins_over_the_login_age_and_never_slides() {
        const DAY_MS: i64 = 24 * HOUR_MS;
        let mut account = Account::new("acct");
        account.record_login(
            Grant {
                access_token: "a".into(),
                refresh_token: Some("r".into()),
                refresh_expires_at: Some(30 * DAY_MS),
                ..Grant::default()
            },
            0,
        );
        let login = account.login.as_ref().unwrap();
        // Day 25 is past the 21-day heuristic but not within 3 days of the date.
        assert!(!login.is_ageing(25 * DAY_MS));
        assert!(!login.is_ageing(27 * DAY_MS - 1));
        assert!(login.is_ageing(27 * DAY_MS));

        // A refresh reporting a later date keeps the earlier one...
        account.apply_grant(
            Grant {
                access_token: "b".into(),
                refresh_expires_at: Some(40 * DAY_MS),
                ..Grant::default()
            },
            DAY_MS,
        );
        assert_eq!(
            account.login.as_ref().unwrap().refresh_expires_at,
            Some(30 * DAY_MS)
        );
        // ...and an earlier one replaces it; a refresh without one keeps it.
        account.apply_grant(
            Grant {
                access_token: "c".into(),
                refresh_expires_at: Some(29 * DAY_MS),
                ..Grant::default()
            },
            2 * DAY_MS,
        );
        account.apply_grant(
            Grant {
                access_token: "d".into(),
                ..Grant::default()
            },
            3 * DAY_MS,
        );
        assert_eq!(
            account.login.as_ref().unwrap().refresh_expires_at,
            Some(29 * DAY_MS)
        );

        // A new browser login starts a new lifetime, even a later one.
        account.record_login(
            Grant {
                access_token: "e".into(),
                refresh_token: Some("r2".into()),
                refresh_expires_at: Some(60 * DAY_MS),
                ..Grant::default()
            },
            30 * DAY_MS,
        );
        assert_eq!(
            account.login.as_ref().unwrap().refresh_expires_at,
            Some(60 * DAY_MS)
        );

        let mut fleet = Fleet::default();
        fleet.accounts.push(account);
        let rendered = fleet.render("").unwrap();
        assert!(rendered.contains("refresh_expires_at"));
        let reparsed = Fleet::parse(&rendered).unwrap();
        assert_eq!(
            reparsed.accounts[0]
                .login
                .as_ref()
                .unwrap()
                .refresh_expires_at,
            Some(60 * DAY_MS)
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_update_rereads_the_file_under_the_lock_and_leaves_it_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (path, lock) = (
            dir.path().join("tokens.toml"),
            dir.path().join("tokens.lock"),
        );
        std::fs::write(
            &path,
            "# kept\n[[tokens]]\nname = \"a\"\nkey = \"sk-ant-oat01-setup\"\n",
        )
        .unwrap();
        let grant = |refresh: &str| Grant {
            access_token: "access".into(),
            refresh_token: Some(refresh.into()),
            ..Grant::default()
        };
        Fleet::update_at(&path, &lock, |fleet| {
            fleet.ensure_account("a").record_login(grant("first"), 0);
            Ok(())
        })
        .unwrap();
        let refresh_token = |fleet: &Fleet, name: &str| {
            let login = fleet.account(name).unwrap().login.clone().unwrap();
            login.refresh_token.unwrap()
        };
        let (saved, seen) = Fleet::update_at(&path, &lock, |fleet| {
            assert!(
                FileLock::try_acquire(&lock).unwrap().is_none(),
                "the lock is held while the fleet is changed"
            );
            let seen = refresh_token(fleet, "a");
            fleet.add_setup_key("b", "sk-ant-oat01-other".into());
            Ok(seen)
        })
        .unwrap();
        assert_eq!(seen, "first", "the change starts from the file, not a copy");
        assert!(FileLock::try_acquire(&lock).unwrap().is_some());
        let on_disk = Fleet::load_from(&path).unwrap();
        assert_eq!(on_disk, saved);
        assert_eq!(refresh_token(&on_disk, "a"), "first");
        assert!(on_disk.account("b").is_some());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# kept\n"), "{text}");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // A change that fails writes nothing.
        let failed = Fleet::update_at(&path, &lock, |fleet| -> Result<()> {
            fleet.remove_account("a");
            anyhow::bail!("no")
        });
        assert!(failed.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn no_credential_is_shown_when_an_account_is_formatted() {
        let mut fleet = Fleet::default();
        fleet.accounts.push(login_account("acct", HOUR_MS));
        let account = &fleet.accounts[0];
        let grant = Grant {
            access_token: "sk-ant-oat01-granted".into(),
            refresh_token: Some("sk-ant-ort01-granted".into()),
            ..Grant::default()
        };
        let shown = format!(
            "{fleet:?} {fleet:#?} {:?} {:?} {grant:?}",
            account.credential(0).unwrap(),
            Credential::Setup(account.setup_key.as_deref().unwrap()),
        );
        for secret in [
            "sk-ant-oat01-setup-acct",
            "sk-ant-oat01-access-acct",
            "sk-ant-ort01-refresh",
            "sk-ant-oat01-granted",
            "sk-ant-ort01-granted",
        ] {
            assert!(!shown.contains(secret), "{secret} in {shown}");
        }
        // What is held is still said, and the rest still shown.
        assert!(shown.contains(r#"setup_key: Some("<set>")"#), "{shown}");
        assert!(shown.contains(r#"refresh_token: Some("<set>")"#), "{shown}");
        assert!(shown.contains("user:profile"), "{shown}");
        assert!(
            format!("{:?}", Account::new("bare")).contains("setup_key: None"),
            "a missing credential is not shown as held"
        );
    }

    #[test]
    fn render_round_trips_every_table() {
        let mut fleet = Fleet::default();
        fleet.accounts.push(login_account("acct", HOUR_MS));
        fleet.accounts.push(crate::account::Account {
            idle: Some(Idle {
                reason: "org disallows OAuth".into(),
                since: 7,
            }),
            ..login_account("unpaid", HOUR_MS)
        });
        fleet.services.push(crate::providers::ServiceAccount {
            refresh_token: Some("1//refresh".into()),
            access_token: Some("ya29.access".into()),
            expires_at: Some(HOUR_MS),
            ..crate::providers::ServiceAccount::with_key_file(
                crate::quota::Service::Antigravity,
                "agy",
                "unused",
            )
        });
        fleet.upsert_codex(CodexAccount {
            parked: true,
            ..codex_account("work", "~/.codex-homes/work")
        });
        fleet.launch.terminal = Some("iTerm2".into());
        let rendered = fleet.render("").unwrap();
        let reparsed = Fleet::parse(&rendered).unwrap();
        assert_eq!(reparsed, fleet);

        // Inline settings/rotation tables and inline comments survive render.
        let inline = "settings = { notifications = false }\nrotation = { codex_auto_move = false }\n[[tokens]]\nname = \"acct\" # keep inline comment\nkey = \"sk-ant-oat01-setup\"\n";
        let parsed = Fleet::parse(inline).unwrap();
        assert!(!parsed.launch.notifications);
        assert!(!parsed.policy.codex_auto_move);
        let rerendered = parsed.render(inline).unwrap();
        assert!(rerendered.contains("# keep inline comment"), "{rerendered}");
        assert_eq!(Fleet::parse(&rerendered).unwrap(), parsed);

        // Duplicate or blank names are refused.
        assert!(Fleet::parse("[[tokens]]\nname = \"  \"\n").is_err());
        assert!(Fleet::parse("[[tokens]]\nname = \"a\"\n[[tokens]]\nname = \"a\"\n").is_err());
    }
}
