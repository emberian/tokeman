//! What Claude Code itself reports about quota: the sessions the SessionStart
//! hook binds to an account, and the rate-limit rejections found in their
//! transcripts. The admission state file is written only here.
//!
//! A rejection is charged to the account settings offered when it happened
//! (the credential timeline), since a live process spends the current
//! default; the hook's binding is the fallback when the timeline is empty.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{
    DateTime, Datelike, Duration as ChronoDuration, Local, NaiveDate, NaiveDateTime, NaiveTime,
    TimeZone, Utc,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::account::Account;
use crate::claude::sessions;
use crate::claude::settings::{self, ACCOUNT as ACCOUNT_ENV};
use crate::fs::{FileLock, read_if_present, write_atomic};
use crate::history;
use crate::paths;
use crate::quota::{self, Limit, ModelKey, Reading, Scope, Source, Span, Verdict, Window};

/// Declares whether a session spends this machine's Anthropic subscription,
/// overriding the base-URL check: 1 for a session reaching Anthropic through
/// a gateway, 0 to keep a session out of the admission state.
pub const SPENDS_ENV: &str = "TOKEMAN_SESSION_SPENDS";
const BASE_URL_ENV: &str = "ANTHROPIC_BASE_URL";
const SESSION_RETENTION: ChronoDuration = ChronoDuration::days(14);
/// A rejection without a parsable reset is assumed to last this long.
const SESSION_FALLBACK: ChronoDuration = ChronoDuration::hours(6);
const WEEKLY_FALLBACK: ChronoDuration = ChronoDuration::days(8);
/// The hook has five seconds in total; its two `ps` lookups run together.
const HOOK_PS_TIMEOUT: Duration = Duration::from_secs(3);

/// Which limit a rejection names. `General` is the account-wide window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    Opus,
    Sonnet,
    /// Metered by its own weekly limit (`7d_oi`).
    Fable,
    Mythos,
    General,
}

impl Family {
    pub fn of(model: &str) -> Self {
        quota::Family::of(model).map_or(Self::General, Self::from)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Opus => "Opus",
            Self::Sonnet => "Sonnet",
            Self::Fable => "Fable",
            Self::Mythos => "Mythos",
            Self::General => "general",
        }
    }

    /// The per-model weekly bucket family, if this is one.
    pub fn metered(self) -> Option<quota::Family> {
        match self {
            Self::Opus => Some(quota::Family::Opus),
            Self::Sonnet => Some(quota::Family::Sonnet),
            Self::Fable => Some(quota::Family::Fable),
            Self::Mythos => Some(quota::Family::Mythos),
            Self::General => None,
        }
    }
}

impl From<quota::Family> for Family {
    fn from(family: quota::Family) -> Self {
        match family {
            quota::Family::Opus => Self::Opus,
            quota::Family::Sonnet => Self::Sonnet,
            quota::Family::Fable => Self::Fable,
            quota::Family::Mythos => Self::Mythos,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum LimitWindow {
    #[serde(rename = "five-hour")]
    Session,
    #[serde(rename = "weekly")]
    Weekly,
}

impl LimitWindow {
    pub fn label(self) -> &'static str {
        match self {
            Self::Session => "5h",
            Self::Weekly => "weekly",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LimitSource {
    #[serde(rename = "observed Claude rejection")]
    Observed,
    #[serde(rename = "manual quarantine")]
    Manual,
}

/// One exhausted window, as a transcript or a quarantine reported it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservedLimit {
    pub account: String,
    #[serde(rename = "model")]
    pub family: Family,
    /// The concrete model, for a weekly rejection; `None` constrains the
    /// whole family.
    #[serde(
        rename = "model_id",
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "normalized_key"
    )]
    pub model: Option<ModelKey>,
    pub window: LimitWindow,
    pub observed_at: i64,
    #[serde(rename = "reset")]
    pub resets_at: i64,
    pub session_id: Option<String>,
    pub source: LimitSource,
}

/// Older files hold the raw model id (`claude-opus-4-8`); read it as a key.
fn normalized_key<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ModelKey>, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?
        .map(|model| ModelKey::new(&model))
        .filter(|key| !key.is_empty()))
}

impl ObservedLimit {
    pub fn active_at(&self, now: i64) -> bool {
        self.resets_at > now
    }

    /// `Opus 4.8`, or the family for a family-wide limit.
    pub fn subject(&self) -> String {
        match &self.model {
            Some(model) => model_label(model),
            None => self.family.label().to_owned(),
        }
    }

    pub fn summary(&self) -> String {
        format!(
            "{} {} rejected until {}",
            self.subject(),
            self.window.label(),
            format_reset(self.resets_at)
        )
    }
}

/// `opus48` reads as `Opus 4.8`, the spelling the profile endpoint uses.
fn model_label(key: &ModelKey) -> String {
    match (key.family(), key.version()) {
        (Some(family), Some(version)) if key.as_str() != family.name() => {
            let (major, minor) = version.split_at(1);
            if minor.is_empty() {
                format!("{} {major}", family.label())
            } else {
                format!("{} {major}.{minor}", family.label())
            }
        }
        (Some(family), _) => family.label().to_owned(),
        (None, _) => key.to_string(),
    }
}

/// What the SessionStart hook recorded for one process.
#[derive(Debug, Clone, Serialize)]
pub struct Binding {
    pub session_id: String,
    pub account: String,
    pub transcript_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SessionBinding {
    session_id: String,
    account: String,
    transcript_path: PathBuf,
    #[serde(default)]
    cwd: Option<PathBuf>,
    /// The hook's `source`: startup, resume, clear, compact.
    #[serde(default)]
    source: Option<String>,
    observed_at: i64,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    process_started_at: Option<i64>,
    /// Transcript bytes already read; everything before the hook fired is
    /// history and never scanned.
    #[serde(default)]
    scan_offset: u64,
    /// The last model the transcript named, which a rejection belongs to.
    #[serde(default)]
    last_model: Option<String>,
}

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct AdmissionState {
    #[serde(default, deserialize_with = "crate::fs::lenient_map")]
    sessions: BTreeMap<String, SessionBinding>,
    #[serde(default, deserialize_with = "crate::fs::lenient_vec")]
    limits: Vec<ObservedLimit>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "crate::fs::lenient_vec"
    )]
    refills: Vec<Refill>,
}

/// A usage reset that went through. Kept after the walls it lifted are gone,
/// so a transcript scanned late cannot put one of them back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Refill {
    account: String,
    /// The windows refilled, as the reset endpoint names them (`seven_day`).
    windows: Vec<String>,
    at: i64,
}

impl Refill {
    /// Whether `limit` is a wall hit before this reset, in a window it refilled.
    fn lifts(&self, limit: &ObservedLimit) -> bool {
        self.account == limit.account
            && limit.observed_at <= self.at
            && self
                .windows
                .iter()
                .any(|window| match (window.as_str(), limit.window) {
                    ("five_hour", LimitWindow::Session) => true,
                    // Fable has its own cap inside the weekly limit.
                    ("seven_day", LimitWindow::Weekly) => limit.family != Family::Fable,
                    ("seven_day_overage_included", LimitWindow::Weekly) => {
                        limit.family == Family::Fable
                    }
                    ("seven_day_opus", LimitWindow::Weekly) => limit.family == Family::Opus,
                    ("seven_day_sonnet", LimitWindow::Weekly) => limit.family == Family::Sonnet,
                    _ => false,
                })
    }
}

#[derive(Debug, Deserialize)]
struct HookInput {
    session_id: String,
    transcript_path: PathBuf,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    source: Option<String>,
}

fn load_state() -> AdmissionState {
    read_if_present(&paths::admission_state())
        .ok()
        .flatten()
        .and_then(|contents| serde_json::from_str(&contents).ok())
        .unwrap_or_default()
}

