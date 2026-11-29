//! One rotation cycle: observe, probe, decide, install, record.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};

use super::cadence::Cadence;
use super::lock::{RotationLock, is_paused};
use super::log::log;
use super::now_epoch;
use crate::account::{Account, Fleet, Idle};
use crate::anthropic::Client;
use crate::anthropic::probe::{self, PROBE_MODEL, PROBE_TIMEOUT};
use crate::claude::{keychain, settings as claude_settings};
use crate::history::EventKind;
use crate::observe;
use crate::policy::{self, Decision, Hold, Mode, Situation, Trigger};
use crate::quota::{ModelKey, Reading};
use crate::store::Store;

#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// Take the best account even over a healthy default.
    pub force: bool,
    /// Decide without writing anything; say what would have been written.
    pub dry_run: bool,
    /// A daemon tick: honours the cadence and skips the Keychain check.
    pub scheduled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Paused,
    /// The next probe was not due yet.
    NotDue,
    /// No account answered with quota.
    ProbeFailed,
    Held(Hold),
    Kept,
    /// Kept, but draining in place with nowhere better to land.
    Draining,
    NoneViable,
    WouldSwitch,
    Switched,
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub action: Action,
    pub mode: Mode,
    pub before: Option<String>,
    pub after: Option<String>,
    pub message: String,
}

impl Outcome {
    pub fn changed(&self) -> bool {
        self.action == Action::Switched
    }

    /// Worth printing from a daemon that otherwise stays quiet.
    pub fn is_notable(&self) -> bool {
        matches!(self.action, Action::Switched | Action::NoneViable)
    }

    fn held(
        action: Action,
        mode: Mode,
        current: Option<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            action,
            mode,
            before: current.clone(),
            after: current,
            message: message.into(),
        }
    }
}

/// Probe every account that is not parked, sample the startup model where
/// due, fold in carried samples and observed rejections, and store the
/// readings. Parked accounts get their refusal restated.
pub(crate) async fn probe_fleet(
    fleet: &Fleet,
    cadence: &mut Cadence,
    model: Option<&str>,
    now: f64,
    force: bool,
    sample: bool,
    store: bool,
) -> Vec<Reading> {
    let (due, parked) = askable(fleet, cadence, now, force);
    let sample_with = sample.then(|| probe::sample_model(model)).flatten();
    let to_sample: Vec<_> = match sample_with {
        Some(_) => due
            .iter()
            .copied()
            .filter(|account| {
                (force && account.profile_token((now * 1000.0) as i64).is_none())
                    || cadence.due_for_sample(account, &fleet.policy, now)
            })
            .collect(),
        None => Vec::new(),
    };
    let client = Client::shared();
    let at = now as i64;
    let probe_fut = async {
        if store {
            probe::probe_all(client, due.iter().copied(), PROBE_MODEL, PROBE_TIMEOUT, at).await
        } else {
            probe::probe_all_read_only(client, due.iter().copied(), PROBE_MODEL, PROBE_TIMEOUT, at)
                .await
        }
    };
    let (mut readings, samples) = futures::join!(
        probe_fut,
        probe::sample_all(
            client,
            to_sample.iter().copied(),
            sample_with.unwrap_or(PROBE_MODEL),
            PROBE_TIMEOUT,
            at
        ),
    );
    if store {
        let cache = crate::anthropic::profile::Cache::default();
        for account in &due {
            if account.profile_token(at * 1000).is_some() {
                let fresh_cedar = cache
                    .stored(
                        &account.name,
                        crate::anthropic::profile::Endpoint::CedarEmber,
                    )
                    .is_some_and(|(fetched_at, _)| {
                        fetched_at <= at
                            && at.saturating_sub(fetched_at)
                                < crate::anthropic::profile::MAX_AGE_SECS
                    });
                if !fresh_cedar {
                    let _ = crate::anthropic::resets::program(
                        client,
                        &cache,
                        account,
                        crate::anthropic::profile::Endpoint::CedarEmber,
                        crate::anthropic::profile::ReadPolicy::Cached,
                        at,
                    )
                    .await;
                }
            }
        }
    }
    for account in cadence.record_samples(&samples, now) {
        log(&format!(
            "target-model sample for {account} got no quota headers; next try in one interval"
        ));
    }
    cadence.apply_samples(&mut readings, now);
    fold_sample_drift(&mut readings, samples);
    if store {
        observe::apply(&mut readings);
        super::log::log_drift(&readings);
    }
    if store && let Ok(store) = Store::open() {
        for reading in &readings {
            let _ = store.insert(reading);
        }
    }
    readings.extend(
        parked
            .iter()
            .filter_map(|account| cadence.synthetic_refusal(account, now)),
    );
    readings.sort_by_key(|reading| {
        fleet
            .accounts
            .iter()
            .position(|account| account.name == reading.account)
    });
    readings
}

