//! How much of each coding agent's plan limits is used on this machine.
//!
//! The numbers come from each agent's own CLI. Remux reads no credential file
//! and calls no vendor API, and a reply, which carries an account id, is
//! neither logged nor sent on.
//!
//! One task ([`run`]) owns the fetching. It is idle while nobody subscribes,
//! and every client shares one cache.

mod claude;
mod codex;
mod run;

use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::stream::{FuturesUnordered, StreamExt};
use serde_json::Value;
use tokio::time::Instant;

use crate::integrate::env::{claude_config_dir_with, codex_home_with};
use crate::protocol::{clean_quota_text, ProviderQuota, QuotaError, QuotaState, QuotaWindow};
use run::CliEnv;

const REFRESH: Duration = Duration::from_secs(5 * 60);
const MAX_RETRY: Duration = Duration::from_secs(30 * 60);
/// A manual refresh does nothing for a provider tried more recently than this.
const MANUAL_GAP: Duration = Duration::from_secs(10);

/// The value of a variable in the environment the CLI will run in.
type VarLookup<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// One agent whose limits can be asked for.
pub struct Provider {
    name: &'static str,
    program: &'static str,
    /// Where the agent keeps its configuration, from `HOME` and its variable.
    config_dir: fn(&Path, VarLookup) -> PathBuf,
    args: &'static [&'static str],
    /// Lines written to its stdin.
    requests: &'static [&'static str],
    /// `None` means "not the answer, keep reading".
    parse: fn(&str, SystemTime) -> Option<Result<Reading, QuotaError>>,
}

static PROVIDERS: [Provider; 2] = [
    Provider {
        name: "Claude",
        program: "claude",
        config_dir: |home, var| claude_config_dir_with(home, var),
        args: claude::ARGS,
        requests: claude::REQUESTS,
        parse: claude::parse_reply,
    },
    Provider {
        name: "Codex",
        program: "codex",
        config_dir: |home, var| codex_home_with(home, var),
        args: codex::ARGS,
        requests: codex::REQUESTS,
        parse: codex::parse_reply,
    },
];

/// What a CLI answered.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reading {
    SignedOut,
    Limits {
        plan: Option<String>,
        windows: Vec<Window>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Window {
    label: String,
    used_percent: u8,
    resets_in: Option<Duration>,
}

fn plan_of(value: Option<&Value>) -> Option<String> {
    clean_quota_text(value?.as_str()?)
}

/// Rounded down, so that 100 means the limit is reached.
fn used_percent(used: f64) -> u8 {
    // The cast saturates, and the clamp bounds it first.
    used.clamp(0.0, 100.0) as u8
}

/// Time left until `value`, a Unix time in seconds or an ISO 8601 text. A
/// moment already past is zero.
fn reset_of(value: Option<&Value>, now: SystemTime) -> Option<Duration> {
    let value = value?;
    let secs = match value.as_i64() {
        Some(secs) => secs,
        None => parse_iso8601(value.as_str()?)?,
    };
    let at = UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(secs).ok()?))?;
    Some(at.duration_since(now).unwrap_or_default())
}

