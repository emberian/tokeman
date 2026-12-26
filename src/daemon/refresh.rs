//! Renew login grants before they expire. A refresh token is single-use and
//! a refresh revokes the access token it replaces, so each account is
//! re-read under the fleet lock right before redeeming, the revocation is
//! recorded for attribution, and the new token is handed at once to every
//! place the old one was offered: `settings.json` when the account is the
//! default, and the account's pinned home (`tokeman claude run`).

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Result;

use super::lock::{RefreshLock, RotationLock};
use super::log::log;
use super::now_epoch;
use crate::account::{Account, Fleet};
use crate::anthropic::{Client, oauth};
use crate::claude::run as pinned;
use crate::claude::settings::{self as claude_settings, Settings};
use crate::history::{self, Event, EventKind};
use crate::paths;
use crate::util::one_line;

/// Per-account retry schedule for refreshes that failed transiently. Held in
/// the daemon's memory: a restart retrying at once is the right behaviour.
#[derive(Debug, Default)]
pub struct Backoff {
    accounts: BTreeMap<String, (u32, f64)>,
}

impl Backoff {
    fn allows(&self, account: &str, now: f64) -> bool {
        self.accounts
            .get(account)
            .is_none_or(|(_, next_attempt)| now >= *next_attempt)
    }

    /// Record a failure; true for the first in a streak.
    fn fail(&mut self, account: &str, now: f64) -> bool {
        let entry = self.accounts.entry(account.to_owned()).or_insert((0, 0.0));
        entry.0 = entry.0.saturating_add(1);
        entry.1 = now + (60.0 * 2f64.powi(entry.0.min(4) as i32 - 1)).min(600.0);
        entry.0 == 1
    }

    fn clear(&mut self, account: &str) {
        self.accounts.remove(account);
    }
}

#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub renewed: usize,
    pub permanent_failures: Vec<(String, String)>,
    pub transient_failures: Vec<(String, String)>,
}

impl Summary {
    pub fn changed(&self) -> usize {
        self.renewed + self.permanent_failures.len()
    }
}

/// Every file a renewal reads or writes. A test points each at a temp dir.
struct Places {
    accounts: PathBuf,
    accounts_lock: PathBuf,
    refresh_lock: PathBuf,
    rotation_lock: PathBuf,
    settings: PathBuf,
    history: PathBuf,
    homes: PathBuf,
}

impl Places {
    fn real() -> Self {
        Self {
            accounts: paths::accounts_file(),
            accounts_lock: paths::accounts_lock(),
            refresh_lock: paths::refresh_lock(),
            rotation_lock: paths::rotation_lock(),
            settings: paths::claude_settings(),
            history: paths::credential_history(),
            homes: paths::claude_homes(),
        }
    }
}

/// Refresh every grant that is due; returns how many accounts changed.
pub async fn refresh_due(backoff: &mut Backoff) -> Result<usize> {
    Ok(refresh_where(
        &Places::real(),
        Client::shared(),
        backoff,
        |account, now_ms| account.needs_refresh(now_ms),
    )
    .await?
    .changed())
}

/// Refresh one account, or every account with a login, now.
pub async fn refresh_now(name: Option<&str>) -> Result<Summary> {
    let fleet = Fleet::load()?;
    if let Some(target) = name {
        let Some(account) = fleet.account(target) else {
            anyhow::bail!("Account '{target}' not found");
        };
        if account.is_idle() {
            anyhow::bail!("Account '{target}' is idle; `tokeman claude wake {target}` first");
        }
        if !account.is_refreshable() {
            let reason = account
                .login
                .as_ref()
                .and_then(|login| login.error.as_deref())
                .unwrap_or("has no refreshable login; run `tokeman claude login`");
            anyhow::bail!("Account '{target}' cannot be refreshed ({reason})");
        }
    }
    let mut backoff = Backoff::default();
    refresh_where(
        &Places::real(),
        Client::shared(),
        &mut backoff,
        |account, _| account.is_refreshable() && name.is_none_or(|name| account.name == name),
    )
    .await
}