/// The accounts a cycle asks, and the parked ones whose refusal it restates.
/// Idle accounts are in neither.
fn askable<'a>(
    fleet: &'a Fleet,
    cadence: &Cadence,
    now: f64,
    force: bool,
) -> (Vec<&'a Account>, Vec<&'a Account>) {
    fleet
        .accounts
        .iter()
        .filter(|account| !account.is_idle())
        .partition(|account| force || !cadence.is_parked(account, now))
}

/// The accounts whose organization refused OAuth in `readings`, with the reason.
fn disallowed(readings: &[Reading]) -> Vec<(String, String)> {
    readings
        .iter()
        .filter_map(|reading| {
            let error = reading
                .error
                .as_ref()
                .filter(|error| error.is_org_disallowed())?;
            Some((reading.account.clone(), error.reason()))
        })
        .collect()
}

/// Idle every account whose organization refused OAuth in `readings`, and
/// take their readings out: an account that is not paid for is not part of
/// this cycle's decision. Returns the accounts idled.
pub(crate) fn idle_disallowed(readings: &mut Vec<Reading>, now: i64) -> Result<Vec<String>> {
    let disallowed = disallowed(readings);
    if disallowed.is_empty() {
        return Ok(Vec::new());
    }
    let (_, idled) = Fleet::update(|fleet| {
        let mut idled = Vec::new();
        for (name, reason) in &disallowed {
            if let Some(account) = fleet.account_mut(name)
                && account.idle.is_none()
            {
                account.idle = Some(Idle {
                    reason: reason.clone(),
                    since: now,
                });
                idled.push(name.clone());
            }
        }
        Ok(idled)
    })?;
    readings.retain(|reading| !disallowed.iter().any(|(name, _)| *name == reading.account));
    Ok(idled)
}

/// What a sample's headers carried that no parser knows belongs to the
/// account's read: the sample itself is kept only as its model window.
fn fold_sample_drift(readings: &mut [Reading], samples: Vec<Reading>) {
    for sample in samples {
        if let Some(reading) = readings
            .iter_mut()
            .find(|reading| reading.account == sample.account)
        {
            crate::drift::merge(&mut reading.unrecognized, sample.unrecognized);
        }
    }
}

/// `n/m quota readings; unavailable [cause: a, b; cause: c]`.
fn coverage_summary(readings: &[Reading], expected: usize) -> String {
    let available = readings
        .iter()
        .filter(|reading| reading.has_quota())
        .count();
    let mut by_reason = BTreeMap::<String, Vec<&str>>::new();
    for reading in readings.iter().filter(|reading| !reading.has_quota()) {
        let reason = reading
            .error
            .as_ref()
            .map_or_else(|| "no quota headers".to_string(), |error| error.reason());
        by_reason.entry(reason).or_default().push(&reading.account);
    }
    if by_reason.is_empty() {
        return format!("{available}/{expected} quota readings");
    }
    let groups: Vec<String> = by_reason
        .into_iter()
        .map(|(reason, accounts)| format!("{reason}: {}", accounts.join(", ")))
        .collect();
    format!(
        "{available}/{expected} quota readings; unavailable [{}]",
        groups.join("; ")
    )
}