/// `YYYY-MM-DDTHH:MM:SS`, an optional fraction, then `Z` or an offset, as
/// seconds since the Unix epoch. The fraction is dropped.
fn parse_iso8601(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    let number = |from: usize, len: usize| -> Option<i64> {
        let digits = b.get(from..from + len)?;
        digits.iter().try_fold(0i64, |n, d| {
            d.is_ascii_digit().then(|| n * 10 + i64::from(d - b'0'))
        })
    };
    let is = |at: usize, want: &[u8]| b.get(at).is_some_and(|c| want.contains(c));
    if !(is(4, b"-") && is(7, b"-") && is(10, b"Tt ") && is(13, b":") && is(16, b":")) {
        return None;
    }
    let (year, month, day) = (number(0, 4)?, number(5, 2)?, number(8, 2)?);
    let (hour, minute, second) = (number(11, 2)?, number(14, 2)?, number(17, 2)?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut zone = 19;
    if is(zone, b".") {
        zone += 1;
        let digits = b[zone..].iter().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 {
            return None;
        }
        zone += digits;
    }
    let offset = match b.get(zone)? {
        b'Z' | b'z' if b.len() == zone + 1 => 0,
        sign @ (b'+' | b'-') => {
            let minutes_at = zone + if is(zone + 3, b":") { 4 } else { 3 };
            let (h, m) = (number(zone + 1, 2)?, number(minutes_at, 2)?);
            if b.len() != minutes_at + 2 || h > 23 || m > 59 {
                return None;
            }
            let offset = h * 3600 + m * 60;
            if *sign == b'-' {
                -offset
            } else {
                offset
            }
        }
        _ => return None,
    };
    // Days since the epoch of a civil date, counting years from March so that
    // the leap day is the last day of the year.
    let y = if month <= 2 { year - 1 } else { year };
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = y * 365 + y / 4 - y / 100 + y / 400 + day_of_year - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

/// When a provider is fetched next.
#[derive(Debug, Default)]
struct Schedule {
    running: bool,
    tried_at: Option<Instant>,
    /// `None` until a run has finished, which means "at once".
    due_at: Option<Instant>,
    failures: u32,
}

impl Schedule {
    fn is_due(&self, now: Instant) -> bool {
        !self.running && self.due_at.is_none_or(|due| due <= now)
    }

    fn start(&mut self, now: Instant) {
        self.running = true;
        self.tried_at = Some(now);
    }

    fn finish(&mut self, failed: bool, now: Instant) {
        self.running = false;
        self.failures = if failed {
            self.failures.saturating_add(1)
        } else {
            0
        };
        let delay = REFRESH.saturating_mul(2u32.saturating_pow(self.failures));
        self.due_at = Some(now + delay.min(MAX_RETRY));
    }

    /// Make the provider due now, unless it runs or was just tried.
    fn refresh(&mut self, now: Instant) -> bool {
        let recent = self
            .tried_at
            .is_some_and(|at| now.duration_since(at) < MANUAL_GAP);
        if self.running || recent {
            return false;
        }
        self.due_at = None;
        true
    }
}

struct CachedWindow {
    label: String,
    used_percent: u8,
    resets_at: Option<Instant>,
}

struct Entry {
    state: QuotaState,
    plan: Option<String>,
    windows: Vec<CachedWindow>,
    /// When `windows` was read.
    read_at: Option<Instant>,
    schedule: Schedule,
}

impl Entry {
    fn new() -> Self {
        Self {
            state: QuotaState::Loading,
            plan: None,
            windows: Vec::new(),
            read_at: None,
            schedule: Schedule::default(),
        }
    }

    fn clear(&mut self) {
        self.plan = None;
        self.windows.clear();
        self.read_at = None;
    }

    /// Whether the state changed, which is what the log reports.
    fn finish(&mut self, outcome: Outcome, now: Instant) -> bool {
        let before = self.state;
        self.schedule
            .finish(matches!(outcome, Outcome::Failed(_)), now);
        match outcome {
            Outcome::NotInstalled => {
                self.state = QuotaState::NotInstalled;
                self.clear();
            }
            Outcome::Read(Reading::SignedOut) => {
                self.state = QuotaState::SignedOut;
                self.clear();
            }
            Outcome::Read(Reading::Limits { plan, windows }) => {
                self.state = QuotaState::Ready;
                self.plan = plan;
                self.read_at = Some(now);
                self.windows = windows
                    .into_iter()
                    .map(|w| CachedWindow {
                        label: w.label,
                        used_percent: w.used_percent,
                        resets_at: w.resets_in.and_then(|left| now.checked_add(left)),
                    })
                    .collect();
            }
            // The last good numbers stay, marked as old by the state.
            Outcome::Failed(error) => self.state = QuotaState::Failed(error),
        }
        self.state != before
    }

    fn report(&self, name: &str, now: Instant) -> ProviderQuota {
        ProviderQuota {
            name: name.to_string(),
            plan: self.plan.clone(),
            state: self.state,
            windows: self
                .windows
                .iter()
                .map(|w| QuotaWindow {
                    label: w.label.clone(),
                    used_percent: w.used_percent,
                    resets_in_ms: w.resets_at.map(|at| millis(at.duration_since(now))),
                })
                .collect(),
            age_ms: self.read_at.map(|at| millis(now.duration_since(at))),
        }
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// How one run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    NotInstalled,
    Read(Reading),
    Failed(QuotaError),
}

/// The environment the CLIs run in, as last asked of the shell.
struct ShellEnv {
    /// The shell's last answer, or the server's own environment while it never
    /// gave one.
    env: Option<Arc<CliEnv>>,
    /// Whether the next run asks the shell.
    ask: bool,
    /// Whether the shell answered last time. If not, `env` serves one round
    /// and the next one asks again.
    answered: bool,
}

/// The cache every client shares, and the signal that wakes [`run`].
pub struct Quota {
    entries: Mutex<[Entry; PROVIDERS.len()]>,
    /// Its own `Notify`: `notify_one` has one waiter, so a shared one would
    /// lose wakeups to the other task.
    wake: tokio::sync::Notify,
    /// Held while the shell is asked, so that the providers of one round ask it
    /// once.
    env: tokio::sync::Mutex<ShellEnv>,
}

impl Quota {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(std::array::from_fn(|_| Entry::new())),
            wake: tokio::sync::Notify::new(),
            env: tokio::sync::Mutex::new(ShellEnv {
                env: None,
                ask: true,
                answered: true,
            }),
        }
    }

    fn entries(&self) -> MutexGuard<'_, [Entry; PROVIDERS.len()]> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn report(&self) -> Vec<ProviderQuota> {
        let now = Instant::now();
        PROVIDERS
            .iter()
            .zip(self.entries().iter())
            .map(|(provider, entry)| entry.report(provider.name, now))
            .collect()
    }

    /// Somebody subscribed: fetch what is due.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Fetch now what was not tried in the last seconds, and ask the shell for
    /// its environment again, since a CLI may have been installed since.
    pub fn refresh(&self) {
        let now = Instant::now();
        let accepted = self
            .entries()
            .iter_mut()
            .fold(false, |any, e| e.schedule.refresh(now) | any);
        if !accepted {
            return;
        }
        // Held only while a run asks the shell, and that run's answer is then
        // as new as a second one would be.
        if let Ok(mut env) = self.env.try_lock() {
            env.ask = true;
        }
        self.wake.notify_one();
    }

    /// Mark every due provider as running and return their indices.
    fn start_due(&self, now: Instant) -> Vec<usize> {
        let mut entries = self.entries();
        let due: Vec<usize> = (0..entries.len())
            .filter(|&i| entries[i].schedule.is_due(now))
            .collect();
        for &i in &due {
            entries[i].schedule.start(now);
        }
        drop(entries);
        if !due.is_empty() {
            // A login that was slow once must not leave the CLIs unfound. While
            // a run asks the shell the lock is taken, and its answer is new.
            if let Ok(mut env) = self.env.try_lock() {
                env.ask |= !env.answered;
            }
        }
        due
    }

    /// When the next provider that is not running is due.
    fn next_due(&self) -> Option<Instant> {
        self.entries()
            .iter()
            .filter(|e| !e.schedule.running)
            .filter_map(|e| e.schedule.due_at)
            .min()
    }

    async fn cli_env(&self, shell: &OsStr, limits: run::Limits) -> Arc<CliEnv> {
        let mut cached = self.env.lock().await;
        if let Some(env) = cached.env.as_ref().filter(|_| !cached.ask) {
            return Arc::clone(env);
        }
        let from_shell = CliEnv::of_shell(shell, limits).await;
        let answered = from_shell.is_some();
        if cached.answered && !answered {
            log::warn!(
                "quota: the login shell did not report its environment; using {}",
                if cached.env.is_some() {
                    "its last answer"
                } else {
                    "the server's own"
                }
            );
        }
        let env = match (from_shell, cached.env.take()) {
            (Some(new), _) => Arc::new(new),
            (None, Some(last)) => last,
            (None, None) => Arc::new(CliEnv::of_server()),
        };
        *cached = ShellEnv {
            env: Some(Arc::clone(&env)),
            ask: false,
            answered,
        };
        env
    }

    /// Run provider `index` once, as `shell`'s user would.
    pub async fn fetch(&self, index: usize, shell: &str) -> Fetched {
        let provider = &PROVIDERS[index];
        let started = Instant::now();
        let env = self.cli_env(shell.as_ref(), run::SHELL_LIMITS).await;
        let mut program = None;
        let outcome = match run::locate(provider, &env).await {
            Err(error) => Outcome::Failed(error),
            Ok(None) => Outcome::NotInstalled,
            Ok(Some(path)) => {
                let result = run::query(provider, &path, &env, run::CLI_LIMITS).await;
                program = Some(path);
                result.map_or_else(Outcome::Failed, Outcome::Read)
            }
        };
        Fetched {
            outcome,
            program,
            took: started.elapsed(),
        }
    }

    fn finish(&self, index: usize, fetched: Fetched) {
        let mut entries = self.entries();
        let entry = &mut entries[index];
        if entry.finish(fetched.outcome, Instant::now()) {
            log::info!(
                "quota: {} is {:?} after {} ms ({})",
                PROVIDERS[index].name,
                entry.state,
                fetched.took.as_millis(),
                fetched
                    .program
                    .as_deref()
                    .map_or("no program run".into(), Path::to_string_lossy),
            );
        }
    }
}