fn save_state(state: &AdmissionState) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(state)?;
    bytes.push(b'\n');
    write_atomic(&paths::admission_state(), &bytes, 0o600)
}

fn lock() -> Result<FileLock> {
    FileLock::acquire_announced(&paths::admission_lock(), "the admission state lock")
}

fn prune(state: &mut AdmissionState, now: i64) {
    state.limits.retain(|limit| limit.active_at(now));
    let oldest = now - SESSION_RETENTION.num_seconds();
    state.refills.retain(|refill| refill.at >= oldest);
    state
        .sessions
        .retain(|_, session| session.observed_at >= oldest);
}

// Which sessions count.

fn parse_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn env_flag(name: &str) -> Option<bool> {
    std::env::var(name).ok().as_deref().and_then(parse_flag)
}

fn is_anthropic_base_url(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    // A bracketed IPv6 literal keeps its colons; only a trailing :port goes.
    let host = match host_port.rfind(':') {
        Some(index) if !host_port[index + 1..].contains(']') => &host_port[..index],
        _ => host_port,
    };
    let host = host
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    host == "anthropic.com" || host.ends_with(".anthropic.com")
}

/// Whether the session the hook fired for spends the subscription. Hooks
/// inherit the session's environment: a Bedrock, Vertex or third-party
/// endpoint session must not be bound to an Anthropic account, or its own
/// provider's limit messages would be charged to one.
fn spends_anthropic_quota() -> bool {
    spends(
        env_flag(SPENDS_ENV),
        ["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX"]
            .into_iter()
            .any(|flag| env_flag(flag).unwrap_or(false)),
        std::env::var(BASE_URL_ENV).ok().as_deref(),
    )
}

/// [`spends_anthropic_quota`] over what the environment said: the explicit
/// declaration, whether a Bedrock or Vertex flag is on, and the base URL.
fn spends(explicit: Option<bool>, other_provider: bool, base_url: Option<&str>) -> bool {
    if let Some(explicit) = explicit {
        return explicit;
    }
    if other_provider {
        return false;
    }
    match base_url.map(str::trim) {
        Some(url) if !url.is_empty() => is_anthropic_base_url(url),
        _ => true,
    }
}

// The SessionStart hook.

/// Record the session described by the hook's stdin for Claude process `pid`
/// (0 when unknown).
pub async fn record_session_from_hook(pid: u32, input: &[u8]) -> Result<()> {
    if !spends_anthropic_quota() {
        return Ok(());
    }
    let now = Utc::now().timestamp();
    let account = match history::account_at(&history::load(), now) {
        Some(Some(account)) => account,
        Some(None) => return Ok(()),
        None => match std::env::var(ACCOUNT_ENV) {
            Ok(account) if !account.trim().is_empty() => account,
            _ => return Ok(()),
        },
    };
    let input: HookInput =
        serde_json::from_slice(input).context("invalid Claude SessionStart hook input")?;
    if input.session_id.trim().is_empty() {
        bail!("Claude SessionStart hook omitted session_id");
    }

    let scan_offset = std::fs::metadata(&input.transcript_path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let (started_at, model) = if pid > 0 {
        process_facts(pid).await
    } else {
        (None, None)
    };
    let last_model = model
        .or_else(|| infer_last_model(&input.transcript_path, scan_offset))
        .or_else(configured_model);
    let binding = SessionBinding {
        session_id: input.session_id.clone(),
        account,
        transcript_path: input.transcript_path,
        cwd: input.cwd,
        source: input.source,
        observed_at: now,
        pid: (pid > 0).then_some(pid),
        process_started_at: started_at,
        scan_offset,
        last_model,
    };

    let _lock = lock()?;
    let mut state = load_state();
    prune(&mut state, now);
    state.sessions.insert(input.session_id, binding);
    save_state(&state)
}

/// When the process started and the `--model` on its command line.
async fn process_facts(pid: u32) -> (Option<i64>, Option<String>) {
    let pid = pid.to_string();
    let Ok(row) = sessions::ps(&["-p", &pid, "-o", "lstart=,command="], HOOK_PS_TIMEOUT).await
    else {
        return (None, None);
    };
    let fields: Vec<&str> = row.split_whitespace().collect();
    if fields.len() < 5 {
        return (None, None);
    }
    let started_at = sessions::parse_lstart(&fields[..5].join(" ")).map(|at| at.timestamp());
    (started_at, model_argument(&fields[5..]))
}

fn model_argument(fields: &[&str]) -> Option<String> {
    for (index, field) in fields.iter().enumerate() {
        if let Some(model) = field.strip_prefix("--model=") {
            return (!model.is_empty()).then(|| model.to_owned());
        }
        if *field == "--model" {
            return fields
                .get(index + 1)
                .filter(|model| !model.is_empty())
                .map(|model| (*model).to_owned());
        }
    }
    None
}

fn configured_model() -> Option<String> {
    let settings = settings::load().ok()?;
    settings::target_model(&settings).map(str::to_owned)
}

/// The last model named in the transcript's tail up to `through` bytes.
fn infer_last_model(path: &Path, through: u64) -> Option<String> {
    const TAIL_BYTES: u64 = 2 * 1024 * 1024;
    let file = File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut reader = BufReader::new(file);
    let mut raw = Vec::new();
    if through > TAIL_BYTES {
        reader.seek(SeekFrom::Start(through - TAIL_BYTES)).ok()?;
        // Skip the partial line we landed in.
        reader.read_until(b'\n', &mut raw).ok()?;
    }
    let mut last_model = None;
    while reader.stream_position().ok()? < through {
        raw.clear();
        if reader.read_until(b'\n', &mut raw).ok()? == 0 {
            break;
        }
        if let Ok(line) = std::str::from_utf8(&raw)
            && let Ok(value) = serde_json::from_str::<Value>(line)
        {
            update_last_model(&value, &mut last_model);
        }
    }
    last_model
}

fn update_last_model(value: &Value, last_model: &mut Option<String>) {
    if let Some(model) = value
        .get("message")
        .and_then(|message| message.get("model"))
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty() && *model != "<synthetic>")
    {
        *last_model = Some(model.to_owned());
    }
}

// Transcript scanning.

fn event_timestamp(value: &Value) -> Option<i64> {
    DateTime::parse_from_rfc3339(value.get("timestamp")?.as_str()?)
        .ok()
        .map(|value| value.timestamp())
}

/// The text of a top-level assistant `rate_limit` record.
fn rate_limit_message(value: &Value) -> Option<String> {
    if value.get("type")?.as_str()? != "assistant" || value.get("error")?.as_str()? != "rate_limit"
    {
        return None;
    }
    let content = value
        .get("message")?
        .get("content")?
        .as_array()?
        .iter()
        .filter_map(|block| {
            (block.get("type").and_then(Value::as_str) == Some("text"))
                .then(|| block.get("text").and_then(Value::as_str))
                .flatten()
        })
        .collect::<Vec<_>>()
        .join(" ");
    (!content.is_empty()).then_some(content)
}