/// Refresh `name` only when its grant is due. A launch calls this: a fresh
/// grant takes no lock and sends nothing, and launches queued behind one
/// that just renewed the grant see it renewed and skip, instead of each
/// redeeming again and revoking the token the previous launch handed out.
pub async fn refresh_if_due(name: &str) -> Result<Summary> {
    refresh_where(
        &Places::real(),
        Client::shared(),
        &mut Backoff::default(),
        |account, now_ms| due_for_launch(account, name, now_ms),
    )
    .await
}

fn due_for_launch(account: &Account, name: &str, now_ms: i64) -> bool {
    account.name == name && account.needs_refresh(now_ms)
}

async fn refresh_where(
    places: &Places,
    client: &Client,
    backoff: &mut Backoff,
    due: impl Fn(&Account, i64) -> bool,
) -> Result<Summary> {
    let now = now_epoch();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let initial = Fleet::load_from(&places.accounts)?;
    let names: Vec<String> = initial
        .accounts
        .iter()
        .filter(|account| {
            !account.is_idle() && due(account, now_ms) && backoff.allows(&account.name, now)
        })
        .map(|account| account.name.clone())
        .collect();
    if names.is_empty() {
        return Ok(Summary::default());
    }
    // Redemption is serialized on its own lock; the rotation lock is taken
    // only to record each change and re-offer the credential.
    let _lock = RefreshLock::acquire_at(&places.refresh_lock)?;
    let mut summary = Summary::default();
    for name in names {
        let current_fleet = Fleet::load_from(&places.accounts)?;
        // Ensure the account file can be rendered before redeeming a single-use token.
        current_fleet.render("")?;
        let Some(account) = current_fleet.account(&name) else {
            continue;
        };
        if account.is_idle() || !due(account, chrono::Utc::now().timestamp_millis()) {
            continue;
        }
        let Some(login) = account.login.as_ref() else {
            continue;
        };
        let Some(refresh_token) = login.refresh_token.clone() else {
            continue;
        };
        let scopes = login.scopes.clone();
        match oauth::refresh(client, &refresh_token, &scopes).await {
            Ok(grant) => {
                let (_, replaced) =
                    Fleet::update_at(&places.accounts, &places.accounts_lock, |fleet| {
                        let Some(account) = fleet.account_mut(&name) else {
                            return Ok(None);
                        };
                        let current_rt = account
                            .login
                            .as_ref()
                            .and_then(|l| l.refresh_token.as_deref());
                        // If a concurrent browser login wrote a newer refresh token while
                        // this request was in flight, keep the newer login.
                        if current_rt != Some(refresh_token.as_str()) {
                            return Ok(None);
                        }
                        let old = account.login.as_ref().and_then(|l| l.access_token.clone());
                        account.apply_grant(grant, chrono::Utc::now().timestamp_millis());
                        Ok(Some(old))
                    })?;
                backoff.clear(&name);
                if let Some(replaced) = replaced {
                    summary.renewed += 1;
                    reoffer(places, &name, replaced.as_deref());
                }
            }
            Err(error) if oauth::is_permanent(&error) => {
                let reason = one_line(&format!("{error:#}"), 160);
                let (_, fallback) =
                    Fleet::update_at(&places.accounts, &places.accounts_lock, |fleet| {
                        let Some(account) = fleet.account_mut(&name) else {
                            return Ok(None);
                        };
                        let current_rt = account
                            .login
                            .as_ref()
                            .and_then(|l| l.refresh_token.as_deref());
                        if current_rt != Some(refresh_token.as_str()) {
                            return Ok(None);
                        }
                        let fallback = if account.setup_key.is_some() {
                            "its setup key"
                        } else {
                            "nothing"
                        };
                        if let Some(login) = account.login.as_mut() {
                            login.error = Some(reason.clone());
                        }
                        Ok(Some(fallback))
                    })?;
                if let Some(fallback) = fallback {
                    summary
                        .permanent_failures
                        .push((name.clone(), reason.clone()));
                    log(&format!(
                        "ERROR login for {name} was refused permanently ({reason}); it falls back to {fallback} until `tokeman claude login {name}`"
                    ));
                    reoffer(places, &name, None);
                }
            }
            Err(error) => {
                let reason = one_line(&format!("{error:#}"), 160);
                summary
                    .transient_failures
                    .push((name.clone(), reason.clone()));
                if backoff.fail(&name, now) {
                    log(&format!(
                        "login refresh for {name} failed; retrying with backoff ({reason})"
                    ));
                }
            }
        }
    }
    Ok(summary)
}