/// A finished run, with what the log says about it.
pub struct Fetched {
    outcome: Outcome,
    program: Option<PathBuf>,
    took: Duration,
}

/// What the fetch task needs from the server.
pub trait Host: Sync {
    fn anyone_subscribed(&self) -> impl Future<Output = bool> + Send;
    fn push(&self, providers: Vec<ProviderQuota>) -> impl Future<Output = ()> + Send;
    fn fetch(&self, index: usize) -> impl Future<Output = Fetched> + Send;
}

/// Fetch what is due for as long as somebody is subscribed. Each provider runs
/// on its own and is pushed as soon as it is ready.
pub async fn run(quota: &Quota, host: &impl Host) {
    let mut running = FuturesUnordered::new();
    loop {
        let mut due = None;
        if host.anyone_subscribed().await {
            for index in quota.start_due(Instant::now()) {
                running.push(async move { (index, host.fetch(index).await) });
            }
            due = quota.next_due();
        }
        tokio::select! {
            _ = quota.wake.notified() => {}
            _ = tokio::time::sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {}
            Some((index, fetched)) = running.next(), if !running.is_empty() => {
                quota.finish(index, fetched);
                host.push(quota.report()).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    pub fn at(iso: &str) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(parse_iso8601(iso).unwrap().try_into().unwrap())
    }

    pub fn no_prefix_panics(line: &str, parse: impl Fn(&str)) {
        for end in 0..=line.len() {
            if line.is_char_boundary(end) {
                parse(&line[..end]);
            }
        }
    }

    #[tokio::test]
    async fn a_shell_that_gave_no_answer_is_asked_again_in_the_next_round() {
        let quota = Quota::new();
        let limits = run::Limits {
            time: Duration::from_secs(30),
            ..run::SHELL_LIMITS
        };
        let ask = |shell: &'static str| quota.cli_env(shell.as_ref(), limits);
        let next_round = || {
            quota.entries()[0].schedule = Schedule::default();
            assert!(!quota.start_due(Instant::now()).is_empty());
        };
        let failed = ask("/nonexistent/shell").await;
        assert!(
            Arc::ptr_eq(&failed, &ask("/bin/sh").await),
            "the other provider of the round does not wait for the shell again"
        );
        next_round();
        let answered = ask("/bin/sh").await;
        assert!(!Arc::ptr_eq(&failed, &answered), "asked again");
        next_round();
        assert!(
            Arc::ptr_eq(&answered, &ask("/nonexistent/shell").await),
            "an answer is kept"
        );

        quota.entries()[0].schedule = Schedule::default();
        quota.refresh();
        assert!(
            Arc::ptr_eq(&answered, &ask("/nonexistent/shell").await),
            "a refresh without an answer keeps the last one"
        );
        next_round();
        assert!(
            !Arc::ptr_eq(&answered, &ask("/bin/sh").await),
            "and the next round asks again"
        );
    }

    #[test]
    fn iso_8601_times_are_read_with_every_zone_form() {
        for (text, want) in [
            ("1970-01-01T00:00:00Z", 0),
            ("2000-02-29T12:00:00Z", 951_825_600),
            ("2027-01-15T08:00:00Z", 1_800_000_000),
            ("2027-01-15T08:00:00.999999Z", 1_800_000_000),
            ("2027-01-15T08:00:00+00:00", 1_800_000_000),
            ("2027-01-15T10:30:00.5+02:30", 1_800_000_000),
            ("2027-01-15T03:00:00-0500", 1_800_000_000),
            ("2028-03-01T00:00:00Z", 1_835_481_600),
        ] {
            assert_eq!(parse_iso8601(text), Some(want), "{text}");
        }
        for text in [
            "",
            "2027-01-15",
            "2027-01-15T08:00:00",
            "2027-01-15T08:00:00.Z",
            "2027-01-15T08:00:00Zx",
            "2027-13-15T08:00:00Z",
            "2027-01-15T24:00:00Z",
            "2027-01-15T08:00:00+2",
            "2027-01-15T08:00:00+02:0",
            "2027-01-15T08:00:00\u{e9}",
            "+027-01-15T08:00:00Z",
        ] {
            assert_eq!(parse_iso8601(text), None, "{text}");
        }
    }

    #[test]
    fn a_percent_reads_100_only_when_the_limit_is_reached() {
        for (used, want) in [
            (-3.0, 0),
            (0.4, 0),
            (99.6, 99),
            (99.999, 99),
            (100.0, 100),
            (1e300, 100),
        ] {
            assert_eq!(used_percent(used), want, "{used}");
        }
    }

    #[test]
    fn text_from_a_reply_is_bounded_and_has_nothing_invisible() {
        for c in "\u{202a}\u{202e}\u{2066}\u{2069}\u{200e}\u{200f}\u{61c}\u{200d}\u{fe0f}".chars() {
            assert_eq!(
                clean_quota_text(&format!("a{c}b")),
                Some("ab".into()),
                "{c:?}"
            );
        }
        assert_eq!(clean_quota_text(" a\u{1b}\u{9b}\n b "), Some("a b".into()));
        assert_eq!(clean_quota_text("\u{7}\n "), None);
        assert_eq!(
            clean_quota_text(&"\u{e9}".repeat(99))
                .unwrap()
                .chars()
                .count(),
            24
        );
    }

    #[test]
    fn the_delay_doubles_on_failure_up_to_the_limit_and_resets() {
        let now = Instant::now();
        let mut s = Schedule::default();
        assert!(s.is_due(now));
        let mut delay = |failed| {
            s.start(now);
            s.finish(failed, now);
            (s.due_at.unwrap() - now).as_secs() / 60
        };
        assert_eq!(delay(false), 5);
        assert_eq!(delay(true), 10);
        assert_eq!(delay(true), 20);
        assert_eq!(delay(true), 30);
        for _ in 0..80 {
            assert_eq!(delay(true), 30);
        }
        assert_eq!(delay(false), 5);
    }

    #[test]
    fn a_manual_refresh_is_limited_and_never_starts_a_second_run() {
        let now = Instant::now();
        let secs = Duration::from_secs;
        let mut s = Schedule::default();
        s.start(now);
        assert!(!s.refresh(now + secs(60)), "still running");
        assert!(!s.is_due(now + secs(600)), "still running");
        s.finish(false, now);
        assert!(!s.refresh(now + secs(9)));
        assert!(!s.is_due(now + secs(9)));
        assert!(s.refresh(now + secs(10)));
        assert!(s.is_due(now + secs(10)));
    }

    fn limits(percent: u8) -> Outcome {
        Outcome::Read(Reading::Limits {
            plan: Some("max".into()),
            windows: vec![Window {
                label: "5h".into(),
                used_percent: percent,
                resets_in: Some(Duration::from_secs(60)),
            }],
        })
    }

    #[test]
    fn a_failure_keeps_the_last_numbers_and_a_signed_out_answer_clears_them() {
        let now = Instant::now();
        let later = now + Duration::from_secs(90);
        let mut e = Entry::new();
        assert!(e.finish(limits(31), now));
        assert!(!e.finish(limits(32), now), "the same state again");
        assert!(e.finish(Outcome::Failed(QuotaError::Timeout), later));
        let report = e.report("Claude", later);
        assert_eq!(report.state, QuotaState::Failed(QuotaError::Timeout));
        assert_eq!(report.windows[0].used_percent, 32);
        assert_eq!(report.windows[0].resets_in_ms, Some(0));
        assert_eq!(report.age_ms, Some(90_000));
        e.finish(Outcome::Read(Reading::SignedOut), later);
        let report = e.report("Claude", later);
        assert_eq!(report.state, QuotaState::SignedOut);
        assert_eq!(
            (report.windows.len(), report.plan, report.age_ms),
            (0, None, None)
        );
    }

    /// A server whose runs take one second and whose subscription is a switch.
    #[derive(Default)]
    struct Stub {
        subscribed: AtomicBool,
        fails: AtomicBool,
        runs: Mutex<Vec<(usize, Instant)>>,
        pushes: Mutex<Vec<Vec<ProviderQuota>>>,
    }

    impl Host for Stub {
        async fn anyone_subscribed(&self) -> bool {
            self.subscribed.load(Ordering::SeqCst)
        }

        async fn push(&self, providers: Vec<ProviderQuota>) {
            self.pushes.lock().unwrap().push(providers);
        }

        async fn fetch(&self, index: usize) -> Fetched {
            self.runs.lock().unwrap().push((index, Instant::now()));
            let took = Duration::from_secs(1 + index as u64);
            tokio::time::sleep(took).await;
            Fetched {
                outcome: if self.fails.load(Ordering::SeqCst) {
                    Outcome::Failed(QuotaError::Exited)
                } else {
                    limits(31)
                },
                program: None,
                took,
            }
        }
    }

    impl Stub {
        /// When provider 0 ran, in whole seconds after `start`.
        fn run_times(&self, start: Instant) -> Vec<u64> {
            self.runs
                .lock()
                .unwrap()
                .iter()
                .filter(|(i, _)| *i == 0)
                .map(|(_, at)| at.duration_since(start).as_secs())
                .collect()
        }
    }

    /// Run the task for `secs` of paused-clock time.
    async fn drive(quota: &Quota, stub: &Stub, secs: u64) {
        let _ = tokio::time::timeout(Duration::from_secs(secs), run(quota, stub)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_runs_without_a_subscriber() {
        let (quota, stub) = (Quota::new(), Stub::default());
        quota.wake();
        drive(&quota, &stub, 3600).await;
        assert!(stub.runs.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_subscriber_gets_a_fetch_now_and_then_every_five_minutes() {
        let (quota, stub) = (Quota::new(), Stub::default());
        stub.subscribed.store(true, Ordering::SeqCst);
        let start = Instant::now();
        drive(&quota, &stub, 620).await;
        assert_eq!(stub.run_times(start), [0, 301, 602]);
        let pushes = stub.pushes.lock().unwrap();
        assert_eq!(
            (pushes[0][0].state, pushes[0][1].state),
            (QuotaState::Ready, QuotaState::Loading),
            "the first provider does not wait for the second"
        );
        assert_eq!(pushes[1][1].state, QuotaState::Ready);
    }

    #[tokio::test(start_paused = true)]
    async fn failures_are_retried_ever_more_slowly() {
        let (quota, stub) = (Quota::new(), Stub::default());
        stub.subscribed.store(true, Ordering::SeqCst);
        stub.fails.store(true, Ordering::SeqCst);
        let start = Instant::now();
        drive(&quota, &stub, 5500).await;
        assert_eq!(stub.run_times(start), [0, 601, 1802, 3603, 5404]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_subscriber_or_refresh_does_not_start_a_second_run() {
        let (quota, stub) = (Quota::new(), Stub::default());
        stub.subscribed.store(true, Ordering::SeqCst);
        let start = Instant::now();
        let pokes = async {
            for _ in 0..8 {
                tokio::time::sleep(Duration::from_millis(1200)).await;
                quota.wake();
                quota.refresh();
            }
        };
        tokio::join!(drive(&quota, &stub, 9), pokes);
        assert_eq!(stub.run_times(start), [0]);
        tokio::time::sleep(Duration::from_secs(2)).await;
        quota.refresh();
        drive(&quota, &stub, 5).await;
        assert_eq!(stub.runs.lock().unwrap().len(), 4, "both providers again");
    }
}