fn limit_from_message(
    binding: &SessionBinding,
    message: &str,
    observed_at: i64,
) -> Option<ObservedLimit> {
    let lower = message.to_ascii_lowercase();
    let window = if lower.contains("weekly limit") {
        LimitWindow::Weekly
    } else if lower.contains("session limit") {
        LimitWindow::Session
    } else {
        return None;
    };
    let last_model = binding
        .last_model
        .as_deref()
        .filter(|model| !model.is_empty());
    let family = last_model.map_or(Family::General, Family::of);
    let resets_at = parse_reset_from_message(message, observed_at).unwrap_or_else(|| {
        observed_at
            + match window {
                LimitWindow::Session => SESSION_FALLBACK.num_seconds(),
                LimitWindow::Weekly => WEEKLY_FALLBACK.num_seconds(),
            }
    });
    Some(ObservedLimit {
        account: binding.account.clone(),
        family,
        // Weekly limits are per model: Opus 4.8 may reject while Opus 5 on the
        // same account succeeds. A session limit is account-wide.
        model: (window == LimitWindow::Weekly)
            .then(|| last_model.map(ModelKey::new))
            .flatten()
            .filter(|key| !key.is_empty()),
        window,
        observed_at,
        resets_at,
        session_id: Some(binding.session_id.clone()),
        source: LimitSource::Observed,
    })
}

/// Merge scanned rejections, less those a reset has lifted since. Returns how
/// many describe a newly exhausted window.
fn merge_scanned(state: &mut AdmissionState, incoming: Vec<ObservedLimit>) -> usize {
    let mut observed = 0;
    for limit in incoming {
        if !state.refills.iter().any(|refill| refill.lifts(&limit)) {
            observed += usize::from(merge_limit(&mut state.limits, limit));
        }
    }
    observed
}

/// Merge one rejection; `true` when it describes a newly exhausted window.
/// Repeated prompts against the same wall keep the first observation.
fn merge_limit(limits: &mut Vec<ObservedLimit>, incoming: ObservedLimit) -> bool {
    match limits.iter_mut().find(|existing| {
        existing.account == incoming.account
            && existing.family == incoming.family
            && existing.model == incoming.model
            && existing.window == incoming.window
    }) {
        Some(existing) => {
            if incoming.resets_at != existing.resets_at
                && incoming.observed_at >= existing.observed_at
            {
                *existing = incoming;
                true
            } else {
                false
            }
        }
        None => {
            limits.push(incoming);
            true
        }
    }
}

/// Read the transcript lines appended since the cursor. `account_at` says
/// which account settings offered at a moment: outer `None` keeps the
/// binding's account, inner `None` (no managed credential) drops the limit.
fn scan_binding(
    binding: &mut SessionBinding,
    now: i64,
    account_at: impl Fn(i64) -> Option<Option<String>>,
) -> Result<(Vec<ObservedLimit>, bool)> {
    let Ok(file) = File::open(&binding.transcript_path) else {
        return Ok((Vec::new(), false));
    };
    let Ok(metadata) = file.metadata() else {
        return Ok((Vec::new(), false));
    };
    if !metadata.is_file() {
        return Ok((Vec::new(), false));
    }
    let len = metadata.len();
    if len < binding.scan_offset {
        // Rewritten (compacted) transcript: skip its history; the next hook
        // sets an exact boundary again.
        binding.scan_offset = len;
        return Ok((Vec::new(), true));
    }
    if len == binding.scan_offset {
        return Ok((Vec::new(), false));
    }

    let mut reader = BufReader::new(file);
    reader.seek(SeekFrom::Start(binding.scan_offset))?;
    let mut raw = Vec::new();
    let mut incoming = Vec::new();
    loop {
        let line_start = reader.stream_position()?;
        raw.clear();
        if reader.read_until(b'\n', &mut raw)? == 0 {
            break;
        }
        if !raw.ends_with(b"\n") {
            // A record still being appended is read next time.
            reader.seek(SeekFrom::Start(line_start))?;
            break;
        }
        let line = String::from_utf8_lossy(&raw);
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        update_last_model(&value, &mut binding.last_model);
        let Some(message) = rate_limit_message(&value) else {
            continue;
        };
        let observed_at = event_timestamp(&value).unwrap_or(now);
        // A forked transcript carries older records past the byte boundary.
        if observed_at + 2 < binding.observed_at {
            continue;
        }
        let Some(mut limit) = limit_from_message(binding, &message, observed_at) else {
            continue;
        };
        match account_at(observed_at) {
            Some(Some(account)) => limit.account = account,
            Some(None) => continue,
            None => {}
        }
        incoming.push(limit);
    }
    let new_offset = reader.stream_position()?;
    let changed = new_offset != binding.scan_offset;
    binding.scan_offset = new_offset;
    Ok((incoming, changed))
}

/// Scan every bound session's transcript past its cursor. Returns how many
/// newly exhausted windows were seen, which a caller may rotate on at once.
pub fn scan_transcripts(accounts: &[Account]) -> Result<usize> {
    let _lock = lock()?;
    let mut state = load_state();
    let now = Utc::now().timestamp();
    prune(&mut state, now);
    let configured: HashSet<&str> = accounts
        .iter()
        .map(|account| account.name.as_str())
        .collect();
    let timeline = history::load();
    let mut incoming = Vec::new();
    let mut changed = false;
    for binding in state.sessions.values_mut() {
        let Ok((limits, scanned)) =
            scan_binding(binding, now, |at| history::account_at(&timeline, at))
        else {
            continue;
        };
        incoming.extend(
            limits
                .into_iter()
                .filter(|limit| configured.contains(limit.account.as_str())),
        );
        changed |= scanned;
    }
    changed |= !incoming.is_empty();
    let observed = merge_scanned(&mut state, incoming);
    if changed {
        save_state(&state)?;
    }
    Ok(observed)
}

/// In-memory transcript scan for `--dry-run`: never locks or writes the
/// admission state file.
pub fn scan_transcripts_dry_run(accounts: &[Account]) -> (usize, Vec<ObservedLimit>) {
    let mut state = load_state();
    let now = Utc::now().timestamp();
    prune(&mut state, now);
    let configured: HashSet<&str> = accounts
        .iter()
        .map(|account| account.name.as_str())
        .collect();
    let timeline = history::load();
    let mut incoming = Vec::new();
    for binding in state.sessions.values_mut() {
        if let Ok((limits, _)) = scan_binding(binding, now, |at| history::account_at(&timeline, at))
        {
            incoming.extend(
                limits
                    .into_iter()
                    .filter(|limit| configured.contains(limit.account.as_str())),
            );
        }
    }
    let observed = merge_scanned(&mut state, incoming);
    (observed, state.limits)
}

/// Whether `account` has an active observed rejection recorded at or after
/// `since_epoch`, so a scheduled daemon tick re-evaluates immediately even if
/// a CLI read advanced the transcript cursor first.
pub fn has_rejection_since(account: &str, since_epoch: f64) -> bool {
    active_limits()
        .iter()
        .any(|limit| limit.account == account && limit.observed_at as f64 >= since_epoch)
}

/// Limits whose reset is still ahead, ordered by account, family, model, window.
pub fn active_limits() -> Vec<ObservedLimit> {
    let now = Utc::now().timestamp();
    let mut limits: Vec<ObservedLimit> = load_state()
        .limits
        .into_iter()
        .filter(|limit| limit.active_at(now))
        .collect();
    limits.sort_by(|a, b| {
        a.account
            .cmp(&b.account)
            .then_with(|| a.family.cmp(&b.family))
            .then_with(|| a.model.cmp(&b.model))
            .then_with(|| a.window.cmp(&b.window))
    });
    limits
}

/// Overlay the active limits on probe readings.
pub fn apply(readings: &mut [Reading]) {
    let limits = active_limits();
    apply_limits(readings, &limits);
}

/// Overlay `limits` on probe readings.
pub fn apply_limits(readings: &mut [Reading], limits: &[ObservedLimit]) {
    for reading in readings {
        for limit in limits {
            if limit.account == reading.account {
                apply_limit(reading, limit);
            }
        }
    }
}