/// `name`'s credential just changed: record the token the change revoked,
/// and hand the new credential to the sessions that were offered the old
/// one, before the next account is renewed. Those sessions are refused from
/// their next request until this is done, and wait two minutes for it.
///
/// A failure here is logged and the sweep goes on: the grant is stored, the
/// next cycle re-seats the default, and the service's next wake catches the
/// pinned home up ([`pinned::reoffer`]).
fn reoffer(places: &Places, name: &str, revoked: Option<&str>) {
    let rotation = match RotationLock::acquire_at(&places.rotation_lock) {
        Ok(rotation) => rotation,
        Err(error) => {
            log(&format!(
                "ERROR could not re-offer {name}'s credential: {error:#}"
            ));
            return;
        }
    };
    let at = chrono::Utc::now();
    if let Some(old) = revoked
        && let Err(error) =
            history::append_to(&places.history, &Event::revoke(at.timestamp(), name, old))
    {
        log(&format!(
            "ERROR could not record credential history: {error:#}"
        ));
    }
    let fleet = match Fleet::load_from(&places.accounts) {
        Ok(fleet) => fleet,
        Err(error) => {
            log(&format!(
                "ERROR could not re-offer {name}'s credential: {error:#}"
            ));
            return;
        }
    };
    let now_ms = at.timestamp_millis();
    if let Some(account) = fleet.account(name)
        && let Err(error) = reoffer_default(places, account, revoked, now_ms)
    {
        log(&format!(
            "ERROR could not re-offer {name}'s credential in settings.json: {error:#}"
        ));
    }
    for reoffered in pinned::reoffer_in(&fleet, Some(name), &places.homes, now_ms) {
        log(&pinned::describe_reoffer(&fleet, &reoffered, now_ms));
    }
    drop(rotation);
}

/// Point `settings` at `account`'s current credential when they offer the
/// account now: a token it holds, or the one its renewal just `revoked`
/// (which no account holds any more, so it cannot be found by asking who
/// does). Returns why, and the history event to append once they are saved.
fn reoffer_default_in(
    settings: &mut Settings,
    account: &Account,
    revoked: Option<&str>,
    now_ms: i64,
) -> Result<Option<(EventKind, Event)>> {
    let offers_account = claude_settings::configured_token(settings)
        .is_some_and(|installed| account.holds(installed) || revoked == Some(installed));
    if !offers_account {
        return Ok(None);
    }
    let Some(kind) = claude_settings::reinstall_reason(settings, account, now_ms) else {
        return Ok(None);
    };
    let event = claude_settings::install(settings, account, now_ms, kind)?;
    Ok(Some((kind, event)))
}