/// `5h 32% left, 7d 25% left, Fable 7d 9% left`.
pub fn describe(reading: Option<&Reading>, model: Option<&ModelKey>) -> String {
    let Some(reading) = reading.filter(|reading| reading.has_quota()) else {
        return "quota unavailable".into();
    };
    let left = |left: Option<f64>| {
        left.map_or("unreported".to_string(), |left| {
            format!("{:.0}% left", left * 100.0)
        })
    };
    let session = match (reading.session_remaining(), reading.session_limit()) {
        (None, crate::quota::SessionLimit::Absent) => "none (no 5h limit)".to_string(),
        (remaining, _) => left(remaining),
    };
    let mut text = format!("5h {session}, 7d {}", left(reading.weekly_remaining()));
    let weekly = reading.weekly();
    for limit in reading.limits_for(model) {
        text.push_str(&format!(
            ", {} 7d {:.0}% left",
            limit.label,
            limit.room(weekly.as_ref()) * 100.0
        ));
    }
    text
}

/// Record that a scheduled probe is under way, so a restart mid-probe does
/// not start another at once.
fn reserve_probe(started: f64) -> Result<()> {
    let _lock = RotationLock::acquire()?;
    let mut cadence = Cadence::load();
    cadence.last_probe_epoch = started;
    cadence.save()
}