fn apply_limit(reading: &mut Reading, limit: &ObservedLimit) {
    let full = Window::new(1.0, limit.resets_at);
    match (limit.window, limit.family, &limit.model) {
        // A concrete model's wall constrains that model, not its family.
        (LimitWindow::Weekly, _, Some(model)) => reject_bucket(reading, model.clone(), full),
        (LimitWindow::Weekly, Family::General, None) => {
            if reading.error.is_none() {
                reject_shared(reading, Span::Weekly, full, "seven_day");
            }
        }
        // The same limit the `7d_oi` header and the profile report under.
        (LimitWindow::Weekly, family, None) => {
            if let Some(family) = family.metered() {
                reject_bucket(reading, ModelKey::family_wide(family), full);
            }
        }
        (LimitWindow::Session, _, _) => {
            if reading.error.is_none() {
                reject_shared(reading, Span::FiveHour, full, "five_hour");
            }
        }
    }
}

fn reject_shared(reading: &mut Reading, span: Span, window: Window, claim: &str) {
    reading.set_window(span, Scope::All, window, Source::Observed);
    let claude = reading.claude_mut();
    claude.verdict = Verdict::Rejected;
    claude.claim = Some(claim.into());
}

fn reject_bucket(reading: &mut Reading, key: ModelKey, window: Window) {
    let existing = reading.model_limit(&key).cloned();
    let label = existing
        .as_ref()
        .map_or_else(|| model_label(&key), |limit| limit.label.clone());
    let share = existing.as_ref().and_then(|limit| limit.share);
    let status = existing.and_then(|limit| limit.status);
    reading.set_limit(Limit {
        share,
        status,
        ..Limit::model(key, &label, window, Source::Observed)
    });
}

// Quarantine.

/// Record a limit by hand. `model` must belong to `family` when given.
pub fn quarantine(
    account: &str,
    family: Family,
    model: Option<ModelKey>,
    window: LimitWindow,
    resets_at: i64,
) -> Result<()> {
    let now = Utc::now().timestamp();
    check_quarantine(family, model.as_ref(), resets_at, now)?;
    let _lock = lock()?;
    let mut state = load_state();
    prune(&mut state, now);
    merge_limit(
        &mut state.limits,
        ObservedLimit {
            account: account.into(),
            family,
            model: model.filter(|key| !key.is_empty()),
            window,
            observed_at: now,
            resets_at,
            session_id: None,
            source: LimitSource::Manual,
        },
    );
    save_state(&state)
}

/// What a quarantine may record: a reset still ahead, and a model of the
/// family it is filed under.
fn check_quarantine(
    family: Family,
    model: Option<&ModelKey>,
    resets_at: i64,
    now: i64,
) -> Result<()> {
    if resets_at <= now {
        bail!("quarantine reset must be in the future");
    }
    if let Some(model) = model
        && Family::of(model.as_str()) != family
    {
        bail!(
            "model '{model}' does not belong to the {} family",
            family.label()
        );
    }
    Ok(())
}

/// Drop an account's limits, or only one family's. Returns how many went.
fn clear_limits(limits: &mut Vec<ObservedLimit>, account: &str, family: Option<Family>) -> usize {
    let before = limits.len();
    limits.retain(|limit| {
        limit.account != account || family.is_some_and(|family| limit.family != family)
    });
    before - limits.len()
}

/// Remove an account's limits, or only one family's. Returns how many went.
pub fn clear_quarantine(account: &str, family: Option<Family>) -> Result<usize> {
    let _lock = lock()?;
    let mut state = load_state();
    let removed = clear_limits(&mut state.limits, account, family);
    if removed > 0 {
        save_state(&state)?;
    }
    Ok(removed)
}

/// Record that a reset refilled `windows` of `account` at `at`, and drop the
/// limits it lifted, observed or manual. Returns how many went.
pub fn record_refill(account: &str, windows: &[String], at: i64) -> Result<usize> {
    let _lock = lock()?;
    let mut state = load_state();
    prune(&mut state, Utc::now().timestamp());
    let removed = refill(&mut state, account, windows, at);
    save_state(&state)?;
    Ok(removed)
}

fn refill(state: &mut AdmissionState, account: &str, windows: &[String], at: i64) -> usize {
    let refill = Refill {
        account: account.into(),
        windows: windows.to_vec(),
        at,
    };
    let before = state.limits.len();
    state.limits.retain(|limit| !refill.lifts(limit));
    state.refills.push(refill);
    before - state.limits.len()
}

/// The hook's record for a live process, matched by pid and start time
/// (within two seconds, the resolution `ps` reports).
pub fn binding_for_pid(pid: u32, started_at: i64) -> Option<Binding> {
    bound_to(load_state().sessions.into_values(), pid, started_at)
}

/// The newest of `sessions` recorded for this pid and start time.
fn bound_to(
    sessions: impl Iterator<Item = SessionBinding>,
    pid: u32,
    started_at: i64,
) -> Option<Binding> {
    sessions
        .filter(|binding| binding.pid == Some(pid))
        .filter(|binding| {
            binding
                .process_started_at
                .is_some_and(|started| (started - started_at).abs() <= 2)
        })
        .max_by_key(|binding| binding.observed_at)
        .map(|binding| Binding {
            session_id: binding.session_id,
            account: binding.account,
            transcript_path: binding.transcript_path,
        })
}

// Times.

/// An epoch from `--until`: RFC3339 or Unix seconds.
pub fn parse_reset_spec(value: &str) -> Result<i64> {
    if let Ok(epoch) = value.parse::<i64>() {
        return Ok(epoch);
    }
    DateTime::parse_from_rfc3339(value)
        .map(|value| value.timestamp())
        .with_context(|| format!("invalid reset '{value}'; use RFC3339 or a Unix timestamp"))
}

/// A wall-clock time in the local zone; the earlier reading when it is
/// ambiguous, `None` when it does not exist.
pub(crate) fn local_time(naive: NaiveDateTime) -> Option<DateTime<Local>> {
    let resolved = Local.from_local_datetime(&naive);
    resolved.single().or_else(|| resolved.earliest())
}

/// The reset in `resets Aug 1 at 9am (America/New_York)` (weekly) or
/// `resets 11pm (America/New_York)` (same day, else tomorrow).
fn parse_reset_from_message(message: &str, observed_at: i64) -> Option<i64> {
    let reset_text = message.split_once("resets ")?.1;
    let reset_text = reset_text.split(" (").next().unwrap_or(reset_text).trim();
    let observed = DateTime::from_timestamp(observed_at, 0)?.with_timezone(&Local);

    if let Some((date_text, time_text)) = reset_text.split_once(" at ") {
        let time = parse_clock(time_text)?;
        for year in [observed.year(), observed.year() + 1] {
            let Ok(date) = NaiveDate::parse_from_str(&format!("{year} {date_text}"), "%Y %b %e")
            else {
                continue;
            };
            let Some(local) = local_time(date.and_time(time)) else {
                continue;
            };
            if local.timestamp() > observed_at {
                return Some(local.timestamp());
            }
        }
        return None;
    }

    let time = parse_clock(reset_text)?;
    let date = observed.date_naive();
    let local = local_time(date.and_time(time))?;
    if local.timestamp() > observed_at {
        return Some(local.timestamp());
    }
    Some(local_time(date.succ_opt()?.and_time(time))?.timestamp())
}

/// `9am`, `11:30PM`.
fn parse_clock(value: &str) -> Option<NaiveTime> {
    let normalized = value.trim().to_ascii_uppercase();
    let (clock, suffix) = normalized
        .strip_suffix("AM")
        .map(|clock| (clock, "AM"))
        .or_else(|| normalized.strip_suffix("PM").map(|clock| (clock, "PM")))?;
    let (hour, minute) = match clock.split_once(':') {
        Some((hour, minute)) => (hour.parse::<u32>().ok()?, minute.parse::<u32>().ok()?),
        None => (clock.parse::<u32>().ok()?, 0),
    };
    if !(1..=12).contains(&hour) || minute >= 60 {
        return None;
    }
    let hour = match (hour, suffix) {
        (12, "AM") => 0,
        (12, "PM") => 12,
        (hour, "PM") => hour + 12,
        (hour, _) => hour,
    };
    NaiveTime::from_hms_opt(hour, minute, 0)
}