/// After `account`'s credential changed, make sure the default's settings
/// entry offers its newest one, when `account` is the default.
fn reoffer_default(
    places: &Places,
    account: &Account,
    revoked: Option<&str>,
    now_ms: i64,
) -> Result<()> {
    let mut settings = claude_settings::load_from(&places.settings)?;
    let Some((kind, event)) = reoffer_default_in(&mut settings, account, revoked, now_ms)? else {
        return Ok(());
    };
    claude_settings::save_to(&places.settings, &settings)?;
    if let Err(error) = history::append_to(&places.history, &event) {
        log(&format!(
            "ERROR could not record credential history: {error:#}"
        ));
    }
    if !matches!(kind, EventKind::Refresh | EventKind::Repair) {
        log(&format!(
            "{}: {} now offers {}",
            kind.label(),
            account.name,
            claude_settings::describe_credential(account, now_ms)
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::post;

    use super::*;
    use crate::anthropic::testing::serve;
    use crate::claude::settings::{ACCOUNT, OAUTH_SCOPES};
    use crate::history::Fingerprint;
    use crate::testing::{HOUR_MS, login_account};

    const MINUTE_MS: i64 = 60 * 1000;

    fn places_in(dir: &Path) -> Places {
        Places {
            accounts: dir.join("tokens.toml"),
            accounts_lock: dir.join("tokens.lock"),
            refresh_lock: dir.join("refresh.lock"),
            rotation_lock: dir.join("rotate.lock"),
            settings: dir.join("claude/settings.json"),
            history: dir.join("history.jsonl"),
            homes: dir.join("homes"),
        }
    }

    /// The account file holding `accounts`.
    fn fleet_of(places: &Places, accounts: Vec<Account>) -> Fleet {
        Fleet::update_at(&places.accounts, &places.accounts_lock, |fleet| {
            fleet.accounts = accounts;
            Ok(())
        })
        .unwrap()
        .0
    }

    /// A token endpoint that renews every grant it is asked about, each
    /// with an access token of its own.
    fn renewing() -> Router {
        let issued = Arc::new(AtomicU32::new(0));
        Router::new().route(
            "/v1/oauth/token",
            post(move || {
                let n = issued.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    serde_json::json!({
                        "access_token": format!("sk-ant-oat01-renewed-{n}"),
                        "refresh_token": format!("sk-ant-ort01-renewed-{n}"),
                        "expires_in": 28_800,
                    })
                    .to_string()
                }
            }),
        )
    }

    /// The token a session reading the settings file at `path` sends next.
    fn offered(path: &Path) -> Option<String> {
        claude_settings::configured_token(&claude_settings::load_from(path).unwrap())
            .map(str::to_owned)
    }

    fn access_token(fleet: &Fleet, name: &str) -> String {
        let login = fleet.account(name).unwrap().login.as_ref().unwrap();
        login.access_token.clone().unwrap()
    }

    fn history_of(places: &Places) -> Vec<Event> {
        std::fs::read_to_string(&places.history)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// Start a `tokeman claude run` session on `name`: its home is written
    /// as a launch writes it. Returns the home's settings file.
    fn pin(places: &Places, fleet: &Fleet, name: &str, now_ms: i64) -> PathBuf {
        pinned::prepare_in(
            fleet,
            fleet.account(name).unwrap(),
            now_ms,
            places.settings.parent().unwrap(),
            &places.homes,
            vec!["--model".into(), "claude-fable-5-2".into()],
        )
        .unwrap();
        places.homes.join(name).join("settings.json")
    }

    /// The incident of 2026-12-26: every login was renewed at 06:16, the
    /// renewal revoked the tokens the `tokeman claude run` sessions held, and
    /// nothing told their homes. A session sends what its home's
    /// settings.json offers at its next request, so that file is what this
    /// asserts on, after a real sweep against a token endpoint.
    #[tokio::test]
    async fn a_session_started_before_a_renewal_is_offered_the_renewed_token() {
        let dir = tempfile::tempdir().unwrap();
        let places = places_in(dir.path());
        let now_ms = chrono::Utc::now().timestamp_millis();
        let fleet = fleet_of(
            &places,
            vec![
                login_account("default@x", now_ms + 10 * MINUTE_MS),
                login_account("pinned@x", now_ms + 10 * MINUTE_MS),
                login_account("fresh@x", now_ms + 7 * HOUR_MS),
            ],
        );
        let mut settings = Settings::new();
        let default = fleet.account("default@x").unwrap();
        claude_settings::install(&mut settings, default, now_ms, EventKind::Switch).unwrap();
        claude_settings::save_to(&places.settings, &settings).unwrap();
        let pinned_home = pin(&places, &fleet, "pinned@x", now_ms);
        let fresh_home = pin(&places, &fleet, "fresh@x", now_ms);
        assert_eq!(
            offered(&pinned_home).as_deref(),
            Some("sk-ant-oat01-access-pinned@x"),
            "the session starts on the token its launch found"
        );
        let fresh_before = std::fs::read(&fresh_home).unwrap();

        let client = serve(renewing()).await;
        let summary = refresh_where(
            &places,
            &client,
            &mut Backoff::default(),
            |account, now_ms| account.needs_refresh(now_ms),
        )
        .await
        .unwrap();
        assert_eq!(summary.renewed, 2, "the two grants near expiry");

        let renewed = Fleet::load_from(&places.accounts).unwrap();
        let new_pinned = access_token(&renewed, "pinned@x");
        assert!(new_pinned.starts_with("sk-ant-oat01-renewed-"));
        assert_eq!(
            offered(&pinned_home),
            Some(new_pinned),
            "the running session's home offers the renewed token"
        );
        let home = claude_settings::load_from(&pinned_home).unwrap();
        assert_eq!(claude_settings::env(&home, ACCOUNT), Some("pinned@x"));
        assert_eq!(
            claude_settings::target_model(&home),
            Some("claude-fable-5-2"),
            "everything else the launch wrote stays"
        );
        assert_eq!(
            std::fs::read(&fresh_home).unwrap(),
            fresh_before,
            "a home whose account was not renewed is not rewritten"
        );
        assert!(!places.homes.join("default@x").exists());

        // The default is re-offered as the same account, not left for the
        // next cycle to seat somebody from scratch.
        let new_default = access_token(&renewed, "default@x");
        assert_eq!(offered(&places.settings), Some(new_default.clone()));
        let history: Vec<_> = history_of(&places)
            .into_iter()
            .map(|event| {
                (
                    event.kind,
                    event.account.unwrap(),
                    event.fingerprint.unwrap(),
                )
            })
            .collect();
        let of = |token: &str| Fingerprint::of(token);
        assert_eq!(
            history,
            [
                (
                    EventKind::Revoke,
                    "default@x".to_owned(),
                    of("sk-ant-oat01-access-default@x")
                ),
                (EventKind::Refresh, "default@x".to_owned(), of(&new_default)),
                (
                    EventKind::Revoke,
                    "pinned@x".to_owned(),
                    of("sk-ant-oat01-access-pinned@x")
                ),
            ]
        );
    }

    #[tokio::test]
    async fn a_login_refused_for_good_leaves_its_sessions_on_the_setup_key() {
        let dir = tempfile::tempdir().unwrap();
        let places = places_in(dir.path());
        let now_ms = chrono::Utc::now().timestamp_millis();
        let fleet = fleet_of(&places, vec![login_account("a@x", now_ms + 10 * MINUTE_MS)]);
        let mut settings = Settings::new();
        let account = fleet.account("a@x").unwrap();
        claude_settings::install(&mut settings, account, now_ms, EventKind::Switch).unwrap();
        claude_settings::save_to(&places.settings, &settings).unwrap();
        let home = pin(&places, &fleet, "a@x", now_ms);

        let refusing = Router::new().route(
            "/v1/oauth/token",
            post(|| async { (StatusCode::BAD_REQUEST, r#"{"error":"invalid_grant"}"#) }),
        );
        let client = serve(refusing).await;
        let summary = refresh_where(
            &places,
            &client,
            &mut Backoff::default(),
            |account, now_ms| account.needs_refresh(now_ms),
        )
        .await
        .unwrap();
        assert_eq!(summary.permanent_failures.len(), 1);

        for path in [&home, &places.settings] {
            assert_eq!(offered(path).as_deref(), Some("sk-ant-oat01-setup-a@x"));
            let settings = claude_settings::load_from(path).unwrap();
            assert_eq!(claude_settings::env(&settings, OAUTH_SCOPES), None);
        }
    }

    /// Why the renewal names the token it revoked: by the time the default
    /// is re-offered, no account holds what settings.json offers.
    #[test]
    fn the_default_is_found_by_the_token_its_renewal_revoked() {
        let now_ms = 100 * HOUR_MS;
        let mut account = login_account("a", now_ms + 10 * MINUTE_MS);
        let mut settings = Settings::new();
        claude_settings::install(&mut settings, &account, now_ms, EventKind::Switch).unwrap();
        let old = access_token_of(&account);
        account.apply_grant(
            crate::account::Grant {
                access_token: "sk-ant-oat01-renewed".into(),
                expires_at: Some(now_ms + 8 * HOUR_MS),
                ..Default::default()
            },
            now_ms,
        );

        let untouched = settings.clone();
        let other = login_account("b", now_ms + 8 * HOUR_MS);
        assert!(
            reoffer_default_in(&mut settings, &other, Some("sk-ant-oat01-access-b"), now_ms)
                .unwrap()
                .is_none(),
            "another account's renewal leaves the default alone"
        );
        assert!(
            reoffer_default_in(&mut settings, &account, None, now_ms)
                .unwrap()
                .is_none(),
            "the renewed account no longer holds the offered token"
        );
        assert_eq!(settings, untouched);

        let (kind, event) = reoffer_default_in(&mut settings, &account, Some(&old), now_ms)
            .unwrap()
            .expect("the default is the renewed account");
        assert_eq!(kind, EventKind::Refresh);
        assert_eq!(event.account.as_deref(), Some("a"));
        assert_eq!(
            claude_settings::configured_token(&settings),
            Some("sk-ant-oat01-renewed")
        );
        assert!(
            reoffer_default_in(&mut settings, &account, Some(&old), now_ms)
                .unwrap()
                .is_none(),
            "nothing is left to do"
        );
    }

    fn access_token_of(account: &Account) -> String {
        let login = account.login.as_ref().unwrap();
        login.access_token.clone().unwrap()
    }

    #[test]
    fn a_launch_renews_only_its_own_grant_and_only_when_due() {
        let now = 100 * HOUR_MS;
        let fresh = login_account("a", now + 7 * HOUR_MS);
        assert!(
            !due_for_launch(&fresh, "a", now),
            "a grant hours from expiry is used as is"
        );
        let expiring = login_account("a", now + 10 * 60 * 1000);
        assert!(due_for_launch(&expiring, "a", now));
        assert!(
            !due_for_launch(&expiring, "b", now),
            "another account's launch leaves it alone"
        );
        let expired = login_account("a", now - 1);
        assert!(due_for_launch(&expired, "a", now));
    }

    #[test]
    fn transient_refresh_failures_back_off_a_minute_then_double_to_ten() {
        let mut backoff = Backoff::default();
        assert!(backoff.fail("a", 0.0));
        assert!(!backoff.allows("a", 30.0));
        assert!(backoff.allows("a", 60.0));
        assert!(!backoff.fail("a", 60.0));
        assert!(!backoff.allows("a", 170.0));
        for _ in 0..5 {
            backoff.fail("a", 1_000.0);
        }
        // The step caps at 2^3 minutes (480 s).
        assert!(!backoff.allows("a", 1_479.0));
        assert!(backoff.allows("a", 1_480.0));
        backoff.clear("a");
        assert!(backoff.allows("a", 0.0));
    }
}