/// One cycle in two phases. The probe runs without the rotation lock: it is
/// seconds of network, and every launch and command that changes Claude's
/// settings would queue behind it. Only the decision and its writes hold the
/// lock, against a fresh read of the accounts, settings and cadence.
pub async fn run(fleet: &Fleet, options: Options) -> Result<Outcome> {
    fleet.policy.validate()?;
    if fleet.accounts.is_empty() {
        bail!(
            "No accounts configured. Use `tokeman claude login <name>` or `tokeman claude add <name> <key>` to add one."
        );
    }
    let reload = |fallback: &Fleet| -> Result<Fleet> {
        let configured = if !options.dry_run && crate::paths::accounts_file().exists() {
            Fleet::load().unwrap_or_else(|_| fallback.clone())
        } else {
            fallback.clone()
        };
        configured.policy.validate()?;
        if configured.accounts.is_empty() {
            bail!(
                "No accounts configured. Use `tokeman claude login <name>` or `tokeman claude add <name> <key>` to add one."
            );
        }
        // Idle accounts are not asked, counted or seated.
        let active = configured.without_idle();
        if active.accounts.is_empty() {
            bail!("Every account is idle. `tokeman claude wake <name>` puts one back in rotation.");
        }
        Ok(active)
    };
    let active = reload(fleet)?;
    let fleet = &active;
    let mut cadence = Cadence::load();
    cadence.retain(&fleet.accounts);
    let previous_mode = cadence.mode.unwrap_or(Mode::Normal);
    if is_paused() {
        return Ok(Outcome::held(
            Action::Paused,
            previous_mode,
            None,
            "rotation is paused",
        ));
    }
    let note = |message: &str| {
        if options.dry_run {
            crate::notice::notice(&format!("dry run: {message}"));
        } else {
            log(message);
        }
    };
    let (observed, dry_run_limits) = if options.dry_run {
        let (count, limits) = observe::scan_transcripts_dry_run(&fleet.accounts);
        (count, Some(limits))
    } else {
        match observe::scan_transcripts(&fleet.accounts) {
            Ok(observed) => (observed, None),
            Err(error) => {
                note(&format!(
                    "ERROR Claude admission feedback scan failed: {error:#}"
                ));
                (0, None)
            }
        }
    };
    if observed > 0 {
        note(&format!(
            "observed {observed} Claude quota rejection(s); reevaluating default now"
        ));
    }
    let settings = claude_settings::load()?;
    let model_raw = claude_settings::target_model(&settings).map(str::to_owned);
    let model = model_raw.as_deref().map(ModelKey::new);
    let pending_default_rejection = claude_settings::configured_token(&settings)
        .and_then(|value| fleet.account_holding(value))
        .is_some_and(|account| {
            observe::has_rejection_since(&account.name, cadence.last_probe_epoch)
        });
    let started = now_epoch();
    if options.scheduled && observed == 0 && !pending_default_rejection {
        let interval = cadence
            .probe_interval_secs
            .unwrap_or_else(|| fleet.policy.interval_secs(previous_mode))
            as f64;
        if started >= cadence.last_probe_epoch && started - cadence.last_probe_epoch < interval {
            return Ok(Outcome::held(
                Action::NotDue,
                previous_mode,
                None,
                format!("next probe is not due ({interval:.0}s cadence)"),
            ));
        }
        if !options.dry_run {
            reserve_probe(started)?;
        }
    }

    let now = now_epoch();
    // Only accounts actually asked this cycle update the backoff table; a
    // parked account's restated refusal is not a new failure.
    let probed: Vec<String> = fleet
        .accounts
        .iter()
        .filter(|account| options.force || !cadence.is_parked(account, now))
        .map(|account| account.name.clone())
        .collect();
    let mut readings = probe_fleet(
        fleet,
        &mut cadence,
        model_raw.as_deref(),
        now,
        options.force,
        !options.dry_run,
        !options.dry_run,
    )
    .await;
    if let Some(ref limits) = dry_run_limits {
        observe::apply_limits(&mut readings, limits);
    }
    if !options.dry_run {
        for account in idle_disallowed(&mut readings, now as i64)? {
            log(&format!(
                "{account}: its organization does not allow OAuth (not paid for); idled, nothing more is sent for it until `tokeman claude wake {account}`"
            ));
            cadence.backoff.remove(&account);
        }
    }
    let mut backoff = cadence.clone();
    let asked = readings
        .iter()
        .filter(|reading| probed.contains(&reading.account));
    for account in backoff.record_refusals(&fleet.accounts, asked, now) {
        note(&format!(
            "{account} refused authentication; rechecking on a backoff instead of every cycle"
        ));
    }
    for account in cadence
        .backoff
        .keys()
        .filter(|name| !backoff.backoff.contains_key(*name))
    {
        note(&format!(
            "{account} answered again; clearing authentication backoff"
        ));
    }
    if !options.dry_run {
        cadence.backoff = backoff.backoff;
    }

    // Decide and write under the lock, against what is on disk now: a token
    // refreshed, an account idled or the default changed by another command
    // while this cycle was probing is never overwritten.
    let _lock = (!options.dry_run).then(RotationLock::acquire).transpose()?;
    if !options.dry_run && is_paused() {
        return Ok(Outcome::held(
            Action::Paused,
            previous_mode,
            None,
            "rotation is paused",
        ));
    }
    let seated = if options.dry_run {
        active.clone()
    } else {
        reload(fleet)?
    };
    let mut cadence = if options.dry_run {
        cadence
    } else {
        let mut stored = Cadence::load();
        stored.merge_accounts(&cadence, &probed, &seated.accounts);
        stored
    };
    if !options.scheduled && !options.dry_run && keychain::suppress(false)? {
        log("suppressed short-lived /login Keychain auth before managed rotation");
    }
    let mut settings = claude_settings::load()?;
    let current_value = claude_settings::configured_token(&settings).map(str::to_owned);
    let current_name = current_value
        .as_deref()
        .and_then(|value| seated.account_holding(value))
        .map(|account| account.name.clone());

    if let Some(name) = current_name.as_deref()
        && !options.dry_run
    {
        let account = seated
            .account(name)
            .context("the managed default left the fleet")?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        if let Some(kind) = claude_settings::reinstall_reason(&settings, account, now_ms) {
            let event = claude_settings::install(&mut settings, account, now_ms, kind)?;
            claude_settings::commit(&settings, Some(event))?;
            if kind != EventKind::Repair {
                log(&format!(
                    "{}: {name} now offers {}",
                    kind.label(),
                    claude_settings::describe_credential(account, now_ms)
                ));
            }
        }
    }
    // Accounts idled or removed while probing are out of the decision.
    readings.retain(|reading| seated.account(&reading.account).is_some());

    let expected = seated
        .accounts
        .iter()
        .filter(|account| {
            readings
                .iter()
                .any(|reading| reading.account == account.name)
        })
        .count();
    let fleet = &seated;
    let complete = policy::complete(&readings, expected);
    let mode = policy::safe_mode_for(
        &readings,
        expected,
        &fleet.policy,
        previous_mode,
        model.as_ref(),
    );
    let current_reading = current_name
        .as_deref()
        .and_then(|name| readings.iter().find(|reading| reading.account == name));
    let active = current_name.clone().or_else(|| {
        current_value
            .as_ref()
            .map(|_| "unmanaged OAuth token".to_string())
    });
    let next_interval = policy::next_interval_secs(
        mode,
        current_reading,
        complete,
        &fleet.policy,
        model.as_ref(),
    );
    cadence.last_probe_epoch = started;
    cadence.mode = Some(mode);
    cadence.probe_interval_secs = Some(next_interval);
    cadence.consecutive_degraded_probes = if complete {
        0
    } else {
        cadence.consecutive_degraded_probes.saturating_add(1)
    };
    if options.dry_run {
        crate::notice::notice(&format!(
            "dry run: would record {} mode with the next probe in {next_interval}s",
            mode.label()
        ));
    } else {
        cadence.save()?;
    }

    if !readings.iter().any(Reading::has_quota) {
        let message = format!(
            "probe failed for every account; kept {}; retrying in {next_interval}s ({})",
            active.as_deref().unwrap_or("/login"),
            coverage_summary(&readings, expected)
        );
        note(&message);
        return Ok(Outcome::held(Action::ProbeFailed, mode, active, message));
    }
    if mode != previous_mode {
        note(&format!(
            "entered {} mode; sampling every {}s",
            mode.label(),
            fleet.policy.interval_secs(mode)
        ));
    }

    let situation = Situation {
        readings: &readings,
        expected,
        current: current_name.as_deref(),
        model: model.as_ref(),
        force: options.force,
    };
    let decision = policy::decide(&situation, &fleet.policy);
    let kept =
        |action, message: String| Ok(Outcome::held(action, mode, current_name.clone(), message));
    match decision {
        Decision::Hold(Hold::PartialProbe) => {
            let message = format!(
                "partial probe; kept default {}; retrying in {next_interval}s ({})",
                active.as_deref().unwrap_or("/login"),
                coverage_summary(&readings, expected)
            );
            note(&message);
            Ok(Outcome::held(
                Action::Held(Hold::PartialProbe),
                mode,
                active,
                message,
            ))
        }
        Decision::Hold(Hold::DefaultUnreadable) => {
            let message = format!(
                "default quota unavailable; kept {}; retrying in {next_interval}s ({})",
                current_name.as_deref().unwrap_or("default account"),
                coverage_summary(&readings, expected)
            );
            note(&message);
            kept(Action::Held(Hold::DefaultUnreadable), message)
        }
        Decision::Stay { healthy: true } => kept(
            Action::Kept,
            format!(
                "kept {} ({})",
                current_name.as_deref().unwrap_or("default account"),
                describe(current_reading, model.as_ref())
            ),
        ),
        Decision::Stay { healthy: false } => kept(
            Action::Draining,
            format!(
                "kept {} ({}; draining in place, no account above the landing floors)",
                current_name.as_deref().unwrap_or("default account"),
                describe(current_reading, model.as_ref())
            ),
        ),
        Decision::NoneViable => {
            let message = format!(
                "no viable account; kept {}",
                active.as_deref().unwrap_or("/login")
            );
            note(&message);
            Ok(Outcome::held(Action::NoneViable, mode, active, message))
        }
        Decision::Switch { to, trigger } => {
            let trigger_text = match trigger {
                Trigger::NoDefault => "no managed account was active".to_string(),
                Trigger::Forced => format!(
                    "forced best-account selection from {}",
                    describe(current_reading, None)
                ),
                Trigger::Refused => format!(
                    "authentication rejected ({})",
                    describe(current_reading, None)
                ),
                Trigger::SipFloor => format!(
                    "sip floor reached ({})",
                    describe(current_reading, model.as_ref())
                ),
                Trigger::NormalFloor => format!(
                    "normal floor reached ({})",
                    describe(current_reading, model.as_ref())
                ),
            };
            let message = format!(
                "switch {} -> {}; {trigger_text}; new {}",
                current_name.as_deref().unwrap_or("/login"),
                to.account,
                describe(Some(to), model.as_ref())
            );
            if options.dry_run {
                return Ok(Outcome {
                    action: Action::WouldSwitch,
                    mode,
                    before: current_name.clone(),
                    after: Some(to.account.clone()),
                    message: format!("would {message}"),
                });
            }
            if !options.scheduled && keychain::suppress(false)? {
                log("suppressed short-lived /login Keychain auth before credential switch");
            }
            let account = fleet
                .account(&to.account)
                .context("probe returned an account absent from the fleet")?;
            let now_ms = chrono::Utc::now().timestamp_millis();
            // Reload settings right before writing so concurrent Claude Code
            // edits during the network probe are preserved.
            let mut latest_settings = claude_settings::load()?;
            let event =
                claude_settings::install(&mut latest_settings, account, now_ms, EventKind::Switch)?;
            claude_settings::commit(&latest_settings, Some(event))?;
            log(&message);
            Ok(Outcome {
                action: Action::Switched,
                mode,
                before: current_name.clone(),
                after: Some(to.account.clone()),
                message,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::{ReadError, Service, SessionLimit, Source};
    use crate::testing::{FAR_FUTURE_MS, login_account, model_limit, reading, refused};

    const UNPAID: &str = r#"{"type":"error","error":{"type":"permission_error","message":"OAuth authentication is currently not allowed for this organization.","details":{"error_code":"oauth_not_allowed_for_organization"}}}"#;

    fn idle(name: &str) -> Account {
        Account {
            idle: Some(Idle {
                reason: "403 org disallows OAuth".into(),
                since: 1,
            }),
            ..login_account(name, FAR_FUTURE_MS)
        }
    }

    #[test]
    fn an_idle_account_is_neither_asked_nor_restated() {
        let fleet = Fleet {
            accounts: vec![
                login_account("paid", FAR_FUTURE_MS),
                idle("unpaid"),
                login_account("refused", FAR_FUTURE_MS),
            ],
            ..Fleet::default()
        };
        let mut cadence = Cadence::default();
        cadence.record_refusals(&fleet.accounts, [&refused("refused")], 100.0);
        let names = |accounts: Vec<&Account>| -> Vec<String> {
            accounts.into_iter().map(|a| a.name.clone()).collect()
        };
        let (due, parked) = askable(&fleet, &cadence, 101.0, false);
        assert_eq!(names(due), ["paid"]);
        assert_eq!(names(parked), ["refused"]);
        let (due, parked) = askable(&fleet, &cadence, 101.0, true);
        assert_eq!(names(due), ["paid", "refused"], "force does not wake it");
        assert!(parked.is_empty());
        assert_eq!(
            names(fleet.without_idle().accounts.iter().collect()),
            ["paid", "refused"]
        );
    }

    #[test]
    fn only_an_organizations_oauth_refusal_idles_an_account() {
        let http = |name: &str, status: u16, body: &str| {
            Reading::failed(
                Service::Claude,
                name,
                0,
                ReadError::Http {
                    status,
                    body: body.into(),
                },
            )
        };
        let readings = [
            http("unpaid", 403, UNPAID),
            http("forbidden", 403, "permission_error"),
            // A parked account's restated refusal quotes the old body under 401.
            http(
                "parked",
                401,
                &format!("authentication previously refused: {UNPAID}"),
            ),
            refused("revoked"),
            reading("fine", 0.1, 0.1),
        ];
        assert_eq!(
            disallowed(&readings),
            [("unpaid".to_string(), "403 org disallows OAuth".to_string())]
        );
    }

    #[test]
    fn a_reading_is_described_by_what_is_left_on_each_limit_that_counts() {
        let mut probed = reading("a", 0.68, 0.75);
        assert_eq!(describe(Some(&probed), None), "5h 32% left, 7d 25% left");
        // Fable at 82% of a limit half the weekly's size: 9% of the weekly
        // is left for it.
        let mut fable = model_limit("fable", "Fable", 0.82, Source::Profile);
        fable.share = Some(0.5);
        probed.limits.push(fable);
        let on_fable = ModelKey::new("claude-fable-5-1");
        assert_eq!(
            describe(Some(&probed), Some(&on_fable)),
            "5h 32% left, 7d 25% left, Fable 7d 9% left"
        );
        // A limit on another model is not this session's.
        let on_opus = ModelKey::new("claude-opus-4-8");
        assert_eq!(
            describe(Some(&probed), Some(&on_opus)),
            "5h 32% left, 7d 25% left"
        );
        // An account without a 5-hour limit, and one that did not report it.
        probed.set_session(None);
        probed.claude_mut().session_limit = SessionLimit::Absent;
        assert_eq!(
            describe(Some(&probed), None),
            "5h none (no 5h limit), 7d 25% left"
        );
        probed.claude_mut().session_limit = SessionLimit::Present;
        assert_eq!(describe(Some(&probed), None), "5h unreported, 7d 25% left");
        assert_eq!(describe(Some(&refused("a")), None), "quota unavailable");
        assert_eq!(describe(None, None), "quota unavailable");
    }

    #[test]
    fn coverage_counts_the_readings_with_quota_and_groups_the_rest_by_cause() {
        let timeout = |name: &str| {
            Reading::failed(
                Service::Claude,
                name,
                0,
                ReadError::Network {
                    message: "timed out".into(),
                },
            )
        };
        let readings = [
            reading("a", 0.1, 0.1),
            refused("b"),
            timeout("c"),
            timeout("d"),
            Reading::empty(Service::Claude, "e", 0),
        ];
        assert_eq!(
            coverage_summary(&readings, 5),
            "1/5 quota readings; unavailable [HTTP 401: b; network: c, d; no quota headers: e]"
        );
        assert_eq!(coverage_summary(&readings[..1], 1), "1/1 quota readings");
    }

    #[test]
    fn what_a_sample_did_not_recognise_joins_its_accounts_read() {
        let mut probed = Reading::empty(Service::Claude, "first@example.com", 10);
        probed.unrecognized = vec!["usage.zinc_parrot".to_owned()];
        let mut readings = vec![
            probed,
            Reading::empty(Service::Claude, "second@example.com", 10),
        ];
        let mut sample = Reading::empty(Service::Claude, "first@example.com", 10);
        sample.unrecognized = vec![
            "header anthropic-ratelimit-unified-7d_oi-burn-rate".to_owned(),
            "usage.zinc_parrot".to_owned(),
        ];
        let mut stray = Reading::empty(Service::Claude, "gone@example.com", 10);
        stray.unrecognized = vec!["header x".to_owned()];
        fold_sample_drift(&mut readings, vec![sample, stray]);
        assert_eq!(
            readings[0].unrecognized,
            [
                "header anthropic-ratelimit-unified-7d_oi-burn-rate",
                "usage.zinc_parrot"
            ]
        );
        assert!(readings[1].unrecognized.is_empty());
    }
}