fn format_reset(reset: i64) -> String {
    DateTime::from_timestamp(reset, 0)
        .map(|value| {
            value
                .with_timezone(&Local)
                .format("%a %-I:%M%P")
                .to_string()
        })
        .unwrap_or_else(|| reset.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::model_limit;
    use serde_json::json;
    use std::io::Write;

    fn reading(name: &str) -> Reading {
        crate::testing::reading(name, 0.1, 0.2)
    }

    fn models(reading: &Reading) -> Vec<&Limit> {
        reading.models().collect()
    }

    fn binding(last_model: Option<&str>) -> SessionBinding {
        SessionBinding {
            session_id: "session".into(),
            account: "ember".into(),
            transcript_path: PathBuf::from("/nonexistent/transcript"),
            cwd: None,
            source: Some("resume".into()),
            observed_at: 1_785_185_840,
            pid: None,
            process_started_at: None,
            scan_offset: 0,
            last_model: last_model.map(str::to_owned),
        }
    }

    fn limit(family: Family, model: Option<&str>, window: LimitWindow) -> ObservedLimit {
        ObservedLimit {
            account: "ember".into(),
            family,
            model: model.map(ModelKey::new),
            window,
            observed_at: 1,
            resets_at: 2,
            session_id: None,
            source: LimitSource::Manual,
        }
    }

    const WEEKLY_MESSAGE: &str =
        "You've hit your weekly limit · resets Aug 1 at 9am (America/New_York)";

    #[test]
    fn anthropic_base_urls_are_recognised_and_third_parties_are_not() {
        let cases = [
            ("https://api.anthropic.com", true),
            ("https://api.anthropic.com/v1", true),
            ("https://api.anthropic.com:443/v1/messages", true),
            ("HTTPS://API.ANTHROPIC.COM/", true),
            ("https://anthropic.com", true),
            ("https://api.z.ai/api/anthropic", false),
            ("https://api.kimi.com/coding", false),
            ("https://cli-chat-proxy.grok.com", false),
            ("http://127.0.0.1:8317", false),
            ("http://localhost:8317/v1", false),
            ("https://api.anthropic.com.evil.test/v1", false),
            ("https://notanthropic.com", false),
            // What precedes an `@` is a login, not the host.
            ("https://api.anthropic.com@evil.test/v1", false),
            ("https://user:secret@api.anthropic.com/v1", true),
            ("http://[::1]:8317/v1", false),
        ];
        for (url, anthropic) in cases {
            assert_eq!(is_anthropic_base_url(url), anthropic, "{url}");
        }
    }

    #[test]
    fn only_a_session_that_reaches_anthropic_is_bound_to_an_account() {
        // Nothing set: Claude Code talks to Anthropic.
        assert!(spends(None, false, None));
        assert!(spends(None, false, Some("  ")));
        // Bedrock, Vertex and a third-party endpoint spend someone else's quota.
        assert!(!spends(None, true, None));
        assert!(!spends(None, true, Some("https://api.anthropic.com")));
        assert!(!spends(None, false, Some("https://api.z.ai/api/anthropic")));
        assert!(spends(None, false, Some(" https://api.anthropic.com/v1 ")));
        // TOKEMAN_SESSION_SPENDS overrides both ways: a gateway to
        // Anthropic, and a session to be left out.
        assert!(spends(Some(true), true, Some("http://127.0.0.1:8317")));
        assert!(!spends(Some(false), false, None));
    }

    #[test]
    fn env_flag_parses_the_usual_spellings() {
        assert_eq!(env_flag("TOKEMAN_TEST_FLAG_UNSET_XYZ"), None);
        for (raw, want) in [
            ("1", true),
            ("true", true),
            ("YES", true),
            (" on ", true),
            ("0", false),
            ("false", false),
            ("No", false),
            ("off", false),
        ] {
            assert_eq!(parse_flag(raw), Some(want), "raw={raw:?}");
        }
        assert_eq!(parse_flag("banana"), None);
    }

    #[test]
    fn reset_messages_parse_dates_and_roll_bare_clocks_to_tomorrow() {
        let local = |message, observed| {
            let reset = parse_reset_from_message(message, observed).unwrap();
            DateTime::from_timestamp(reset, 0)
                .unwrap()
                .with_timezone(&Local)
                .format("%Y-%m-%d %-I%P")
                .to_string()
        };
        let dated = DateTime::parse_from_rfc3339("2026-07-27T20:17:20Z")
            .unwrap()
            .timestamp();
        assert_eq!(local(WEEKLY_MESSAGE, dated), "2026-08-01 9am");
        let afternoon = Local
            .with_ymd_and_hms(2026, 7, 27, 16, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        assert_eq!(
            local("session limit · resets 11pm (America/New_York)", afternoon),
            "2026-07-27 11pm"
        );
        assert_eq!(
            local("session limit · resets 3pm (America/New_York)", afternoon),
            "2026-07-28 3pm"
        );
        // A date already past this year is next year's.
        let december = Local
            .with_ymd_and_hms(2026, 12, 30, 16, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        assert_eq!(
            local(
                "weekly limit · resets Jan 2 at 9am (America/New_York)",
                december
            ),
            "2027-01-02 9am"
        );
        assert_eq!(parse_clock("12:30am"), NaiveTime::from_hms_opt(0, 30, 0));
        assert_eq!(parse_clock("12pm"), NaiveTime::from_hms_opt(12, 0, 0));
        assert_eq!(parse_clock("11:30PM"), NaiveTime::from_hms_opt(23, 30, 0));
        assert_eq!(parse_clock("9am"), NaiveTime::from_hms_opt(9, 0, 0));
        assert_eq!(parse_clock("13pm"), None);
        assert_eq!(parse_clock("9"), None);
    }

    #[test]
    fn observed_opus_limit_stays_separate_from_general_weekly() {
        let mut result = reading("ember");
        apply_limit(&mut result, &limit(Family::Opus, None, LimitWindow::Weekly));
        assert_eq!(result.weekly().map(|window| window.used), Some(0.2));
        assert_eq!(result.verdict(), Verdict::Allowed);
        let bucket = result.model_limit(&ModelKey::new("opus")).unwrap();
        assert_eq!(bucket.window.used, 1.0);
        assert_eq!(bucket.window.resets_at, 2);
        assert_eq!(bucket.source, Source::Observed);
        assert_eq!(bucket.label, "Opus");
    }

    #[test]
    fn general_and_session_rejections_mark_the_reading_rejected() {
        let mut result = reading("ember");
        apply_limit(
            &mut result,
            &limit(Family::General, None, LimitWindow::Weekly),
        );
        assert_eq!(result.verdict(), Verdict::Rejected);
        assert_eq!(result.claude().unwrap().claim.as_deref(), Some("seven_day"));
        assert_eq!(result.weekly(), Some(Window::new(1.0, 2)));
        assert_eq!(
            result.limit(Span::Weekly, &Scope::All).unwrap().source,
            Source::Observed
        );
        assert_eq!(result.session().map(|window| window.used), Some(0.1));

        let mut result = reading("ember");
        apply_limit(
            &mut result,
            &limit(Family::Opus, Some("claude-opus-5"), LimitWindow::Session),
        );
        assert_eq!(result.verdict(), Verdict::Rejected);
        assert_eq!(result.claude().unwrap().claim.as_deref(), Some("five_hour"));
        assert_eq!(result.session(), Some(Window::new(1.0, 2)));
        assert!(models(&result).is_empty());

        let mut failed = Reading::failed(
            quota::Service::Claude,
            "ember",
            0,
            quota::ReadError::NoCredential,
        );
        apply_limit(
            &mut failed,
            &limit(Family::General, None, LimitWindow::Session),
        );
        apply_limit(
            &mut failed,
            &limit(Family::General, None, LimitWindow::Weekly),
        );
        assert!(failed.limits.is_empty(), "a failed read gains no window");
        assert_eq!(failed.verdict(), Verdict::Unknown);
        assert!(failed.is_refused());
    }

    #[test]
    fn weekly_rejection_uses_the_bound_sessions_model_family() {
        let binding = binding(Some("claude-opus-5"));
        let limit = limit_from_message(&binding, WEEKLY_MESSAGE, 1_785_185_840).unwrap();
        assert_eq!(limit.family, Family::Opus);
        assert_eq!(limit.model, Some(ModelKey::new("claude-opus-5")));
        assert_eq!(limit.window, LimitWindow::Weekly);
        assert_eq!(limit.account, "ember");
        assert_eq!(limit.source, LimitSource::Observed);
        assert_eq!(limit.session_id.as_deref(), Some("session"));

        let session = limit_from_message(
            &binding,
            "session limit · resets 11pm (America/New_York)",
            1_785_185_840,
        )
        .unwrap();
        assert_eq!(session.window, LimitWindow::Session);
        assert_eq!(session.model, None, "a session limit is account-wide");
        assert_eq!(
            limit_from_message(&binding, "something else entirely", 1_785_185_840),
            None
        );
        let unknown = limit_from_message(&binding, "weekly limit reached", 1_785_185_840).unwrap();
        assert_eq!(
            unknown.resets_at,
            1_785_185_840 + WEEKLY_FALLBACK.num_seconds()
        );
        let unknown = limit_from_message(&binding, "session limit reached", 1_785_185_840).unwrap();
        assert_eq!(unknown.resets_at, 1_785_185_840 + 6 * 3_600);
    }

    #[test]
    fn exact_model_rejection_becomes_a_scoped_bucket() {
        let mut result = reading("ember");
        apply_limit(
            &mut result,
            &limit(Family::Opus, Some("claude-opus-4-8"), LimitWindow::Weekly),
        );
        assert!(result.model_limit(&ModelKey::new("opus")).is_none());
        assert_eq!(models(&result).len(), 1);
        assert_eq!(models(&result)[0].key().unwrap().as_str(), "opus48");
        assert_eq!(models(&result)[0].label, "Opus 4.8");
        assert_eq!(models(&result)[0].window.used, 1.0);
        assert_eq!(models(&result)[0].source, Source::Observed);
        assert_eq!(result.weekly().map(|window| window.used), Some(0.2));
    }

    #[test]
    fn fable_weekly_rejection_is_a_fable_bucket_not_the_general_weekly() {
        let binding = binding(Some("claude-fable-5-1"));
        let limit = limit_from_message(&binding, WEEKLY_MESSAGE, 1_785_185_840).unwrap();
        assert_eq!(limit.family, Family::Fable);
        assert_eq!(limit.model, Some(ModelKey::new("fable51")));

        let mut result = reading("ember");
        apply_limit(&mut result, &limit);
        assert_eq!(result.verdict(), Verdict::Allowed);
        assert_eq!(result.weekly().map(|window| window.used), Some(0.2));
        assert_eq!(models(&result).len(), 1);
        assert_eq!(models(&result)[0].key().unwrap().as_str(), "fable51");
        assert_eq!(models(&result)[0].label, "Fable 5.1");
        assert_eq!(models(&result)[0].window.used, 1.0);
        assert_eq!(models(&result)[0].source, Source::Observed);
    }

    #[test]
    fn a_family_wide_fable_limit_lands_on_the_shared_fable_bucket() {
        let mut result = reading("ember");
        result
            .limits
            .push(model_limit("fable", "Fable", 0.4, Source::Headers));
        apply_limit(
            &mut result,
            &limit(Family::Fable, None, LimitWindow::Weekly),
        );
        assert_eq!(models(&result).len(), 1);
        assert_eq!(models(&result)[0].key().unwrap().as_str(), "fable");
        assert_eq!(models(&result)[0].label, "Fable");
        assert_eq!(models(&result)[0].window, Window::new(1.0, 2));
        assert_eq!(models(&result)[0].source, Source::Observed);
        assert_eq!(result.weekly().map(|window| window.used), Some(0.2));
        assert_eq!(Family::of("claude-fable-5-1"), Family::Fable);
        assert_eq!(Family::of("claude-haiku-4-5"), Family::General);
        assert_eq!(
            Family::of(ModelKey::new("haiku45").as_str()),
            Family::General
        );
        assert_eq!(Family::of(ModelKey::new("Opus 4.8").as_str()), Family::Opus);
    }

    #[test]
    fn a_repeated_rejection_for_the_same_reset_is_not_new_but_a_new_reset_replaces_it() {
        let first = ObservedLimit {
            observed_at: 100,
            resets_at: 1_000,
            session_id: Some("first".into()),
            source: LimitSource::Observed,
            ..limit(Family::Opus, None, LimitWindow::Weekly)
        };
        let repeated = ObservedLimit {
            observed_at: 200,
            session_id: Some("retry".into()),
            ..first.clone()
        };
        let mut limits = Vec::new();
        assert!(merge_limit(&mut limits, first));
        assert!(!merge_limit(&mut limits, repeated));
        assert_eq!(limits.len(), 1);
        assert_eq!(limits[0].observed_at, 100);
        assert_eq!(limits[0].session_id.as_deref(), Some("first"));

        let replacement = ObservedLimit {
            observed_at: 2_000,
            resets_at: 3_000,
            session_id: Some("new".into()),
            ..limit(Family::Opus, None, LimitWindow::Weekly)
        };
        assert!(merge_limit(&mut limits, replacement.clone()));
        assert_eq!(limits.len(), 1);
        assert_eq!(limits[0].resets_at, 3_000);
        assert_eq!(limits[0].session_id.as_deref(), Some("new"));

        // A transcript scanned late: an older rejection of an earlier
        // window does not replace the newer one.
        let stale = ObservedLimit {
            observed_at: 1_500,
            resets_at: 1_800,
            session_id: Some("late".into()),
            ..replacement.clone()
        };
        assert!(!merge_limit(&mut limits, stale));
        assert_eq!(limits[0].resets_at, 3_000);
        // Another model's wall, another account's and another window's are
        // each their own.
        for other in [
            ObservedLimit {
                model: Some(ModelKey::new("claude-opus-4-8")),
                ..replacement.clone()
            },
            ObservedLimit {
                account: "second".into(),
                ..replacement.clone()
            },
            ObservedLimit {
                window: LimitWindow::Session,
                ..replacement.clone()
            },
        ] {
            assert!(merge_limit(&mut limits, other));
        }
        assert_eq!(limits.len(), 4);
    }

    #[test]
    fn transcript_cursor_ignores_forked_history_and_observes_only_new_failure() {
        let mut transcript = tempfile::NamedTempFile::new().unwrap();
        let observed_at = 1_785_185_840;
        let timestamp = |epoch| DateTime::from_timestamp(epoch, 0).unwrap().to_rfc3339();
        let rejection = |at| {
            json!({
                "type": "assistant",
                "error": "rate_limit",
                "timestamp": timestamp(at),
                "message": {
                    "model": "<synthetic>",
                    "content": [{"type": "text", "text": WEEKLY_MESSAGE}]
                }
            })
        };
        writeln!(transcript, "{}", rejection(observed_at - 60)).unwrap();
        transcript.flush().unwrap();
        let boundary = transcript.as_file().metadata().unwrap().len();

        let mut binding = SessionBinding {
            session_id: "fork".into(),
            source: Some("fork".into()),
            observed_at,
            scan_offset: boundary,
            last_model: None,
            ..binding(None)
        };
        binding.transcript_path = transcript.path().to_owned();
        writeln!(
            transcript,
            "{}",
            json!({
                "type": "assistant",
                "timestamp": timestamp(observed_at),
                "message": {"model": "claude-opus-5", "content": []}
            })
        )
        .unwrap();
        // Past the byte boundary: a record a fork carried over from before
        // the session began, the same words said by the user and by the
        // model, and another kind of error.
        writeln!(transcript, "{}", rejection(observed_at - 30)).unwrap();
        for (kind, error) in [
            ("user", Some("rate_limit")),
            ("assistant", None),
            ("assistant", Some("overloaded")),
        ] {
            let mut record = rejection(observed_at + 1);
            record["type"] = json!(kind);
            match error {
                Some(error) => record["error"] = json!(error),
                None => {
                    record.as_object_mut().unwrap().remove("error");
                }
            }
            writeln!(transcript, "{record}").unwrap();
        }
        writeln!(transcript, "{}", rejection(observed_at + 1)).unwrap();
        transcript.flush().unwrap();

        let (limits, changed) = scan_binding(&mut binding, observed_at + 2, |_| None).unwrap();
        assert!(changed);
        assert_eq!(limits.len(), 1);
        assert_eq!(limits[0].family, Family::Opus);
        assert_eq!(limits[0].account, "ember");
        assert_eq!(limits[0].session_id.as_deref(), Some("fork"));
        assert_eq!(
            binding.scan_offset,
            transcript.as_file().metadata().unwrap().len()
        );
        assert_eq!(binding.last_model.as_deref(), Some("claude-opus-5"));

        // Nothing new: no change. A partial line is left for next time.
        let (limits, changed) = scan_binding(&mut binding, observed_at + 3, |_| None).unwrap();
        assert!(limits.is_empty() && !changed);
        write!(transcript, "{{\"type\":\"assistant\"").unwrap();
        transcript.flush().unwrap();
        let before = binding.scan_offset;
        let (_, changed) = scan_binding(&mut binding, observed_at + 3, |_| None).unwrap();
        assert!(!changed);
        assert_eq!(binding.scan_offset, before);

        // The timeline reattributes a rejection, and a pause drops it.
        writeln!(transcript, "}}").unwrap();
        writeln!(transcript, "{}", rejection(observed_at + 10)).unwrap();
        transcript.flush().unwrap();
        let (limits, _) = scan_binding(&mut binding, observed_at + 11, |_| {
            Some(Some("other".into()))
        })
        .unwrap();
        assert_eq!(limits[0].account, "other");
        writeln!(transcript, "{}", rejection(observed_at + 20)).unwrap();
        transcript.flush().unwrap();
        let (limits, _) = scan_binding(&mut binding, observed_at + 21, |_| Some(None)).unwrap();
        assert!(limits.is_empty());

        // A rewritten (shorter) transcript resets the cursor without replay.
        std::fs::write(transcript.path(), "").unwrap();
        let (limits, changed) = scan_binding(&mut binding, observed_at + 30, |_| None).unwrap();
        assert!(limits.is_empty() && changed);
        assert_eq!(binding.scan_offset, 0);
    }

    #[test]
    fn the_state_file_keeps_its_stored_spelling() {
        let json = r#"{"sessions":{"s":{"session_id":"s","account":"ember","transcript_path":"/t","observed_at":5,"pid":7,"process_started_at":3,"scan_offset":9,"last_model":"claude-opus-5"}},"limits":[{"account":"ember","model":"opus","model_id":"claude-opus-4-8","window":"five-hour","observed_at":1,"reset":2,"session_id":null,"source":"observed Claude rejection"},{"account":"ember","model":"general","window":"weekly","observed_at":1,"reset":2,"session_id":null,"source":"manual quarantine"}]}"#;
        let state: AdmissionState = serde_json::from_str(json).unwrap();
        assert_eq!(state.limits[0].family, Family::Opus);
        assert_eq!(state.limits[0].model, Some(ModelKey::new("opus48")));
        assert_eq!(state.limits[0].window, LimitWindow::Session);
        assert_eq!(state.limits[0].source, LimitSource::Observed);
        assert_eq!(state.limits[1].family, Family::General);
        assert_eq!(state.limits[1].model, None);
        assert_eq!(state.limits[1].source, LimitSource::Manual);
        assert_eq!(state.sessions["s"].cwd, None);
        let rendered = serde_json::to_string(&state).unwrap();
        assert_eq!(
            rendered,
            json.replace("\"claude-opus-4-8\"", "\"opus48\"").replace(
                "\"transcript_path\":\"/t\",",
                "\"transcript_path\":\"/t\",\"cwd\":null,\"source\":null,"
            )
        );
        assert_eq!(
            serde_json::from_str::<AdmissionState>(&rendered).unwrap(),
            state
        );
    }

    #[test]
    fn the_admission_state_forgets_passed_resets_and_old_sessions() {
        let now = 1_794_000_000;
        let session = |id: &str, observed_at| SessionBinding {
            session_id: id.into(),
            observed_at,
            ..binding(None)
        };
        let until = |resets_at| ObservedLimit {
            resets_at,
            ..limit(Family::Opus, None, LimitWindow::Weekly)
        };
        let fortnight = SESSION_RETENTION.num_seconds();
        assert_eq!(fortnight, 14 * 86_400);
        let mut state = AdmissionState {
            sessions: [
                session("recent", now - 3_600),
                session("edge", now - fortnight),
                session("old", now - fortnight - 1),
            ]
            .into_iter()
            .map(|session| (session.session_id.clone(), session))
            .collect(),
            limits: vec![until(now + 1), until(now), until(now - 1)],
            refills: [now - fortnight, now - fortnight - 1]
                .map(|at| Refill {
                    account: "ember".into(),
                    windows: vec!["seven_day".into()],
                    at,
                })
                .to_vec(),
        };
        prune(&mut state, now);
        assert_eq!(
            state.sessions.keys().collect::<Vec<_>>(),
            ["edge", "recent"]
        );
        assert_eq!(
            state.limits.iter().map(|l| l.resets_at).collect::<Vec<_>>(),
            [now + 1]
        );
        assert_eq!(
            state.refills.iter().map(|r| r.at).collect::<Vec<_>>(),
            [now - fortnight]
        );
    }

    #[test]
    fn a_reset_lifts_the_walls_before_it_and_a_late_scan_does_not_restore_them() {
        let wall = |account: &str, family, model, window, observed_at| ObservedLimit {
            account: account.into(),
            observed_at,
            resets_at: 9_000,
            source: LimitSource::Observed,
            ..limit(family, model, window)
        };
        let weekly = LimitWindow::Weekly;
        let opus = |at| wall("ember", Family::Opus, Some("claude-opus-5-5"), weekly, at);
        let fable = |at| wall("ember", Family::Fable, Some("claude-fable-5-2"), weekly, at);
        let session = wall("ember", Family::General, None, LimitWindow::Session, 100);
        let other = wall("second", Family::Opus, None, weekly, 100);
        let state = || AdmissionState {
            limits: vec![opus(100), fable(100), session.clone(), other.clone()],
            ..AdmissionState::default()
        };
        let windows = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();

        // Each window lifts its own walls, on its own account.
        for (names, left) in [
            (
                &["seven_day", "seven_day_overage_included"][..],
                vec![session.clone(), other.clone()],
            ),
            (
                &["seven_day"],
                vec![fable(100), session.clone(), other.clone()],
            ),
            (
                &["seven_day_overage_included"],
                vec![opus(100), session.clone(), other.clone()],
            ),
            (&["five_hour"], vec![opus(100), fable(100), other.clone()]),
            (&["seven_day_cowork"], state().limits),
        ] {
            let mut state = state();
            let removed = refill(&mut state, "ember", &windows(names), 200);
            assert_eq!(state.limits, left, "{names:?}");
            assert_eq!(removed, 4 - left.len(), "{names:?}");
        }

        // A rejection from before the reset, read after it, stays lifted even
        // through the state file; one from after the reset is a new wall.
        let mut state = state();
        refill(&mut state, "ember", &windows(&["seven_day"]), 200);
        let mut state: AdmissionState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(merge_scanned(&mut state, vec![opus(150), opus(200)]), 0);
        assert!(
            !state
                .limits
                .iter()
                .any(|l| l.family == Family::Opus && l.account == "ember")
        );
        assert_eq!(merge_scanned(&mut state, vec![opus(150), opus(201)]), 1);
        assert!(state.limits.contains(&opus(201)));
    }

    #[test]
    fn clearing_a_quarantine_takes_one_accounts_limits_or_one_family_of_them() {
        let of = |account: &str, family| ObservedLimit {
            account: account.into(),
            ..limit(family, None, LimitWindow::Weekly)
        };
        let all = || {
            vec![
                of("ember", Family::Opus),
                of("ember", Family::Fable),
                of("ember", Family::General),
                of("second", Family::Opus),
            ]
        };
        let left = |limits: &[ObservedLimit]| -> Vec<(String, Family)> {
            limits
                .iter()
                .map(|limit| (limit.account.clone(), limit.family))
                .collect()
        };
        let mut limits = all();
        assert_eq!(clear_limits(&mut limits, "ember", Some(Family::Opus)), 1);
        assert_eq!(
            left(&limits),
            [
                ("ember".to_owned(), Family::Fable),
                ("ember".to_owned(), Family::General),
                ("second".to_owned(), Family::Opus)
            ]
        );
        let mut limits = all();
        assert_eq!(clear_limits(&mut limits, "ember", None), 3);
        assert_eq!(left(&limits), [("second".to_owned(), Family::Opus)]);
        assert_eq!(clear_limits(&mut limits, "nobody", None), 0);
    }

    #[test]
    fn a_quarantine_needs_a_reset_ahead_and_a_model_of_its_family() {
        let opus48 = ModelKey::new("claude-opus-4-8");
        assert!(check_quarantine(Family::Opus, Some(&opus48), 101, 100).is_ok());
        assert!(check_quarantine(Family::General, None, 101, 100).is_ok());
        let past = check_quarantine(Family::Opus, None, 100, 100).unwrap_err();
        assert!(past.to_string().contains("in the future"), "{past}");
        let wrong = check_quarantine(Family::Fable, Some(&opus48), 101, 100).unwrap_err();
        assert!(wrong.to_string().contains("Fable family"), "{wrong}");
    }

    #[test]
    fn a_live_process_is_matched_to_its_hook_record_by_pid_and_start_time() {
        let record = |id: &str, pid, started, observed_at| SessionBinding {
            session_id: id.into(),
            pid: Some(pid),
            process_started_at: Some(started),
            observed_at,
            ..binding(None)
        };
        let sessions = || {
            vec![
                record("first", 500, 1_000, 10),
                // The same process after /clear: the newer record.
                record("cleared", 500, 1_001, 20),
                // The pid reused by a later process.
                record("reused", 500, 9_000, 30),
                record("other", 501, 1_000, 40),
                SessionBinding {
                    process_started_at: None,
                    ..record("unknown-start", 502, 0, 50)
                },
            ]
            .into_iter()
        };
        let found = |pid, started| bound_to(sessions(), pid, started).map(|b| b.session_id);
        assert_eq!(found(500, 1_002).as_deref(), Some("cleared"));
        assert_eq!(found(500, 9_001).as_deref(), Some("reused"));
        assert_eq!(found(500, 5_000), None, "the pid alone is not the process");
        assert_eq!(
            found(500, 1_004),
            None,
            "three seconds apart is another start"
        );
        assert_eq!(found(502, 0), None);
        assert_eq!(found(777, 1_000), None);
    }

    #[test]
    fn limits_describe_themselves_and_the_command_line_names_the_model() {
        let limit = limit(Family::Opus, Some("claude-opus-4-8"), LimitWindow::Weekly);
        assert!(
            limit
                .summary()
                .starts_with("Opus 4.8 weekly rejected until ")
        );
        assert_eq!(
            limit_from_message(&binding(None), WEEKLY_MESSAGE, 1)
                .unwrap()
                .subject(),
            "general"
        );
        assert_eq!(model_label(&ModelKey::new("opus")), "Opus");
        assert_eq!(model_label(&ModelKey::new("Fable 5")), "Fable 5");
        assert_eq!(model_label(&ModelKey::new("haiku45")), "haiku45");
        assert!(limit.active_at(1) && !limit.active_at(2));
        assert_eq!(parse_reset_spec("1700000000").unwrap(), 1_700_000_000);
        assert_eq!(parse_reset_spec("1970-01-02T00:00:00Z").unwrap(), 86_400);
        assert!(parse_reset_spec("tomorrow").is_err());
        assert_eq!(
            model_argument(&["node", "claude", "--model", "opus"]).as_deref(),
            Some("opus")
        );
        assert_eq!(
            model_argument(&["claude", "--model=claude-fable-5-1"]).as_deref(),
            Some("claude-fable-5-1")
        );
        assert_eq!(model_argument(&["claude", "--model"]), None);
    }

    #[test]
    fn todays_state_file_loads_and_an_entry_it_cannot_read_is_dropped_alone() {
        // The shape on disk on 2026-11-11 (names changed), plus a session
        // and a limit in shapes this build does not read.
        let json = r#"{
            "sessions": {
                "0a1b": {"session_id": "0a1b", "account": "ember", "transcript_path": "/t/0a1b.jsonl",
                         "cwd": "/work", "source": "resume", "observed_at": 1794257446, "pid": 4831,
                         "process_started_at": 1794257443, "scan_offset": 5769313,
                         "last_model": "claude-opus-5-5"},
                "odd": {"session_id": "odd", "observed_at": "yesterday"}
            },
            "limits": [
                {"account": "ember", "model": "fable", "model_id": "claude-fable-5-2",
                 "window": "weekly", "observed_at": 1, "reset": 1794657600, "session_id": "0a1b",
                 "source": "observed Claude rejection"},
                {"account": "ember", "model": "fable", "window": "fortnightly", "observed_at": 1,
                 "reset": 2, "session_id": null, "source": "observed Claude rejection"}
            ]
        }"#;
        let state: AdmissionState = serde_json::from_str(json).unwrap();
        assert_eq!(state.sessions.keys().collect::<Vec<_>>(), ["0a1b"]);
        assert_eq!(state.sessions["0a1b"].scan_offset, 5_769_313);
        assert_eq!(state.limits.len(), 1);
        assert_eq!(state.limits[0].model, Some(ModelKey::new("fable52")));
        // The limit it kept still lands on a reading as a model limit.
        let mut result = reading("ember");
        apply_limit(&mut result, &state.limits[0]);
        let walled = models(&result);
        assert_eq!(walled.len(), 1);
        assert_eq!(walled[0].window, Window::new(1.0, 1_794_657_600));
        assert_eq!(walled[0].source, Source::Observed);
        // Today's empty list, as the file holds it now.
        let empty: AdmissionState =
            serde_json::from_str(r#"{"sessions": {}, "limits": []}"#).unwrap();
        assert_eq!(empty, AdmissionState::default());
    }
}
