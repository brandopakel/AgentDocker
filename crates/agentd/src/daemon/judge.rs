//! The opt-in judge, `[judge]` in `agentd.toml`: an agent's quiet screen
//! read by a TypeSafe System One model (Jev) for whether it waits on the
//! person. Off unless the person names a judgment and a key; then, and
//! only then, screens are read and their last lines sent. The `memories`
//! judgment asks the same model, within the same budget, which current
//! memories a new one may replace ([`Daemon::judge_memory`]): it suggests
//! and changes nothing.
//!
//! Every five seconds the file and the key are read — on their own, so a
//! change is seen even while a pass waits on an answer — and a pass reads
//! the screens of live agents AgentDocker already holds or is bound to: the
//! terminal of a managed agent (its scrollback drawn as the agent drew it,
//! at a bounded size), the tmux pane an agent registered from, at the
//! server tmux named to it and only while that pane holds the agent's own
//! process, and the herdr pane holding the agent's provider session. A
//! herdr pane's id changes when the pane moves, so the id an agent
//! registered with is never read: the pane is found by the session, with
//! the status bridge's own check (exactly one pane holds it) made just
//! before and just after each read (`super::herdr::read_screen`).
//! A screen whose last lines have not changed for
//! [`judgment::QUIET_SECS`] is quiet; a quiet screen is asked about once,
//! and not again until it changes. It is read again just before it is
//! sent and again before its answer is applied: a screen that moved on in
//! between is not sent, or its answer is dropped, and its quiet period
//! starts over. A change of the file or the key drops whatever the pass
//! still holds from before it. Calls are budgeted per minute, made one at
//! a time under a deadline, with no redirects; a failure becomes the
//! judge's status and, at most once a minute, a `judge_failed` event, and
//! never stops the daemon. What an answer may do is core's rule
//! ([`judgment::decide`], [`judgment::raise`]): promote to waiting for the
//! person, never anything else. A promotion is kept on the agent's record
//! until its screen changes, another process is behind it, its screen can
//! no longer be read, or the judge is turned off ([`judgment::review`]): a
//! screen lost for a reason of the agent's own — a second claimant of its
//! herdr session, no one pane holding that session, a moved or replaced
//! pane, a tmux pane that is gone or no longer holds its process, no
//! source left at all — takes the judgment off in that pass; a source
//! that gives no answer at all takes it off only after
//! [`judgment::OUTAGE_PASSES`] passes in a row.
//!
//! The key leaves the process only in the `Authorization` header; it is
//! never logged, and no status or event names it or the address.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration as StdDuration, Instant};

use super::markers::{Flag, Running};
use super::*;
use agentdocker_core::Activity;
use agentdocker_core::config::JudgeConfig;
use agentdocker_core::judgment::{
    self, ClearReason, JudgeState, JudgeStatus, Judgment, Outcome, Review, ScreenJudgment,
    Thresholds, Unreadable,
};
use agentdocker_core::memory::{MaySupersede, Suggestion};
use agentdocker_core::multiplexer::Evidence;
use sha2::{Digest, Sha256};

/// The whole of one call: connecting, sending and reading the answer.
const CALL_DEADLINE: StdDuration = StdDuration::from_secs(10);
/// After a call fails for a reason that may pass, none for this long.
const BACKOFF: StdDuration = StdDuration::from_secs(60);
/// Failures are announced at most this often.
const NOTICE_EVERY: StdDuration = StdDuration::from_secs(60);
/// The longest answer read.
const ANSWER_BYTES: u64 = 64 * 1024;
/// The budget's window.
const MINUTE: StdDuration = StdDuration::from_secs(60);
/// How far up its parents an agent's process is followed to find the
/// pane's process; deeper than any shell, launcher and agent chain.
const ANCESTRY: usize = 64;

/// Where an agent's screen is read from.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Source {
    /// The terminal the daemon holds for a managed agent.
    Terminal,
    /// The tmux pane the agent registered from, at the server it named.
    Tmux { socket: PathBuf, pane: String },
    /// Whichever pane on this herdr socket alone holds the agent's
    /// provider session when it is read.
    Herdr { socket: PathBuf, session: String },
}

/// The pane an agent registered from and the server it is on, when tmux
/// told the agent so itself: a pane seen only in its ancestry cannot be
/// named, and a pane id without its server could be any server's.
fn tmux_pane(record: &AgentRecord) -> Option<(PathBuf, String)> {
    let session = record
        .session
        .as_ref()
        .filter(|s| s.kind == "tmux" && s.evidence == Evidence::Environment)?;
    let socket = PathBuf::from(session.socket.as_deref()?);
    socket
        .is_absolute()
        .then(|| (socket, session.pane.clone()))
        .and_then(|(socket, pane)| Some((socket, pane?)))
}

/// Whether `agent` is `ancestor` or one of its descendants, by a process
/// table of each process's parent.
fn descends(parents: &HashMap<u32, u32>, agent: u32, ancestor: u32) -> bool {
    let mut current = agent;
    for _ in 0..ANCESTRY {
        if current == ancestor {
            return true;
        }
        match parents.get(&current) {
            Some(&parent) if current > 1 && parent != current => current = parent,
            _ => return false,
        }
    }
    false
}

/// Where `record`'s screen is read from this pass, if anywhere: its
/// managed terminal, the tmux pane it registered from, or — by the binding
/// the status bridge uses, and only for the session's sole claimant, by
/// its rule — the herdr pane holding its provider session.
fn source_of(
    record: &AgentRecord,
    terminals: &HashMap<AgentId, supervisor::Session>,
    herdr_bound: &super::herdr::Watches,
    socket_of: &super::herdr::SocketOf,
) -> Option<Source> {
    if terminals.contains_key(&record.id) {
        return Some(Source::Terminal);
    }
    if let Some((socket, pane)) = tmux_pane(record) {
        return Some(Source::Tmux { socket, pane });
    }
    let (socket, session) = super::herdr::herdr_binding(record, socket_of)?;
    (super::herdr::claimant(herdr_bound, &socket, &session) == Some(&record.id))
        .then_some(Source::Herdr { socket, session })
}

/// One screen being watched.
struct Watched {
    process: Option<DateTime<Utc>>,
    digest: String,
    changed: Instant,
    changed_at: DateTime<Utc>,
    /// Already asked about in this quiet period.
    settled: bool,
}

impl Watched {
    fn fresh(process: Option<DateTime<Utc>>, digest: String) -> Self {
        Self {
            process,
            digest,
            changed: Instant::now(),
            changed_at: Utc::now(),
            settled: false,
        }
    }
}

/// How the judge is set.
#[derive(Clone, Debug, Default)]
enum Setting {
    #[default]
    Off,
    On {
        judgments: Vec<String>,
        model: String,
        calls_per_minute: u32,
    },
    Unusable(String),
}

/// What a pass runs with: the file's judge section and the key as they
/// were read, under the generation they were read in.
pub(in crate::daemon) struct Setup {
    config: JudgeConfig,
    key: String,
    generation: u64,
}

impl Setup {
    /// Whether the file names `judgment`.
    fn judges(&self, judgment: Judgment) -> bool {
        self.config
            .judgments
            .iter()
            .any(|name| name == judgment.as_str())
    }
}

/// The judge's own state, off the state lock.
pub(in crate::daemon) struct Judge {
    setting: Setting,
    /// The setup in force, while on.
    running: Option<Arc<Setup>>,
    /// A digest of the section and the key in force, so a change of
    /// either is a new generation; never the key itself.
    fingerprint: Option<[u8; 32]>,
    /// Bumped by every change of the setup and by every stop: a pass holds
    /// on to nothing from an earlier one.
    generation: u64,
    /// Reads of the file are numbered as they start, and only one newer
    /// than the last applied is applied, so a slow read never undoes a
    /// newer one.
    reads_started: u64,
    reads_applied: u64,
    screens: HashMap<AgentId, Watched>,
    /// For each judged agent whose source gave no answer, how many passes
    /// in a row it has not ([`judgment::review`]).
    outages: HashMap<AgentId, u32>,
    calls: VecDeque<Instant>,
    backoff_until: Option<Instant>,
    /// The last call's failure, until one succeeds.
    problem: Option<String>,
    /// Failures not yet announced, the last one's word, and when the last
    /// announcement was made.
    unannounced: u64,
    last_reason: &'static str,
    announced: Option<Instant>,
    /// How long a screen must be unchanged, how long a call and a capture
    /// may take, the tmux that is run, where a herdr session's socket is
    /// and how long each herdr request may take: constants, changed by
    /// tests.
    quiet: StdDuration,
    deadline: StdDuration,
    capture_deadline: StdDuration,
    tmux: PathBuf,
    herdr_socket_of: super::herdr::SocketOf,
    herdr_timeout: StdDuration,
    /// Screens read, for tests that prove none is read while off.
    reads: u64,
    /// A test's hold on a positive answer between its generation check and
    /// its record: the pass meets the first barrier, then waits on the
    /// second.
    #[cfg(test)]
    pause: Option<(Arc<tokio::sync::Barrier>, Arc<tokio::sync::Barrier>)>,
    /// A test's hold, once, on a due screen found within the budget and
    /// not yet given its place, so another call can go in between.
    #[cfg(test)]
    admit_pause: Option<(Arc<tokio::sync::Barrier>, Arc<tokio::sync::Barrier>)>,
}

/// Why a call may not go now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refusal {
    /// The setup it would be asked under is no longer in force.
    Stale,
    /// The service failed lately and is being given time.
    BackingOff,
    /// The minute's calls are spent.
    OverBudget,
}

impl Default for Judge {
    fn default() -> Self {
        Self {
            setting: Setting::Off,
            running: None,
            fingerprint: None,
            generation: 0,
            reads_started: 0,
            reads_applied: 0,
            screens: HashMap::new(),
            outages: HashMap::new(),
            calls: VecDeque::new(),
            backoff_until: None,
            problem: None,
            unannounced: 0,
            last_reason: "",
            announced: None,
            quiet: StdDuration::from_secs(judgment::QUIET_SECS),
            deadline: CALL_DEADLINE,
            capture_deadline: multiplexer::tmux::CAPTURE_DEADLINE,
            tmux: PathBuf::from("tmux"),
            herdr_socket_of: Arc::new(agentdocker_host::multiplexer::herdr_socket),
            herdr_timeout: super::herdr::Timing::default().timeout,
            reads: 0,
            #[cfg(test)]
            pause: None,
            #[cfg(test)]
            admit_pause: None,
        }
    }
}

impl Judge {
    /// Why a call under `generation` may not go now, if it may not.
    fn refusal(
        &mut self,
        generation: u64,
        calls_per_minute: usize,
        now: Instant,
    ) -> Option<Refusal> {
        self.prune(now);
        if !self.current(generation) {
            Some(Refusal::Stale)
        } else if self.backoff_until.is_some_and(|until| now < until) {
            Some(Refusal::BackingOff)
        } else if self.calls.len() >= calls_per_minute {
            Some(Refusal::OverBudget)
        } else {
            None
        }
    }

    /// Give a call that goes now its place in the minute's budget, and its
    /// deadline. Every call, a screen's or a memory's, is admitted here, in
    /// the hold that checks the setup, the backoff and the budget, right
    /// before it is sent: two calls never both take the last place, and
    /// none goes out after another's failure began a backoff.
    fn admit(
        &mut self,
        generation: u64,
        calls_per_minute: usize,
        now: Instant,
    ) -> Result<StdDuration, Refusal> {
        if let Some(refusal) = self.refusal(generation, calls_per_minute, now) {
            return Err(refusal);
        }
        self.calls.push_back(now);
        Ok(self.deadline)
    }

    fn prune(&mut self, now: Instant) {
        while self
            .calls
            .front()
            .is_some_and(|at| now.duration_since(*at) >= MINUTE)
        {
            self.calls.pop_front();
        }
    }

    /// Forget everything watched and the setup: nothing is kept while off,
    /// and nothing a pass still holds is current any more.
    fn stop(&mut self, setting: Setting) {
        // Both go, whatever either held: a fingerprint left behind would
        // make the same section and key, turned on again, look unchanged
        // and never start a setup.
        self.running = None;
        self.fingerprint = None;
        self.generation += 1;
        self.setting = setting;
        self.screens.clear();
        self.outages.clear();
        self.calls.clear();
        self.backoff_until = None;
        self.problem = None;
    }

    /// Whether `generation` is still the one in force.
    fn current(&self, generation: u64) -> bool {
        self.running
            .as_ref()
            .is_some_and(|running| running.generation == generation)
    }

    /// Count a failure; the event to emit when one is due.
    fn fail(&mut self, failure: Failure, now: Instant) -> Option<EventKind> {
        self.problem = Some(failure.words());
        self.unannounced += 1;
        self.last_reason = failure.word();
        if failure.passes() {
            self.backoff_until = Some(now + BACKOFF);
        }
        self.announce(now)
    }

    /// The failures not yet announced, once a minute has passed since the
    /// last announcement: a loss inside that minute is said when it lifts.
    fn announce(&mut self, now: Instant) -> Option<EventKind> {
        if self.unannounced == 0
            || self
                .announced
                .is_some_and(|at| now.duration_since(at) < NOTICE_EVERY)
        {
            return None;
        }
        self.announced = Some(now);
        let failures = std::mem::take(&mut self.unannounced);
        Some(EventKind::JudgeFailed {
            reason: self.last_reason.to_owned(),
            failures,
        })
    }
}
/// Why a call came to nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    /// 401 or 403: the key was not taken.
    Unauthorized(u16),
    /// 429.
    RateLimited,
    /// 5xx, 529 among them.
    Unavailable(u16),
    /// Any other answer than 2xx: the request was not taken.
    Refused(u16),
    Timeout,
    Unreachable,
    /// An answer without the contract's shape.
    Malformed,
}

impl Failure {
    fn word(self) -> &'static str {
        match self {
            Self::Unauthorized(_) => "unauthorized",
            Self::RateLimited => "rate_limited",
            Self::Unavailable(_) => "unavailable",
            Self::Refused(_) => "refused",
            Self::Timeout => "timeout",
            Self::Unreachable => "unreachable",
            Self::Malformed => "malformed",
        }
    }

    /// For the status, without the address or anything sent.
    fn words(self) -> String {
        match self {
            Self::Unauthorized(code) => format!("was not authorized (HTTP {code}); check the key"),
            Self::RateLimited => "was rate limited (HTTP 429)".to_owned(),
            Self::Unavailable(code) => format!("found the service unavailable (HTTP {code})"),
            Self::Refused(code) => format!("was refused (HTTP {code})"),
            Self::Timeout => "timed out".to_owned(),
            Self::Unreachable => "could not connect".to_owned(),
            Self::Malformed => "gave an answer the contract does not have".to_owned(),
        }
    }

    /// Whether it may pass by itself: then no call for a while, and the
    /// screen is asked about again. Otherwise the screen is settled: the
    /// same request would be refused the same way.
    fn passes(self) -> bool {
        matches!(
            self,
            Self::Unauthorized(_)
                | Self::RateLimited
                | Self::Unavailable(_)
                | Self::Timeout
                | Self::Unreachable
        )
    }
}

fn transport(error: &ureq::Error) -> Failure {
    match error {
        ureq::Error::Timeout(_) => Failure::Timeout,
        _ => Failure::Unreachable,
    }
}

/// The client a call is made with: `deadline` for connecting, sending and
/// the answer together, no redirects, every status an answer to read, and
/// TLS verified as every outbound client's is, against the roots the
/// person's system trusts ([`agentdocker_host::http`]).
fn client(deadline: StdDuration) -> ureq::Agent {
    agentdocker_host::http::Policy {
        deadline,
        max_redirects: 0,
        https_only: false,
        status_as_error: false,
        user_agent: None,
    }
    .agent()
}

/// One call: the request, the key as a bearer token and nothing else.
fn call(url: &str, key: &str, body: &Value, deadline: StdDuration) -> Result<Value, Failure> {
    let mut response = client(deadline)
        .post(url)
        .header("Authorization", &format!("Bearer {key}"))
        .header("Content-Type", "application/json")
        .send(body.to_string().as_bytes())
        .map_err(|error| transport(&error))?;
    match response.status().as_u16() {
        200..=299 => {}
        code @ (401 | 403) => return Err(Failure::Unauthorized(code)),
        429 => return Err(Failure::RateLimited),
        code @ 500..=599 => return Err(Failure::Unavailable(code)),
        code => return Err(Failure::Refused(code)),
    }
    let text = response
        .body_mut()
        .with_config()
        .limit(ANSWER_BYTES)
        .read_to_string()
        .map_err(|error| match error {
            ureq::Error::Timeout(_) => Failure::Timeout,
            _ => Failure::Malformed,
        })?;
    serde_json::from_str(&text).map_err(|_| Failure::Malformed)
}

/// The key, read through a verified private handle: a regular file of
/// this user, mode 0600, holding one token.
fn read_key(path: &Path) -> Result<String, String> {
    let key = super::webhooks::read_secret(path)
        .map_err(|reason| format!("judge: {}", reason.replace("secret_file", "key_file")))?;
    String::from_utf8(key)
        .ok()
        .filter(|key| key.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or_else(|| "judge: the key file does not hold a key".to_owned())
}

/// A managed agent's screen, drawn from what it printed into the window
/// it printed into — at most [`supervisor::SCREEN_COLS`] by
/// [`supervisor::SCREEN_ROWS`], whatever a client asked for, since the
/// emulator allocates every cell of the window at once.
fn draw(bytes: &[u8], (cols, rows): (u16, u16)) -> String {
    let mut parser = vt100::Parser::new(
        rows.clamp(1, supervisor::SCREEN_ROWS),
        cols.clamp(1, supervisor::SCREEN_COLS),
        0,
    );
    parser.process(bytes);
    parser.screen().contents()
}

fn digest(lines: &[String]) -> String {
    Sha256::digest(lines.join("\n").as_bytes())[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A live agent whose screen may be judged.
struct Candidate {
    agent: AgentId,
    pid: Option<u32>,
    process: Option<DateTime<Utc>>,
    source: Source,
    /// Working, idle or unknown by its record, before any judgment.
    eligible: bool,
    standing: Option<ScreenJudgment>,
}

/// A quiet screen to ask about, and where to read it again.
struct Due {
    agent: AgentId,
    pid: Option<u32>,
    process: Option<DateTime<Utc>>,
    source: Source,
    lines: Vec<String>,
    digest: String,
    since: DateTime<Utc>,
    read_at: DateTime<Utc>,
}

/// What one pass reads screens with: the managed terminals as they were
/// when it began, each process's parent, when a tmux pane is to be read,
/// and the herdr sockets that did not answer `pane.list` in this pass.
struct Pass {
    terminals: HashMap<AgentId, supervisor::Session>,
    parents: Option<Arc<HashMap<u32, u32>>>,
    /// Asked no more this pass, so a herdr gone silent costs a pass one
    /// timeout however many agents it holds. Only a `pane.list` herdr did
    /// not answer puts a socket here: a refusal, a reply out of shape, a
    /// failed `pane.read` or a session no pane holds is that pane's alone.
    silent: HashSet<PathBuf>,
}

impl Daemon {
    /// Every tick: read the file and the key, whatever a pass is doing, so
    /// turning the judge off or changing it is seen at once; and start a
    /// pass unless one is under way.
    pub fn judge_screens(self: &Arc<Self>) {
        if let Some(running) = Running::take(self, Flag::JudgeWatching) {
            let daemon = self.clone();
            tokio::spawn(async move {
                let _running = running;
                daemon.fail_point("judge watching");
                daemon.judge_setup().await;
            });
        }
        let Some(running) = Running::take(self, Flag::Judging) else {
            return;
        };
        let daemon = self.clone();
        tokio::spawn(async move {
            let _running = running;
            daemon.fail_point("judging");
            daemon.judge_once().await;
        });
    }

    /// How the judge stands, for `ping`.
    pub(in crate::daemon) fn judge_status(&self) -> JudgeStatus {
        let mut judge = lock(&self.judge);
        judge.prune(Instant::now());
        match &judge.setting {
            Setting::Off => JudgeStatus::Off,
            Setting::Unusable(reason) => JudgeStatus::Unusable {
                reason: reason.clone(),
            },
            Setting::On {
                judgments,
                model,
                calls_per_minute,
            } => JudgeStatus::On {
                judgments: judgments.clone(),
                model: model.clone(),
                calls_last_minute: u32::try_from(judge.calls.len()).unwrap_or(u32::MAX),
                calls_per_minute: *calls_per_minute,
                problem: judge.problem.clone(),
            },
        }
    }

    /// Read the file and the key and bring the judge in step with them: a
    /// new section or key is a new generation, and off or unusable stops
    /// it and takes every standing judgment off. The setup in force after,
    /// if the judge is on.
    pub(in crate::daemon) async fn judge_setup(self: &Arc<Self>) -> Option<Arc<Setup>> {
        let ticket = {
            let mut judge = lock(&self.judge);
            judge.reads_started += 1;
            judge.reads_started
        };
        let home = self.home.clone();
        let read = tokio::task::spawn_blocking(
            move || -> Result<Option<(JudgeConfig, String)>, String> {
                let judge = crate::config::read(&home)?.judge;
                if judge.enabled()?.is_empty() {
                    return Ok(None);
                }
                let path = judge.key_file.clone().expect("checked by enabled");
                let key = read_key(&path)?;
                Ok(Some((judge, key)))
            },
        )
        .await
        .unwrap_or_else(|_| Err("judge: the configuration read did not complete".into()));
        // What this read changed, if anything: the generation it made, how
        // the judge stands under it and why, and a reason to say once.
        let (changed, notice, announced, running) = {
            let mut judge = lock(&self.judge);
            let (mut changed, mut notice) = (None, None);
            if ticket > judge.reads_applied {
                judge.reads_applied = ticket;
                match &read {
                    Ok(Some((config, key))) => {
                        let fingerprint: [u8; 32] =
                            Sha256::digest(format!("{config:?}\n{key}").as_bytes()).into();
                        if judge.fingerprint != Some(fingerprint) || judge.running.is_none() {
                            judge.generation += 1;
                            judge.fingerprint = Some(fingerprint);
                            judge.running = Some(Arc::new(Setup {
                                config: config.clone(),
                                key: key.clone(),
                                generation: judge.generation,
                            }));
                            changed = Some((judge.generation, JudgeState::On, None));
                        }
                        judge.setting = Setting::On {
                            judgments: config.judgments.clone(),
                            model: config.model.clone(),
                            calls_per_minute: config.calls_per_minute,
                        };
                    }
                    Ok(None) => {
                        judge.stop(Setting::Off);
                        changed = Some((judge.generation, JudgeState::Off, None));
                    }
                    Err(reason) => {
                        judge.stop(Setting::Unusable(reason.clone()));
                        changed =
                            Some((judge.generation, JudgeState::Unusable, Some(reason.clone())));
                        notice = Some(reason.clone());
                    }
                }
            }
            let announced = judge
                .running
                .is_some()
                .then(|| judge.announce(Instant::now()))
                .flatten();
            (changed, notice, announced, judge.running.clone())
        };
        if let Some(notice) = notice {
            self.config_notice(notice);
        }
        if let Some((generation, status, reason)) = changed {
            self.judge_sync(generation, status, reason);
        }
        if let Some(event) = announced {
            self.emit(event);
        }
        running
    }

    /// Bring the state lock's view of the judge to `generation`, unless it
    /// has seen a later one already. A change of how it stands — on, off,
    /// or unusable and why — is announced as `judge_status_changed` in the
    /// same hold, so the events keep the order of the generations; a read
    /// that leaves it as it was announces nothing, though a stop makes a
    /// new generation every time. Turned off, every standing judgment
    /// comes off in that hold too: a judgment is recorded only under the
    /// generation this lock holds while the judge is on (`record_judgment`),
    /// so once a stop has cleared here, nothing judged before it can be
    /// written after.
    fn judge_sync(&self, generation: u64, status: JudgeState, reason: Option<String>) {
        let mut state = lock(&self.state);
        if generation <= state.judge_generation {
            return;
        }
        state.judge_generation = generation;
        if (state.judge_status, state.judge_reason.as_ref()) != (status, reason.as_ref()) {
            state.judge_status = status;
            state.judge_reason = reason.clone();
            state.emit(EventKind::JudgeStatusChanged { status, reason });
        }
        if status == JudgeState::On {
            return;
        }
        Self::clear_screen_judgments(&mut state);
    }

    /// Take off every standing screen judgment: nothing reads screens now.
    fn clear_screen_judgments(state: &mut State) {
        let standing: Vec<(AgentId, String)> = state
            .registry
            .all()
            .filter_map(|record| {
                record
                    .judged
                    .as_ref()
                    .map(|j| (record.id.clone(), j.screen.clone()))
            })
            .collect();
        for (agent, screen) in standing {
            state.clear_judgment(&agent, &screen, ClearReason::JudgeOff);
        }
    }

    fn judge_current(&self, generation: u64) -> bool {
        lock(&self.judge).current(generation)
    }

    /// One pass: the setup in force, then every screen there is to read,
    /// then the quiet ones asked about.
    pub(in crate::daemon) async fn judge_once(self: &Arc<Self>) {
        let Some(setup) = self.judge_setup().await else {
            return;
        };
        // On for memories alone: no screen is read, and none stays judged.
        if !setup.judges(Judgment::Screens) {
            {
                let mut judge = lock(&self.judge);
                judge.screens.clear();
                judge.outages.clear();
            }
            Self::clear_screen_judgments(&mut lock(&self.state));
            return;
        }
        let (mut pass, due) = self.read_screens(&setup).await;
        self.ask_judge(&setup, &mut pass, due).await;
    }

    /// Ask which of `candidates` (id and text) a new memory may replace,
    /// within the same budget as the screens: those at or above the
    /// threshold, the likeliest first, and what came of asking. Only the
    /// texts go. Nothing here can refuse the memory or change it: a judge
    /// that is off, spent or failing says so and suggests nothing.
    pub(in crate::daemon) async fn judge_memory(
        self: &Arc<Self>,
        new: &str,
        candidates: Vec<(String, String)>,
    ) -> (Suggestion, Vec<MaySupersede>) {
        let Some(setup) = self.judge_setup().await else {
            let unusable = matches!(lock(&self.judge).setting, Setting::Unusable(_));
            let word = if unusable {
                Suggestion::Unavailable
            } else {
                Suggestion::Off
            };
            return (word, Vec::new());
        };
        if !setup.judges(Judgment::Memories) {
            return (Suggestion::Off, Vec::new());
        }
        if candidates.is_empty() {
            return (Suggestion::Made, Vec::new());
        }
        let config = &setup.config;
        let admitted = lock(&self.judge).admit(
            setup.generation,
            config.calls_per_minute as usize,
            Instant::now(),
        );
        let deadline = match admitted {
            Ok(deadline) => deadline,
            Err(Refusal::OverBudget) => return (Suggestion::OverBudget, Vec::new()),
            Err(Refusal::Stale | Refusal::BackingOff) => {
                return (Suggestion::Unavailable, Vec::new());
            }
        };
        let texts: Vec<&str> = candidates.iter().map(|(_, text)| text.as_str()).collect();
        let body = judgment::memory_request(&config.model, new, &texts);
        let count = candidates.len();
        let (url, key) = (config.url.clone(), setup.key.clone());
        let answered = tokio::task::spawn_blocking(move || call(&url, &key, &body, deadline))
            .await
            .unwrap_or(Err(Failure::Unreachable))
            .and_then(|value| {
                judgment::read_memory_answers(&value, count).map_err(|_| Failure::Malformed)
            });
        // Switched off or changed while it was out: the answer is not one
        // the setup in force asked for.
        if !self.judge_current(setup.generation) {
            return (Suggestion::Unavailable, Vec::new());
        }
        match answered {
            Ok((model, answers)) => {
                lock(&self.judge).problem = None;
                debug!(%model, ?answers, "judge answered about a memory");
                let floor = f64::from(config.threshold_percent) / 100.0;
                let mut likely: Vec<MaySupersede> = candidates
                    .into_iter()
                    .zip(answers)
                    .filter(|(_, probability)| *probability >= floor)
                    .map(|((memory, _), probability)| MaySupersede {
                        memory,
                        probability,
                    })
                    .collect();
                likely.sort_by(|a, b| b.probability.total_cmp(&a.probability));
                (Suggestion::Made, likely)
            }
            Err(failure) => {
                warn!(reason = failure.word(), "a judge call failed");
                let event = lock(&self.judge).fail(failure, Instant::now());
                if let Some(event) = event {
                    self.emit(event);
                }
                (Suggestion::Unavailable, Vec::new())
            }
        }
    }

    /// One screen, as it is now: the terminal drawn; the tmux pane
    /// captured at its server only while it holds the agent's process —
    /// the process the record names, born when the record says; or the
    /// herdr pane read only while it alone holds the agent's provider
    /// session and the agent alone claims it, both checked before and
    /// after the read. A pane that cannot be read so is no screen, and
    /// says nothing more: it is not the judge's failure. Why there is none
    /// is kept apart: lost for a reason of the agent's own, or its source
    /// as a whole silent ([`Unreadable`]), which a standing judgment of
    /// the screen is reviewed with.
    async fn read_source(
        &self,
        pass: &mut Pass,
        agent: &AgentId,
        source: &Source,
        pid: Option<u32>,
        process: Option<DateTime<Utc>>,
    ) -> Result<Vec<String>, Unreadable> {
        let text = match source {
            Source::Terminal => {
                let (bytes, size) = pass.terminals.get(agent).ok_or(Unreadable::Lost)?.screen();
                draw(&bytes, size)
            }
            Source::Tmux { socket, pane } => {
                let pid = pid.ok_or(Unreadable::Lost)?;
                // The process table, read once a pass: one that could not
                // be read says nothing of any pane.
                let parents = pass.parents.clone().ok_or(Unreadable::Outage)?;
                let (program, deadline) = {
                    let judge = lock(&self.judge);
                    (judge.tmux.clone(), judge.capture_deadline)
                };
                let (socket, pane) = (socket.clone(), pane.clone());
                tokio::task::spawn_blocking(move || {
                    if process.is_some() && agentdocker_host::procinfo::start_time(pid) != process {
                        return Err(Unreadable::Lost);
                    }
                    multiplexer::tmux::capture_bound(
                        &program,
                        &socket,
                        &pane,
                        |holder| descends(&parents, pid, holder),
                        deadline,
                    )
                    .map_err(|uncaptured| match uncaptured {
                        // tmux could not be run or ran past its deadline:
                        // its server, not this pane.
                        multiplexer::tmux::Uncaptured::Unanswered(_) => Unreadable::Outage,
                        multiplexer::tmux::Uncaptured::Refused(_) => Unreadable::Lost,
                    })
                })
                .await
                .unwrap_or(Err(Unreadable::Outage))?
            }
            Source::Herdr { socket, session } => {
                if pass.silent.contains(socket) {
                    return Err(Unreadable::Outage);
                }
                let (socket_of, timeout) = {
                    let judge = lock(&self.judge);
                    (judge.herdr_socket_of.clone(), judge.herdr_timeout)
                };
                // The agent-side half of the identity rule, under the
                // state lock and never across the read: a second agent
                // claiming the session makes the pane neither's, whether
                // it came before the read or while the read was out.
                let alone =
                    || lock(&self.state).herdr_sole_claimant(agent, socket, session, &socket_of);
                if !alone() {
                    debug!(agent = %agent.short(), "herdr pane not read: its session is claimed twice");
                    return Err(Unreadable::Lost);
                }
                let text = match super::herdr::read_screen(socket, session, timeout).await {
                    Ok(text) => text,
                    Err(unread) => {
                        let why = match unread {
                            super::herdr::Unread::Silent(_) => {
                                pass.silent.insert(socket.clone());
                                Unreadable::Outage
                            }
                            super::herdr::Unread::Pane(_) => Unreadable::Lost,
                        };
                        let reason = unread.reason();
                        debug!(agent = %agent.short(), %reason, "herdr pane not read");
                        return Err(why);
                    }
                };
                if !alone() {
                    debug!(agent = %agent.short(), "herdr pane dropped: its session was claimed twice while it was read");
                    return Err(Unreadable::Lost);
                }
                text
            }
        };
        lock(&self.judge).reads += 1;
        Ok(judgment::screen_tail(&text))
    }

    /// Read every screen there is to read, keep track of which have gone
    /// quiet, take off judgments whose screen moved on or can no longer be
    /// read, and say which quiet screens are due to be asked about.
    async fn read_screens(self: &Arc<Self>, setup: &Setup) -> (Pass, Vec<Due>) {
        let terminals: HashMap<AgentId, supervisor::Session> = self.terminals();
        let socket_of = lock(&self.judge).herdr_socket_of.clone();
        let now = Utc::now();
        let mut candidates: Vec<Candidate> = {
            let mut state = lock(&self.state);
            let herdr_bound = state.herdr_bound(&socket_of);
            // Judged live agents with no screen this pass may read: no
            // source left, or a herdr session a second agent now claims.
            let mut unread = Vec::new();
            let candidates: Vec<Candidate> = state
                .registry
                .all()
                .filter(|record| record.status.is_live())
                .filter_map(|record| {
                    let Some(source) = source_of(record, &terminals, &herdr_bound, &socket_of)
                    else {
                        if let Some(standing) = &record.judged {
                            unread.push((
                                record.id.clone(),
                                standing.clone(),
                                record.process_started_at,
                            ));
                        }
                        return None;
                    };
                    Some(Candidate {
                        agent: record.id.clone(),
                        pid: record.pid,
                        process: record.process_started_at,
                        source,
                        eligible: matches!(
                            state.recorded_activity_of(record, now),
                            Activity::Working { .. } | Activity::Idle { .. } | Activity::Unknown
                        ),
                        standing: record.judged.clone(),
                    })
                })
                .collect();
            // Taken off in the hold that found them unreadable, so the
            // claim or the record they were found by cannot change first.
            for (agent, standing, process) in unread {
                if let Review::Clear(reason) =
                    judgment::review(&standing, process, Err(Unreadable::Lost), 0)
                {
                    state.clear_judgment(&agent, &standing.screen, reason);
                }
            }
            candidates
        };
        // Terminals first: a tmux server or herdr that does not answer
        // holds only its own panes, each for at most its deadlines.
        candidates.sort_by_key(|c| c.source != Source::Terminal);
        let parents = if candidates
            .iter()
            .any(|c| matches!(c.source, Source::Tmux { .. }))
        {
            tokio::task::spawn_blocking(agentdocker_host::procinfo::processes)
                .await
                .ok()
                .and_then(Result::ok)
                .map(|table| Arc::new(table.into_iter().map(|p| (p.pid, p.ppid)).collect()))
        } else {
            None
        };
        let mut pass = Pass {
            terminals,
            parents,
            silent: HashSet::new(),
        };
        {
            let mut judge = lock(&self.judge);
            judge
                .screens
                .retain(|agent, _| candidates.iter().any(|c| &c.agent == agent));
            judge.outages.retain(|agent, _| {
                candidates
                    .iter()
                    .any(|c| &c.agent == agent && c.standing.is_some())
            });
        }
        let mut due = Vec::new();
        for candidate in candidates {
            if !self.judge_current(setup.generation) {
                return (pass, Vec::new());
            }
            let lines = match self
                .read_source(
                    &mut pass,
                    &candidate.agent,
                    &candidate.source,
                    candidate.pid,
                    candidate.process,
                )
                .await
            {
                Ok(lines) => lines,
                Err(unreadable) => {
                    if let Some(standing) = &candidate.standing {
                        self.review_judgment(
                            &candidate.agent,
                            standing,
                            candidate.process,
                            Err(unreadable),
                        );
                    }
                    continue;
                }
            };
            let read_at = Utc::now();
            let screen = digest(&lines);
            let (quiet_for, since) = {
                let mut judge = lock(&self.judge);
                let quiet = judge.quiet;
                let watched = judge
                    .screens
                    .entry(candidate.agent.clone())
                    .or_insert_with(|| Watched::fresh(candidate.process, screen.clone()));
                if watched.digest != screen || watched.process != candidate.process {
                    *watched = Watched::fresh(candidate.process, screen.clone());
                }
                let quiet_now = !watched.settled && watched.changed.elapsed() >= quiet;
                (quiet_now, watched.changed_at)
            };
            if let Some(standing) = &candidate.standing {
                self.review_judgment(&candidate.agent, standing, candidate.process, Ok(&screen));
                continue;
            }
            if quiet_for && candidate.eligible && !lines.is_empty() {
                due.push(Due {
                    agent: candidate.agent,
                    pid: candidate.pid,
                    process: candidate.process,
                    source: candidate.source,
                    lines,
                    digest: screen,
                    since,
                    read_at,
                });
            }
        }
        // The screen quiet longest is asked about first.
        due.sort_by_key(|d| d.since);
        (pass, due)
    }

    /// Whether the screen is still the one that went quiet. One that
    /// moved on starts its quiet period over, and is not sent or applied.
    async fn unchanged(&self, pass: &mut Pass, screen: &Due) -> bool {
        let now = self
            .read_source(
                pass,
                &screen.agent,
                &screen.source,
                screen.pid,
                screen.process,
            )
            .await
            .ok()
            .map(|lines| digest(&lines));
        if now.as_deref() == Some(screen.digest.as_str()) {
            return true;
        }
        let mut judge = lock(&self.judge);
        match now {
            Some(moved) => {
                judge
                    .screens
                    .insert(screen.agent.clone(), Watched::fresh(screen.process, moved));
            }
            None => {
                judge.screens.remove(&screen.agent);
            }
        }
        false
    }

    /// Ask about each due screen, one call at a time, within the budget,
    /// while the setup it was read under is in force.
    async fn ask_judge(self: &Arc<Self>, setup: &Setup, pass: &mut Pass, due: Vec<Due>) {
        let config = &setup.config;
        let thresholds = Thresholds::percent(config.threshold_percent);
        let calls_per_minute = config.calls_per_minute as usize;
        for screen in due {
            // Not worth reading the screen again for a call that could not go.
            let refused =
                lock(&self.judge).refusal(setup.generation, calls_per_minute, Instant::now());
            if refused.is_some() {
                break;
            }
            #[cfg(test)]
            self.admit_pause().await;
            if !self.unchanged(pass, &screen).await {
                continue;
            }
            // Checked again as the place is taken: while the screen was
            // read, a memory's call may have spent the budget or failed
            // into a backoff.
            let admitted =
                lock(&self.judge).admit(setup.generation, calls_per_minute, Instant::now());
            let Ok(deadline) = admitted else {
                break;
            };
            let body = judgment::screen_request(&config.model, &screen.lines);
            let (url, key) = (config.url.clone(), setup.key.clone());
            let answered = tokio::task::spawn_blocking(move || call(&url, &key, &body, deadline))
                .await
                .unwrap_or(Err(Failure::Unreachable))
                .and_then(|value| judgment::read_answers(&value).map_err(|_| Failure::Malformed));
            // Switched off or changed while it was out: whatever came back
            // belongs to a setup no longer in force.
            if !self.judge_current(setup.generation) {
                break;
            }
            match answered {
                Ok((model, answers)) => {
                    // The answers alone, never the screen: enough to see
                    // why a screen was or was not promoted.
                    debug!(
                        agent = %screen.agent.short(),
                        %model,
                        approval = answers.approval,
                        question = answers.question,
                        running = answers.running,
                        draft = answers.draft,
                        "judge answered"
                    );
                    lock(&self.judge).problem = None;
                    if !self.unchanged(pass, &screen).await {
                        continue;
                    }
                    self.settle(&screen.agent, &screen.digest);
                    if let Outcome::Promote {
                        reason,
                        probability,
                    } = judgment::decide(&answers, &thresholds)
                    {
                        let judged = ScreenJudgment {
                            reason,
                            permille: ScreenJudgment::permille(probability),
                            since: screen.since,
                            judged_at: screen.read_at,
                            process_started_at: screen.process,
                            screen: screen.digest.clone(),
                            model,
                        };
                        if !self.judge_current(setup.generation) {
                            break;
                        }
                        #[cfg(test)]
                        self.judge_pause().await;
                        self.record_judgment(
                            &screen.agent,
                            &screen.source,
                            judged,
                            setup.generation,
                        );
                    }
                }
                Err(failure) => {
                    if !failure.passes() {
                        self.settle(&screen.agent, &screen.digest);
                    }
                    warn!(reason = failure.word(), "a judge call failed");
                    let event = lock(&self.judge).fail(failure, Instant::now());
                    if let Some(event) = event {
                        self.emit(event);
                    }
                    if failure.passes() {
                        break;
                    }
                }
            }
        }
    }

    /// Where a test holds a positive answer after its generation check
    /// and before its record.
    #[cfg(test)]
    async fn judge_pause(&self) {
        let pause = lock(&self.judge).pause.clone();
        if let Some((reached, resume)) = pause {
            reached.wait().await;
            resume.wait().await;
        }
    }

    /// Where a test holds a due screen, once, after its budget was looked
    /// at and before it takes its place.
    #[cfg(test)]
    async fn admit_pause(&self) {
        let pause = lock(&self.judge).admit_pause.take();
        if let Some((reached, resume)) = pause {
            reached.wait().await;
            resume.wait().await;
        }
    }

    /// A screen asked about is not asked about again until it changes.
    fn settle(&self, agent: &AgentId, screen: &str) {
        if let Some(watched) = lock(&self.judge).screens.get_mut(agent)
            && watched.digest == screen
        {
            watched.settled = true;
        }
    }

    /// Keep a promotion on the agent's record, if it still applies: the
    /// setup it was asked under still in force by the state lock, the same live process,
    /// nothing first-hand reported since the screen was read
    /// (`ScreenJudgment::superseded_on`: the record's newest first-hand
    /// time, which a weak word that replaced that report on the record does
    /// not hide; a weak word itself, such as the idle timer, does not
    /// count),
    /// working, idle or unknown by its record, and, for a herdr pane,
    /// still the only live agent claiming the session it was read by.
    fn record_judgment(
        &self,
        agent: &AgentId,
        source: &Source,
        judgment: ScreenJudgment,
        generation: u64,
    ) -> bool {
        let socket_of = lock(&self.judge).herdr_socket_of.clone();
        let mut state = lock(&self.state);
        // Checked in the same hold as the write: a stop syncs and clears
        // under this lock, so it either came first and this writes nothing,
        // or comes after and clears what this writes.
        if state.judge_status != JudgeState::On || state.judge_generation != generation {
            return false;
        }
        if let Source::Herdr { socket, session } = source
            && !state.herdr_sole_claimant(agent, socket, session, &socket_of)
        {
            return false;
        }
        let Some(mut record) = state.registry.get(agent).cloned() else {
            return false;
        };
        let now = Utc::now();
        if !record.status.is_live()
            || record.process_started_at != judgment.process_started_at
            || record.judged.is_some()
            || judgment.superseded_on(&record)
            || !matches!(
                state.recorded_activity_of(&record, now),
                Activity::Working { .. } | Activity::Idle { .. } | Activity::Unknown
            )
        {
            return false;
        }
        info!(
            agent = %agent.short(),
            reason = ?judgment.reason,
            permille = judgment.permille,
            "judged waiting for the person from its screen"
        );
        record.judged = Some(judgment.clone());
        let event = Event::new(
            EventKind::AgentJudgedNeedsYou {
                agent: agent.clone(),
                judgment,
            },
            now,
        );
        state.transition(
            "screen judgment",
            event,
            |store, event| store.agent_transition(&record, event),
            |state| {
                if let Some(held) = state.registry.get_mut(agent) {
                    *held = record.clone();
                }
            },
        ) == Persisted::Committed
    }

    /// What this pass makes of `agent`'s standing judgment, by core's rule
    /// ([`judgment::review`]): its screen read, with this digest, or why
    /// not. The count of silent passes is kept here between passes; a
    /// judgment taken off because its screen could not be read forgets the
    /// screen too, so once it can be read again it is watched from the
    /// start and asked about afresh rather than taken as already answered.
    fn review_judgment(
        &self,
        agent: &AgentId,
        standing: &ScreenJudgment,
        process: Option<DateTime<Utc>>,
        screen: Result<&str, Unreadable>,
    ) {
        let review = {
            let mut judge = lock(&self.judge);
            let before = judge.outages.remove(agent).unwrap_or(0);
            let review = judgment::review(standing, process, screen, before);
            match review {
                Review::Stands { outages } if outages > 0 => {
                    judge.outages.insert(agent.clone(), outages);
                }
                Review::Clear(ClearReason::ScreenUnreadable) => {
                    judge.screens.remove(agent);
                }
                Review::Stands { .. } | Review::Clear(_) => {}
            }
            review
        };
        if let Review::Clear(reason) = review {
            self.clear_judgment(agent, &standing.screen, reason);
        }
    }

    /// Take a judgment off an agent's record, if it is still the one
    /// judged from `screen`.
    fn clear_judgment(&self, agent: &AgentId, screen: &str, reason: ClearReason) {
        lock(&self.state).clear_judgment(agent, screen, reason);
    }
}

impl State {
    /// Take a judgment off an agent's record, if it is still the one
    /// judged from `screen`, with its event, in the caller's hold: one
    /// event for each judgment, however often it is found to be over.
    fn clear_judgment(&mut self, agent: &AgentId, screen: &str, reason: ClearReason) {
        let Some(mut record) = self.registry.get(agent).cloned() else {
            return;
        };
        if record.judged.as_ref().is_none_or(|j| j.screen != screen) {
            return;
        }
        record.judged = None;
        let event = Event::new(
            EventKind::AgentJudgmentCleared {
                agent: agent.clone(),
                reason: reason.as_str().to_owned(),
            },
            Utc::now(),
        );
        let _ = self.transition(
            "screen judgment cleared",
            event,
            |store, event| store.agent_transition(&record, event),
            |state| {
                if let Some(held) = state.registry.get_mut(agent) {
                    *held = record.clone();
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::Ordering;
    use tempfile::TempDir;

    const KEY: &str = "ts-test-key-0123456789abcdef";

    /// What the fake System One server answers, and what it was sent.
    struct Fake {
        /// Status and the four probabilities to answer with.
        status: u16,
        nouls: [f64; 4],
        /// Hold every answer this long before writing it.
        stall: StdDuration,
        /// Hold every answer until this is set back to false.
        hold: bool,
        /// The answers about memories, `note_1` on.
        notes: Vec<f64>,
        /// Each request: its authorization header and body.
        seen: Vec<(String, Value)>,
    }

    type Shared = Arc<StdMutex<Fake>>;

    fn server(nouls: [f64; 4]) -> (String, Shared) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/systemone", listener.local_addr().unwrap());
        let shared: Shared = Arc::new(StdMutex::new(Fake {
            status: 200,
            nouls,
            stall: StdDuration::ZERO,
            hold: false,
            notes: Vec::new(),
            seen: Vec::new(),
        }));
        let fake = shared.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let fake = fake.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() {
                        return;
                    }
                    let (mut length, mut auth) = (0usize, String::new());
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).unwrap();
                        let header = header.trim_end();
                        if header.is_empty() {
                            break;
                        }
                        let (name, value) = header.split_once(':').unwrap();
                        match name.to_ascii_lowercase().as_str() {
                            "content-length" => length = value.trim().parse().unwrap(),
                            "authorization" => auth = value.trim().to_owned(),
                            _ => {}
                        }
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let stall = {
                        let mut fake = fake.lock().unwrap();
                        fake.seen.push((auth, body));
                        fake.stall
                    };
                    std::thread::sleep(stall);
                    while fake.lock().unwrap().hold {
                        std::thread::sleep(StdDuration::from_millis(10));
                    }
                    let (status, nouls, notes) = {
                        let fake = fake.lock().unwrap();
                        (fake.status, fake.nouls, fake.notes.clone())
                    };
                    let reply = if status == 200 {
                        let mut answers = json!({
                            "approval": {"type": "noul", "noul": nouls[0]},
                            "question": {"type": "noul", "noul": nouls[1]},
                            "running": {"type": "noul", "noul": nouls[2]},
                            "draft": {"type": "noul", "noul": nouls[3]},
                        });
                        for (index, noul) in notes.iter().enumerate() {
                            answers[format!("note_{}", index + 1)] =
                                json!({"type": "noul", "noul": noul});
                        }
                        json!({
                            "model": "jev-1.13.0",
                            "answers": answers,
                            "usage": {"input_tokens": 600, "output_tokens": 20},
                        })
                        .to_string()
                    } else {
                        json!({"detail": "no"}).to_string()
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                });
            }
        });
        (url, shared)
    }

    fn calls(fake: &Shared) -> usize {
        fake.lock().unwrap().seen.len()
    }

    fn open(dir: &TempDir) -> Arc<Daemon> {
        let home = dir.path().to_path_buf();
        let daemon = Arc::new(Daemon::open(home.clone(), home.join("sock")).unwrap());
        lock(&daemon.judge).quiet = StdDuration::ZERO;
        daemon
    }

    fn write_key(dir: &TempDir, mode: u32) -> PathBuf {
        let file = dir.path().join("typesafe.key");
        std::fs::write(&file, format!("{KEY}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = mode;
        file
    }

    fn configure(dir: &TempDir, url: &str, extra: &str) {
        let key = write_key(dir, 0o600);
        std::fs::write(
            dir.path().join(agentdocker_core::config::FILE_NAME),
            format!(
                "[judge]\njudgments = [\"screens\"]\nkey_file = {:?}\nurl = {url:?}\n{extra}",
                key.display().to_string()
            ),
        )
        .unwrap();
    }

    async fn eventually<T>(mut check: impl AsyncFnMut() -> Option<T>) -> T {
        let deadline = tokio::time::Instant::now() + StdDuration::from_secs(10);
        loop {
            if let Some(value) = check().await {
                return value;
            }
            assert!(tokio::time::Instant::now() < deadline, "timed out");
            tokio::time::sleep(StdDuration::from_millis(50)).await;
        }
    }

    /// A managed agent with a terminal that prints `screen` and then sits
    /// on it, as an agent stopped at a prompt does.
    async fn showing(daemon: &Arc<Daemon>, dir: &TempDir, name: &str, screen: &str) -> AgentId {
        let spec = AgentSpec {
            name: name.into(),
            workdir: Some(dir.path().to_path_buf()),
            tty: true,
            command: vec![
                "sh".into(),
                "-c".into(),
                format!("printf '%b' {screen:?}; sleep 30"),
            ],
            ..AgentSpec::default()
        };
        let Response::Agent { agent } = daemon.handle(Request::Run { spec }).await else {
            panic!("managed launch failed");
        };
        let session = eventually(async || daemon.session(&agent.id)).await;
        // The screen is written with `\n` for each line break, for printf.
        let last = screen
            .split("\\n")
            .filter(|line| !line.trim().is_empty())
            .last()
            .unwrap_or_default()
            .trim()
            .to_owned();
        eventually(async || {
            let (bytes, _) = session.screen();
            String::from_utf8_lossy(&bytes)
                .contains(&last)
                .then_some(())
        })
        .await;
        agent.id
    }

    async fn activity(daemon: &Arc<Daemon>, agent: &AgentId) -> Activity {
        let Response::Activity { activity } = daemon
            .handle(Request::Activity {
                agent: Some(agent.to_string()),
                project: None,
                all: false,
            })
            .await
        else {
            panic!("no activity");
        };
        activity.into_iter().next().unwrap().activity
    }

    fn record(daemon: &Arc<Daemon>, agent: &AgentId) -> AgentRecord {
        lock(&daemon.state).registry.get(agent).cloned().unwrap()
    }

    async fn stop(daemon: &Arc<Daemon>, agent: &AgentId) {
        daemon
            .handle(Request::Stop {
                agent: agent.to_string(),
                force: true,
            })
            .await;
    }

    const DIALOG: &str =
        "Bash command\\n\\n  rm -rf build\\n\\nDo you want to proceed?\\n❯ 1. Yes\\n  2. No\\n";

    /// Off — no section, or a section that names no judgment — nothing is
    /// read and nothing is sent, whatever screens there are.
    #[tokio::test]
    async fn off_reads_no_screen_and_sends_nothing() {
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.99, 0.1, 0.0, 0.0]);
        let daemon = open(&dir);
        let agent = showing(&daemon, &dir, "quiet", DIALOG).await;
        daemon.judge_once().await;
        daemon.judge_once().await;
        assert_eq!(daemon.judge_status(), JudgeStatus::Off);
        let key = write_key(&dir, 0o600);
        std::fs::write(
            dir.path().join(agentdocker_core::config::FILE_NAME),
            format!(
                "[judge]\nkey_file = {:?}\nurl = {url:?}\n",
                key.display().to_string()
            ),
        )
        .unwrap();
        daemon.judge_once().await;
        daemon.judge_once().await;
        assert_eq!(daemon.judge_status(), JudgeStatus::Off);
        assert_eq!(lock(&daemon.judge).reads, 0, "no screen was read");
        assert_eq!(calls(&fake), 0, "nothing was sent");
        assert!(record(&daemon, &agent).judged.is_none());
        stop(&daemon, &agent).await;
    }

    /// The acceptance, end to end against a stand-in for the API: a quiet
    /// screen with an approval prompt is judged once, the agent is moved
    /// into Needs you with the reason and probability, the same screen is
    /// not judged again, and a change of screen takes the judgment off.
    #[tokio::test]
    async fn a_quiet_approval_prompt_is_judged_once_and_promotes() {
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.96, 0.31, 0.02, 0.01]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let mut events = daemon.subscribe_events();
        let agent = showing(&daemon, &dir, "zebra-quokka", DIALOG).await;
        assert!(matches!(
            activity(&daemon, &agent).await,
            Activity::Working { .. } | Activity::Unknown
        ));

        daemon.judge_once().await;
        assert_eq!(calls(&fake), 1);
        let (auth, body) = fake.lock().unwrap().seen[0].clone();
        assert_eq!(
            auth,
            format!("Bearer {KEY}"),
            "the key goes as a bearer token"
        );
        assert_eq!(body["model"], "jev-1.13.0");
        let screen = body["state"]["screen"].as_str().unwrap();
        assert!(screen.contains("Do you want to proceed?"), "{screen}");
        assert!(screen.lines().count() <= judgment::SCREEN_LINES);
        assert!(
            !body.to_string().contains(agent.as_str())
                && !body.to_string().contains("zebra-quokka")
                && !body.to_string().contains(&dir.path().display().to_string()),
            "no id, name or path is sent"
        );

        assert_eq!(
            activity(&daemon, &agent).await,
            Activity::Waiting {
                since: record(&daemon, &agent).judged.unwrap().since,
                reason: Some(agentdocker_core::WaitReason::Permission),
                judged: Some(agentdocker_core::Judged { permille: 960 }),
                detail: None,
            }
        );
        let judged = record(&daemon, &agent).judged.unwrap();
        assert_eq!(judged.model, "jev-1.13.0");
        assert_eq!(judged.permille, 960);
        let promoted = eventually(async || {
            loop {
                match events.try_recv() {
                    Ok(Event {
                        kind: EventKind::AgentJudgedNeedsYou { agent: a, judgment },
                        ..
                    }) if a == agent => return Some(judgment),
                    Ok(_) => continue,
                    Err(_) => return None,
                }
            }
        })
        .await;
        assert_eq!(promoted, judged);

        // The same quiet screen is not asked about again.
        daemon.judge_once().await;
        daemon.judge_once().await;
        assert_eq!(calls(&fake), 1, "one call per quiet period");

        // The screen moves on: the judgment comes off, and the agent is
        // what its record says again.
        let session = daemon.session(&agent).unwrap();
        session.input.send(b"1\n".to_vec()).await.unwrap();
        eventually(async || {
            daemon.judge_once().await;
            record(&daemon, &agent).judged.is_none().then_some(())
        })
        .await;
        assert!(!matches!(
            activity(&daemon, &agent).await,
            Activity::Waiting { .. }
        ));
        stop(&daemon, &agent).await;
    }

    /// Work read as running, or an unsure answer, moves nothing; and a
    /// wait the agent's own adapter reported is never asked about.
    #[tokio::test]
    async fn running_work_and_unsure_answers_move_nothing() {
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.97, 0.9, 0.8, 0.0]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let agent = showing(
            &daemon,
            &dir,
            "busy",
            "Building… (12s · esc to interrupt)\\n",
        )
        .await;
        daemon.judge_once().await;
        assert_eq!(calls(&fake), 1);
        assert!(
            record(&daemon, &agent).judged.is_none(),
            "running work vetoes"
        );

        fake.lock().unwrap().nouls = [0.6, 0.5, 0.1, 0.2];
        let unsure = showing(&daemon, &dir, "unsure", "Something happened.\\n> \\n").await;
        daemon.judge_once().await;
        assert_eq!(calls(&fake), 2, "only the new quiet screen");
        assert!(
            record(&daemon, &unsure).judged.is_none(),
            "below the threshold"
        );

        // A wait its hooks reported is the agent's own word: not asked.
        let reported = showing(&daemon, &dir, "reported", DIALOG).await;
        // As the hooks send it, so fields added to an observation later
        // need nothing here.
        let observation: agentdocker_core::ActivityObservation = serde_json::from_value(json!({
            "activity": "waiting",
            "observed_at": Utc::now(),
            "reason": "permission",
        }))
        .unwrap();
        assert!(matches!(
            daemon
                .handle(Request::ReportActivity {
                    agent: reported.to_string(),
                    observation,
                })
                .await,
            Response::Ok
        ));
        daemon.judge_once().await;
        assert_eq!(calls(&fake), 2, "a reported wait is not judged");
        for agent in [agent, unsure, reported] {
            stop(&daemon, &agent).await;
        }
    }

    /// The daemon's three-part answer for one agent.
    async fn identity(
        daemon: &Arc<Daemon>,
        agent: &AgentId,
    ) -> Option<agentdocker_core::IdentityStatus> {
        let Response::Activity { activity } = daemon
            .handle(Request::Activity {
                agent: Some(agent.to_string()),
                project: None,
                all: false,
            })
            .await
        else {
            panic!("no activity");
        };
        activity.into_iter().next().unwrap().identity()
    }

    /// An observation as a client sends it.
    async fn report(daemon: &Arc<Daemon>, agent: &AgentId, observation: Value) {
        let observation: agentdocker_core::ActivityObservation =
            serde_json::from_value(observation).unwrap();
        assert!(matches!(
            daemon
                .handle(Request::ReportActivity {
                    agent: agent.to_string(),
                    observation,
                })
                .await,
            Response::Ok
        ));
    }

    /// A record a daemon wrote before `first_hand_at` was kept, stored as
    /// that daemon left it: a judgment, and the agent's own report made
    /// after the judged screen, which hid the judgment but did not take it
    /// off. Opened again, the judgment comes off, said once and written,
    /// and once that report has expired a weak idle does not bring it
    /// back. One whose latest stored report is weak keeps its judgment:
    /// whether a first-hand word came between was not kept, and the
    /// judge's own pass takes it off once the screen moves.
    #[tokio::test]
    async fn a_judgment_stored_before_first_hand_at_stays_off_after_a_restart() {
        use agentdocker_core::judgment::ScreenJudgment;
        use agentdocker_core::status::{Status, WaitingFor};
        let dir = TempDir::new().unwrap();
        let mut processes = Vec::new();
        let daemon = open(&dir);
        let mut agents = Vec::new();
        for name in ["reported-after", "weak-after"] {
            let process = std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .unwrap();
            let Response::Agent { agent } = daemon
                .handle(Request::Register {
                    spec: AgentSpec {
                        name: name.into(),
                        workdir: Some(dir.path().to_path_buf()),
                        ..AgentSpec::default()
                    },
                    pid: Some(process.id()),
                    session: None,
                })
                .await
            else {
                panic!("registered");
            };
            processes.push(process);
            agents.push(agent.id);
        }
        let (strong, weak) = (agents[0].clone(), agents[1].clone());
        let now = Utc::now();
        let minutes = chrono::Duration::minutes;
        {
            let mut state = lock(&daemon.state);
            for (agent, report) in [
                (
                    &strong,
                    json!({"activity": "working", "observed_at": now - minutes(7)}),
                ),
                (
                    &weak,
                    json!({"activity": "idle", "observed_at": now - minutes(7), "evidence": "weak"}),
                ),
            ] {
                let record = state.registry.get_mut(agent).unwrap();
                record.judged = Some(ScreenJudgment {
                    reason: agentdocker_core::WaitReason::Permission,
                    permille: 960,
                    since: now - minutes(10),
                    judged_at: now - minutes(9),
                    process_started_at: record.process_started_at,
                    screen: "0123456789abcdef".into(),
                    model: "a-model".into(),
                });
                record.reported_activity = Some(serde_json::from_value(report).unwrap());
                record.first_hand_at = None;
                let record = record.clone();
                assert!(
                    serde_json::to_value(&record)
                        .unwrap()
                        .get("first_hand_at")
                        .is_none(),
                    "stored as the older daemon wrote it"
                );
                state.store.upsert_agent(&record).unwrap();
            }
        }
        drop(daemon);

        let daemon = open(&dir);
        let settled = record(&daemon, &strong);
        assert!(settled.judged.is_none(), "taken off as it was opened");
        assert_eq!(settled.first_hand_at, Some(now - minutes(7)));
        let said: Vec<String> = lock(&daemon.state)
            .store
            .recent_events(50)
            .unwrap()
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::AgentJudgmentCleared { agent, reason } if agent == strong => {
                    Some(reason)
                }
                _ => None,
            })
            .collect();
        assert_eq!(said, ["superseded"], "said once");
        let kept = record(&daemon, &weak);
        assert!(
            kept.judged.as_ref().is_some_and(|j| j.stands_for(&kept)),
            "a weak latest report keeps it"
        );
        assert_eq!(
            identity(&daemon, &weak).await.map(|i| i.waiting_for),
            Some(WaitingFor::Permission)
        );
        drop(daemon);

        // Written: opened a third time, it is as it was left; and the
        // report having expired, a weak idle does not bring it back.
        let daemon = open(&dir);
        assert!(record(&daemon, &strong).judged.is_none(), "written");
        report(
            &daemon,
            &strong,
            json!({"activity": "idle", "observed_at": Utc::now(), "evidence": "weak"}),
        )
        .await;
        let now_status = identity(&daemon, &strong).await.unwrap();
        assert_eq!(
            (now_status.status, now_status.waiting_for),
            (Status::Idle, WaitingFor::None)
        );
        assert!(record(&daemon, &strong).judged.is_none());
        for mut process in processes {
            let _ = process.kill();
            let _ = process.wait();
        }
    }

    /// A weak word made after the judged screen was read — Claude Code's
    /// idle timer — leaves the judgment standing and the agent waiting on
    /// the person, through the next pass over the same screen too. A
    /// first-hand word made after it takes it off for good: once that word
    /// has expired, neither the idle timer nor another reporter's weak word
    /// brings it back, and a call still out for a screen read before the
    /// first-hand word is refused when it returns.
    #[tokio::test]
    async fn a_weak_idle_after_a_judgment_leaves_it_standing() {
        use agentdocker_core::IdentityStatus;
        use agentdocker_core::status::{Evidence, State, Status, WaitingFor};
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.96, 0.31, 0.02, 0.01]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let mut events = daemon.subscribe_events();
        let agent = showing(&daemon, &dir, "timer-after-judgment", DIALOG).await;
        daemon.judge_once().await;
        assert_eq!(calls(&fake), 1);
        let judged = record(&daemon, &agent)
            .judged
            .expect("judged from the screen");
        let waiting = IdentityStatus {
            state: State::Working,
            status: Status::Waiting,
            waiting_for: WaitingFor::Permission,
            evidence: Evidence::Strong,
        };
        assert_eq!(identity(&daemon, &agent).await, Some(waiting));

        // The idle timer fires after the screen was read.
        report(
            &daemon,
            &agent,
            json!({"activity": "idle", "observed_at": Utc::now(), "evidence": "weak"}),
        )
        .await;
        assert_eq!(
            record(&daemon, &agent)
                .reported_activity
                .and_then(|observation| observation.evidence),
            Some(Evidence::Weak),
            "recorded"
        );
        assert!(matches!(
            activity(&daemon, &agent).await,
            Activity::Waiting {
                judged: Some(_),
                ..
            }
        ));
        assert_eq!(identity(&daemon, &agent).await, Some(waiting));
        // The next pass finds the same screen: not asked again, and the
        // judgment still stands.
        daemon.judge_once().await;
        assert_eq!(calls(&fake), 1);
        assert!(record(&daemon, &agent).judged.is_some());
        assert_eq!(identity(&daemon, &agent).await, Some(waiting));

        // The agent's own first-hand word after it takes it off. The time
        // called "before the report" is stepped back from the clock: two
        // reads of it can land on one microsecond, and what is read here
        // has to be strictly earlier than the report's own time, both for
        // the check below and for the judgment further down that is
        // refused as read before the word.
        let before_report = Utc::now() - chrono::Duration::milliseconds(1);
        report(
            &daemon,
            &agent,
            json!({"activity": "working", "observed_at": Utc::now()}),
        )
        .await;
        assert!(matches!(
            activity(&daemon, &agent).await,
            Activity::Working { .. }
        ));
        assert_eq!(
            identity(&daemon, &agent).await,
            Some(IdentityStatus {
                status: Status::Busy,
                waiting_for: WaitingFor::None,
                ..waiting
            })
        );
        // Off the record, said with the report, and the time of that word
        // kept apart from the observation.
        let off = record(&daemon, &agent);
        assert!(off.judged.is_none(), "taken off the record");
        assert!(off.first_hand_at.is_some_and(|at| at > before_report));
        let mut cleared = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let EventKind::AgentJudgmentCleared { agent: a, reason } = event.kind
                && a == agent
            {
                cleared.push(reason);
            }
        }
        assert_eq!(cleared, vec!["superseded".to_owned()]);
        let idle = IdentityStatus {
            status: Status::Idle,
            waiting_for: WaitingFor::None,
            evidence: Evidence::Weak,
            ..waiting
        };

        // The working word expires and the idle timer fires again: idle,
        // and no permission is waited for.
        {
            let mut state = lock(&daemon.state);
            let working = state
                .registry
                .get_mut(&agent)
                .unwrap()
                .reported_activity
                .as_mut()
                .unwrap();
            working.observed_at -= chrono::Duration::minutes(6);
        }
        report(
            &daemon,
            &agent,
            json!({"activity": "idle", "observed_at": Utc::now(), "evidence": "weak"}),
        )
        .await;
        assert!(matches!(
            activity(&daemon, &agent).await,
            Activity::Idle { .. }
        ));
        assert_eq!(identity(&daemon, &agent).await, Some(idle));
        // Nor does another reporter's weak word, which replaces any word
        // of the agent's own at once.
        {
            let now = Utc::now();
            let herdr = agentdocker_core::ActivityObservation {
                activity: agentdocker_core::ReportedActivity::Idle,
                observed_at: now,
                reason: None,
                detail: None,
                source: Some(agentdocker_core::ActivitySource::Herdr),
                evidence: None,
                tool: None,
                turn_end: None,
            };
            let mut state = lock(&daemon.state);
            assert!(matches!(
                state.record_activity(&agent, herdr, now),
                Response::Ok
            ));
        }
        assert_eq!(identity(&daemon, &agent).await, Some(idle));
        assert!(record(&daemon, &agent).judged.is_none());

        // A call still out for a screen read before the first-hand word is
        // refused when it returns; one for a screen read after it is kept.
        let generation = lock(&daemon.state).judge_generation;
        let stale = ScreenJudgment {
            judged_at: before_report,
            ..judged.clone()
        };
        assert!(!daemon.record_judgment(&agent, &Source::Terminal, stale, generation));
        assert!(record(&daemon, &agent).judged.is_none(), "refused");
        let now = Utc::now();
        let fresh = ScreenJudgment {
            since: now,
            judged_at: now,
            ..judged
        };
        assert!(daemon.record_judgment(&agent, &Source::Terminal, fresh, generation));
        assert_eq!(identity(&daemon, &agent).await, Some(waiting));
        stop(&daemon, &agent).await;
    }

    /// The budget holds whatever goes quiet: with one call a minute, a
    /// second quiet screen waits for the next minute.
    #[tokio::test]
    async fn calls_stay_within_the_budget() {
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.1, 0.1, 0.1, 0.1]);
        configure(&dir, &url, "calls_per_minute = 1\n");
        let daemon = open(&dir);
        let first = showing(&daemon, &dir, "one", "first screen\\n").await;
        let second = showing(&daemon, &dir, "two", "second screen\\n").await;
        daemon.judge_once().await;
        daemon.judge_once().await;
        assert_eq!(calls(&fake), 1);
        let JudgeStatus::On {
            calls_last_minute,
            calls_per_minute,
            ..
        } = daemon.judge_status()
        else {
            panic!("on");
        };
        assert_eq!((calls_last_minute, calls_per_minute), (1, 1));
        stop(&daemon, &first).await;
        stop(&daemon, &second).await;
    }

    /// A failing service is a status and, once a minute, an event; the
    /// daemon carries on, and neither names the address or the key.
    #[tokio::test]
    async fn a_failing_service_is_a_status_never_a_crash() {
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.99, 0.0, 0.0, 0.0]);
        fake.lock().unwrap().status = 503;
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let mut events = daemon.subscribe_events();
        let agent = showing(&daemon, &dir, "waiting", DIALOG).await;
        daemon.judge_once().await;
        let JudgeStatus::On { problem, .. } = daemon.judge_status() else {
            panic!("on");
        };
        let problem = problem.unwrap();
        assert!(problem.contains("503"), "{problem}");
        assert!(!problem.contains(KEY) && !problem.contains("127.0.0.1"));
        let failed = eventually(async || {
            loop {
                match events.try_recv() {
                    Ok(Event {
                        kind: EventKind::JudgeFailed { reason, failures },
                        ..
                    }) => return Some((reason, failures)),
                    Ok(_) => continue,
                    Err(_) => return None,
                }
            }
        })
        .await;
        assert_eq!(failed, ("unavailable".to_owned(), 1));
        // Backing off: no second call inside the minute.
        daemon.judge_once().await;
        assert_eq!(calls(&fake), 1);
        assert!(record(&daemon, &agent).judged.is_none());

        // A stalled answer runs out of time instead of holding the pass.
        lock(&daemon.judge).backoff_until = None;
        lock(&daemon.judge).deadline = StdDuration::from_millis(300);
        {
            let mut fake = fake.lock().unwrap();
            fake.status = 200;
            fake.stall = StdDuration::from_secs(3);
        }
        let started = Instant::now();
        daemon.judge_once().await;
        assert!(started.elapsed() < StdDuration::from_secs(3));
        let JudgeStatus::On { problem, .. } = daemon.judge_status() else {
            panic!("on");
        };
        assert_eq!(problem.as_deref(), Some("timed out"));
        stop(&daemon, &agent).await;
    }

    /// A call verifies TypeSafe's certificate with the platform's own
    /// verifier and trust roots, not the bundled Mozilla set ureq would
    /// use unasked, with verification on; it keeps its deadline, follows
    /// no redirect and reads every status itself. A service that hangs up
    /// mid-handshake is a failure that may pass, not a crash: the verifier
    /// is built before the first message.
    #[test]
    fn a_call_trusts_the_platforms_roots() {
        use ureq::tls::RootCerts;
        let agent = client(CALL_DEADLINE);
        let config = agent.config();
        let tls = config.tls_config();
        assert!(
            matches!(tls.root_certs(), RootCerts::PlatformVerifier),
            "roots: {:?}",
            tls.root_certs()
        );
        assert!(!tls.disable_verification());
        assert_eq!(config.timeouts().global, Some(CALL_DEADLINE));
        assert_eq!(config.max_redirects(), 0);
        assert!(!config.https_only());
        assert!(!config.http_status_as_error());

        let hangs_up = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = hangs_up.local_addr().unwrap().port();
        let service = std::thread::spawn(move || drop(hangs_up.accept().unwrap()));
        let answer = call(
            &format!("https://127.0.0.1:{port}/v1/systemone"),
            KEY,
            &json!({}),
            StdDuration::from_secs(5),
        );
        service.join().unwrap();
        assert_eq!(answer, Err(Failure::Unreachable));
    }

    /// Turning the judge off takes every standing judgment off with it.
    #[tokio::test]
    async fn turning_it_off_clears_what_it_judged() {
        let dir = TempDir::new().unwrap();
        let (url, _fake) = server([0.1, 0.92, 0.0, 0.0]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let agent = showing(&daemon, &dir, "asks", "Which branch should I use?\\n> \\n").await;
        daemon.judge_once().await;
        assert_eq!(
            record(&daemon, &agent).judged.map(|j| j.reason),
            Some(agentdocker_core::WaitReason::Question)
        );
        std::fs::remove_file(dir.path().join(agentdocker_core::config::FILE_NAME)).unwrap();
        daemon.judge_once().await;
        assert_eq!(daemon.judge_status(), JudgeStatus::Off);
        assert!(record(&daemon, &agent).judged.is_none());
        assert!(!matches!(
            activity(&daemon, &agent).await,
            Activity::Waiting { .. }
        ));
        stop(&daemon, &agent).await;
    }

    /// With `memories` alone no screen is read, and what `screens` left
    /// standing comes off.
    #[tokio::test]
    async fn memories_alone_reads_no_screen_and_keeps_no_screen_judgment() {
        let dir = TempDir::new().unwrap();
        let (url, _fake) = server([0.1, 0.92, 0.0, 0.0]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let agent = showing(&daemon, &dir, "asks", "Which branch should I use?\\n> \\n").await;
        daemon.judge_once().await;
        assert!(record(&daemon, &agent).judged.is_some());
        configure_memories(&dir, &url, "");
        let reads = lock(&daemon.judge).reads;
        daemon.judge_once().await;
        assert!(record(&daemon, &agent).judged.is_none());
        assert_eq!(lock(&daemon.judge).reads, reads, "no screen was read");
        stop(&daemon, &agent).await;
    }

    fn configure_memories(dir: &TempDir, url: &str, extra: &str) {
        let key = write_key(dir, 0o600);
        std::fs::write(
            dir.path().join(agentdocker_core::config::FILE_NAME),
            format!(
                "[judge]\njudgments = [\"memories\"]\nkey_file = {:?}\nurl = {url:?}\n{extra}",
                key.display().to_string()
            ),
        )
        .unwrap();
    }

    /// An agent to keep memories as, in `dir`'s project.
    async fn author(daemon: &Arc<Daemon>, dir: &TempDir) {
        let response = daemon
            .handle(Request::Register {
                spec: AgentSpec {
                    name: "author".into(),
                    workdir: Some(dir.path().to_path_buf()),
                    ..AgentSpec::default()
                },
                pid: None,
                session: None,
            })
            .await;
        assert!(matches!(response, Response::Agent { .. }), "{response:?}");
    }

    async fn keep(
        daemon: &Arc<Daemon>,
        from: &str,
        project: Option<&TempDir>,
        text: &str,
        roles: &[&str],
    ) -> (
        agentdocker_core::memory::Memory,
        Vec<MaySupersede>,
        Option<Suggestion>,
    ) {
        let response = daemon
            .handle(Request::MemoryAdd {
                from: from.into(),
                project: project.map(|dir| dir.path().display().to_string()),
                text: text.into(),
                links: vec![agentdocker_core::Link::new(
                    agentdocker_core::LinkKind::Url,
                    "https://example.com/secret-link",
                )],
                supersedes: None,
                standing: false,
                forget_after: None,
                roles: roles.iter().map(|r| (*r).to_owned()).collect(),
                valid_from: None,
            })
            .await;
        let Response::Memory {
            memory,
            may_supersede,
            suggestion,
            ..
        } = response
        else {
            panic!("{response:?}");
        };
        (memory, may_supersede, suggestion)
    }

    /// The likeliest first, those under the threshold left out, only the
    /// texts sent, and nothing superseded by the answer.
    #[tokio::test]
    async fn a_new_memory_is_told_which_it_may_replace_and_nothing_is_written() {
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.0; 4]);
        let daemon = open(&dir);
        author(&daemon, &dir).await;
        let mut kept = Vec::new();
        for text in [
            "deploys go out on Mondays",
            "deploys need the staging check",
            "deploys are frozen in December",
        ] {
            kept.push(keep(&daemon, "author", None, text, &[]).await.0);
        }
        configure_memories(&dir, &url, "");
        fake.lock().unwrap().notes = vec![0.2, 0.75, 0.9];
        let (new, may_supersede, suggestion) = keep(
            &daemon,
            "author",
            None,
            "deploys go out on Fridays now",
            &[],
        )
        .await;
        assert_eq!(suggestion, Some(Suggestion::Made));
        let (auth, body) = fake.lock().unwrap().seen[0].clone();
        assert_eq!(auth, format!("Bearer {KEY}"));
        let state = body["state"].as_object().unwrap();
        assert_eq!(state["new"], "deploys go out on Fridays now");
        assert_eq!(state.len(), 5, "about, new and three notes: {state:?}");
        let id_of = |field: &str| {
            kept.iter()
                .find(|m| state[field] == m.text.as_str())
                .unwrap()
                .id
                .clone()
        };
        assert_eq!(
            may_supersede,
            [
                MaySupersede {
                    memory: id_of("note_3"),
                    probability: 0.9
                },
                MaySupersede {
                    memory: id_of("note_2"),
                    probability: 0.75
                },
            ]
        );
        let sent = body.to_string();
        for private in [
            "secret-link",
            "author",
            kept[0].id.as_str(),
            new.id.as_str(),
        ] {
            assert!(!sent.contains(private), "{private} went out: {sent}");
        }
        assert_eq!(new.supersedes, None);
        let Response::Memories { memories, .. } = daemon
            .handle(Request::MemorySearch {
                from: Some("author".into()),
                project: None,
                query: "deploys".into(),
                limit: None,
                as_of: None,
                include_superseded: false,
                min_score: None,
            })
            .await
        else {
            panic!()
        };
        assert_eq!(memories.len(), 4, "every memory stands");
    }

    /// Off, nothing alike, the budget spent, a server that fails: the memory
    /// is kept all the same, and the answer says what came of asking.
    #[tokio::test]
    async fn a_memory_is_kept_whatever_becomes_of_asking() {
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.0; 4]);
        let daemon = open(&dir);
        author(&daemon, &dir).await;
        let text = "deploys go out on Mondays";
        // Off: no section, and a section that names only screens.
        let (_, none, word) = keep(&daemon, "author", None, text, &[]).await;
        assert_eq!((none.len(), word), (0, Some(Suggestion::Off)));
        configure(&dir, &url, "");
        let (_, _, word) = keep(&daemon, "author", None, text, &[]).await;
        assert_eq!(word, Some(Suggestion::Off));
        assert_eq!(calls(&fake), 0, "nothing is sent while off");

        // Nothing shares a word with it: nothing to ask.
        configure_memories(&dir, &url, "calls_per_minute = 1\n");
        let (_, _, word) = keep(&daemon, "author", None, "the cache lives in target", &[]).await;
        assert_eq!(word, Some(Suggestion::Made));
        assert_eq!(calls(&fake), 0);

        // One call a minute: the second finds the budget spent.
        fake.lock().unwrap().notes = vec![0.1, 0.1];
        let (_, _, word) = keep(&daemon, "author", None, text, &[]).await;
        assert_eq!(word, Some(Suggestion::Made));
        let (kept, _, word) = keep(&daemon, "author", None, text, &[]).await;
        assert_eq!(word, Some(Suggestion::OverBudget));
        assert_eq!(calls(&fake), 1);
        assert_eq!(kept.text, text);

        // A service that fails says so, and the next add finds it backing off.
        lock(&daemon.judge).calls.clear();
        fake.lock().unwrap().status = 500;
        let (kept, _, word) = keep(&daemon, "author", None, text, &[]).await;
        assert_eq!(word, Some(Suggestion::Unavailable));
        assert_eq!(kept.text, text);
        let JudgeStatus::On { problem, .. } = daemon.judge_status() else {
            panic!("the judge is on");
        };
        assert!(problem.is_some());
        let sent = calls(&fake);
        let (_, _, word) = keep(&daemon, "author", None, text, &[]).await;
        assert_eq!(word, Some(Suggestion::Unavailable));
        assert_eq!(calls(&fake), sent, "no call while backing off");
    }

    /// A memory kept is the answer through the whole request, whatever
    /// becomes of asking about it: a handover offered while the call is
    /// out, and the failure the fence then keeps from being announced, do
    /// not turn it into a refusal, which its client would send again and
    /// so keep the memory twice.
    #[tokio::test]
    async fn a_memory_kept_before_a_handover_stays_the_answer() {
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.0; 4]);
        let daemon = open(&dir);
        author(&daemon, &dir).await;
        keep(&daemon, "author", None, "deploys go out on Mondays", &[]).await;
        configure_memories(&dir, &url, "");
        {
            let mut fake = fake.lock().unwrap();
            fake.status = 500;
            fake.hold = true;
        }
        let add = {
            let daemon = daemon.clone();
            tokio::spawn(async move {
                keep(&daemon, "author", None, "deploys go out on Fridays", &[]).await
            })
        };
        eventually(async || (calls(&fake) == 1).then_some(())).await;
        let _offer = daemon
            .offer_transfer(4242)
            .expect("the add holds no place while it asks");
        fake.lock().unwrap().hold = false;
        let (kept, may_supersede, word) = add.await.unwrap();
        assert_eq!(word, Some(Suggestion::Unavailable));
        assert!(may_supersede.is_empty());
        assert_eq!(kept.text, "deploys go out on Fridays");
        let memories = lock(&daemon.state).project_memories(&kept.project).unwrap();
        assert!(memories.iter().any(|m| m.id == kept.id), "it was kept");
    }

    fn configure_both(dir: &TempDir, url: &str, extra: &str) {
        let key = write_key(dir, 0o600);
        std::fs::write(
            dir.path().join(agentdocker_core::config::FILE_NAME),
            format!(
                "[judge]\njudgments = [\"screens\", \"memories\"]\nkey_file = {:?}\nurl = {url:?}\n{extra}",
                key.display().to_string()
            ),
        )
        .unwrap();
    }

    /// Hold the next pass's first due screen after its budget was looked
    /// at and before it takes its place.
    fn hold_admission(
        daemon: &Arc<Daemon>,
    ) -> (Arc<tokio::sync::Barrier>, Arc<tokio::sync::Barrier>) {
        let held = (
            Arc::new(tokio::sync::Barrier::new(2)),
            Arc::new(tokio::sync::Barrier::new(2)),
        );
        lock(&daemon.judge).admit_pause = Some(held.clone());
        held
    }

    /// Screens and memories share one budget and one backoff, and each
    /// call is admitted in the hold that takes its place: a memory's call
    /// that takes the last place, or fails into a backoff, while a due
    /// screen is between its look at the budget and its call, keeps that
    /// screen's call from going.
    #[tokio::test]
    async fn a_screen_and_a_memory_never_both_take_the_last_place() {
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.1, 0.1, 0.1, 0.1]);
        let daemon = open(&dir);
        author(&daemon, &dir).await;
        keep(&daemon, "author", None, "deploys go out on Mondays", &[]).await;
        configure_both(&dir, &url, "calls_per_minute = 1\n");
        fake.lock().unwrap().notes = vec![0.1];
        let agent = showing(&daemon, &dir, "due", "first screen\\n").await;

        // The memory's call takes the only place while the screen is held.
        let (reached, resume) = hold_admission(&daemon);
        let pass = {
            let daemon = daemon.clone();
            tokio::spawn(async move { daemon.judge_once().await })
        };
        tokio::time::timeout(StdDuration::from_secs(10), reached.wait())
            .await
            .expect("the screen is due");
        let (_, _, word) = keep(&daemon, "author", None, "deploys go out on Fridays", &[]).await;
        assert_eq!(word, Some(Suggestion::Made));
        resume.wait().await;
        pass.await.unwrap();
        assert_eq!(calls(&fake), 1, "the screen found the place taken");
        assert!(fake.lock().unwrap().seen[0].1["state"]["new"].is_string());

        // A new minute: the memory's call fails, and the screen finds the
        // service backing off.
        lock(&daemon.judge).calls.clear();
        fake.lock().unwrap().status = 500;
        let (reached, resume) = hold_admission(&daemon);
        let pass = {
            let daemon = daemon.clone();
            tokio::spawn(async move { daemon.judge_once().await })
        };
        tokio::time::timeout(StdDuration::from_secs(10), reached.wait())
            .await
            .expect("the screen is due");
        let (_, _, word) = keep(&daemon, "author", None, "deploys go out on Sundays", &[]).await;
        assert_eq!(word, Some(Suggestion::Unavailable));
        resume.wait().await;
        pass.await.unwrap();
        assert_eq!(calls(&fake), 2, "the screen found the service backing off");
        stop(&daemon, &agent).await;
    }

    /// A memory for everyone is compared only with what everyone can read:
    /// one said to a role goes nowhere.
    #[tokio::test]
    async fn a_memory_said_to_a_role_is_not_sent_for_one_everyone_reads() {
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.0; 4]);
        let daemon = open(&dir);
        author(&daemon, &dir).await;
        keep(&daemon, "author", None, "deploys go out on Mondays", &[]).await;
        let person = agentdocker_core::HUMAN;
        keep(
            &daemon,
            person,
            Some(&dir),
            "deploys need the private review key",
            &["reviewer"],
        )
        .await;
        configure_memories(&dir, &url, "");
        fake.lock().unwrap().notes = vec![0.9];
        let (_, likely, _) = keep(
            &daemon,
            person,
            Some(&dir),
            "deploys go out on Fridays",
            &[],
        )
        .await;
        assert_eq!(likely.len(), 1);
        let sent = fake.lock().unwrap().seen[0].1.to_string();
        assert!(!sent.contains("private review key"), "{sent}");
    }

    fn promotions(events: &mut tokio::sync::broadcast::Receiver<Event>) -> usize {
        let mut promoted = 0;
        while let Ok(event) = events.try_recv() {
            if matches!(event.kind, EventKind::AgentJudgedNeedsYou { .. }) {
                promoted += 1;
            }
        }
        promoted
    }

    /// The prompt is answered in the terminal while the answer is out, and
    /// nothing reports it: the screen has moved on, so the answer is dropped
    /// and the screen's quiet period starts over.
    #[tokio::test]
    async fn an_answer_to_a_screen_that_moved_on_is_dropped() {
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.98, 0.2, 0.01, 0.01]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let mut events = daemon.subscribe_events();
        let agent = showing(&daemon, &dir, "answered", DIALOG).await;
        fake.lock().unwrap().hold = true;
        let pass = {
            let daemon = daemon.clone();
            tokio::spawn(async move { daemon.judge_once().await })
        };
        eventually(async || (calls(&fake) == 1).then_some(())).await;
        let session = daemon.session(&agent).unwrap();
        let before = session.screen().0.len();
        session.input.send(b"1\n".to_vec()).await.unwrap();
        eventually(async || (session.screen().0.len() > before).then_some(())).await;
        fake.lock().unwrap().hold = false;
        pass.await.unwrap();
        assert!(
            record(&daemon, &agent).judged.is_none(),
            "the answer is dropped"
        );
        assert_eq!(promotions(&mut events), 0);
        assert!(
            lock(&daemon.judge)
                .screens
                .get(&agent)
                .is_some_and(|watched| !watched.settled),
            "its quiet period starts over"
        );
        // Its new screen is asked about on its own, once it is quiet.
        daemon.judge_once().await;
        assert_eq!(calls(&fake), 2);
        stop(&daemon, &agent).await;
    }

    /// Switched off while the first of two screens' answers is out: the
    /// second is never sent, and the first answer applies nothing.
    #[tokio::test]
    async fn switching_off_mid_pass_sends_no_more_and_applies_nothing() {
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.98, 0.95, 0.0, 0.0]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let mut events = daemon.subscribe_events();
        let first = showing(&daemon, &dir, "first", DIALOG).await;
        let second = showing(
            &daemon,
            &dir,
            "second",
            "Which branch should I use?\\n> \\n",
        )
        .await;
        fake.lock().unwrap().hold = true;
        let pass = {
            let daemon = daemon.clone();
            tokio::spawn(async move { daemon.judge_once().await })
        };
        eventually(async || (calls(&fake) == 1).then_some(())).await;
        let key = dir.path().join("typesafe.key");
        std::fs::write(
            dir.path().join(agentdocker_core::config::FILE_NAME),
            format!(
                "[judge]\njudgments = []\nkey_file = {:?}\nurl = {url:?}\n",
                key.display().to_string()
            ),
        )
        .unwrap();
        // The tick's own read of the file, while the pass waits.
        let switched = tokio::time::timeout(StdDuration::from_secs(5), daemon.judge_setup())
            .await
            .expect("seen without waiting for the pass");
        assert!(switched.is_none());
        assert_eq!(daemon.judge_status(), JudgeStatus::Off);
        fake.lock().unwrap().hold = false;
        pass.await.unwrap();
        assert_eq!(calls(&fake), 1, "no second upload");
        assert!(record(&daemon, &first).judged.is_none());
        assert!(record(&daemon, &second).judged.is_none());
        assert_eq!(promotions(&mut events), 0);
        stop(&daemon, &first).await;
        stop(&daemon, &second).await;
    }

    fn statuses(
        events: &mut tokio::sync::broadcast::Receiver<Event>,
    ) -> Vec<(JudgeState, Option<String>)> {
        let mut said = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let EventKind::JudgeStatusChanged { status, reason } = event.kind {
                said.push((status, reason));
            }
        }
        said
    }

    /// How the judge stands is announced when it changes, and only then:
    /// on, off, unusable with why — never the key or the address — and
    /// nothing for a read that leaves it as it was, however many there are.
    #[tokio::test]
    async fn a_change_of_standing_is_announced_once() {
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.1, 0.1, 0.0, 0.0]);
        let daemon = open(&dir);
        let mut events = daemon.subscribe_events();
        let file = dir.path().join(agentdocker_core::config::FILE_NAME);

        daemon.judge_setup().await;
        daemon.judge_setup().await;
        assert!(
            statuses(&mut events).is_empty(),
            "off from the start says nothing"
        );

        configure(&dir, &url, "");
        daemon.judge_setup().await;
        daemon.judge_setup().await;
        assert_eq!(statuses(&mut events), [(JudgeState::On, None)]);

        configure(&dir, &url, "calls_per_minute = 2\n");
        daemon.judge_setup().await;
        assert!(statuses(&mut events).is_empty(), "another setup, still on");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let key = dir.path().join("typesafe.key");
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
            daemon.judge_setup().await;
            daemon.judge_setup().await;
            daemon.judge_setup().await;
            let said = statuses(&mut events);
            assert_eq!(said.len(), 1, "{said:?}");
            assert_eq!(said[0].0, JudgeState::Unusable);
            let reason = said[0].1.clone().unwrap();
            assert!(reason.contains("0600"), "{reason}");
            assert!(!reason.contains(KEY) && !reason.contains(&url), "{reason}");
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
            daemon.judge_setup().await;
            assert_eq!(statuses(&mut events), [(JudgeState::On, None)]);
        }

        std::fs::remove_file(&file).unwrap();
        for _ in 0..3 {
            daemon.judge_setup().await;
        }
        assert_eq!(
            statuses(&mut events),
            [(JudgeState::Off, None)],
            "a stop on every disabled read, one announcement"
        );
        assert_eq!(calls(&fake), 0);
    }

    /// Off for exactly one read, then the same section and key on again:
    /// a new generation with a setup of its own, and screens are judged.
    #[tokio::test]
    async fn the_same_setup_turned_off_once_and_on_again_judges_again() {
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.97, 0.1, 0.0, 0.0]);
        configure(&dir, &url, "");
        let file = dir.path().join(agentdocker_core::config::FILE_NAME);
        let on = std::fs::read_to_string(&file).unwrap();
        let daemon = open(&dir);
        let first = daemon.judge_setup().await.expect("on");
        std::fs::remove_file(&file).unwrap();
        assert!(daemon.judge_setup().await.is_none(), "off for one read");
        {
            let judge = lock(&daemon.judge);
            assert!(judge.running.is_none() && judge.fingerprint.is_none());
        }
        std::fs::write(&file, on).unwrap();
        let again = daemon.judge_setup().await.expect("on again");
        assert!(again.generation > first.generation, "a fresh generation");
        assert!(lock(&daemon.judge).running.is_some());
        let agent = showing(&daemon, &dir, "again", DIALOG).await;
        daemon.judge_once().await;
        assert_eq!(calls(&fake), 1, "a new screen is judged");
        assert!(record(&daemon, &agent).judged.is_some());
        stop(&daemon, &agent).await;
    }

    /// A positive answer held after its generation check and before its
    /// record, while the judge is switched off and every standing judgment
    /// cleared: once let go it records nothing and announces nothing.
    #[tokio::test]
    async fn a_switch_off_between_the_check_and_the_record_wins() {
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.98, 0.1, 0.0, 0.0]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let mut events = daemon.subscribe_events();
        let agent = showing(&daemon, &dir, "held", DIALOG).await;
        let (reached, resume) = (
            Arc::new(tokio::sync::Barrier::new(2)),
            Arc::new(tokio::sync::Barrier::new(2)),
        );
        lock(&daemon.judge).pause = Some((reached.clone(), resume.clone()));
        let pass = {
            let daemon = daemon.clone();
            tokio::spawn(async move { daemon.judge_once().await })
        };
        reached.wait().await;
        assert_eq!(calls(&fake), 1, "the answer is back and checked");
        std::fs::remove_file(dir.path().join(agentdocker_core::config::FILE_NAME)).unwrap();
        assert!(
            daemon.judge_setup().await.is_none(),
            "switched off and cleared"
        );
        resume.wait().await;
        pass.await.unwrap();
        assert!(
            record(&daemon, &agent).judged.is_none(),
            "nothing persisted"
        );
        assert_eq!(promotions(&mut events), 0, "nothing announced");
        assert_eq!(daemon.judge_status(), JudgeStatus::Off);
        stop(&daemon, &agent).await;
    }

    /// A fifo named `name` in `dir`: a gate for a stand-in to wait at
    /// until the test lets it go.
    #[cfg(unix)]
    fn fifo(dir: &TempDir, name: &str) -> PathBuf {
        let path = dir.path().join(name);
        let raw = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a valid nul-terminated path is passed to mkfifo.
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        path
    }

    /// A process of the test's own, ended and reaped however the test
    /// ends, so a failed test leaves nothing holding its output open.
    #[cfg(unix)]
    struct Owned(std::process::Child);

    #[cfg(unix)]
    impl Owned {
        fn sleeping() -> Self {
            Self(
                std::process::Command::new("sleep")
                    .arg("60")
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap(),
            )
        }

        fn id(&self) -> u32 {
            self.0.id()
        }
    }

    #[cfg(unix)]
    impl Drop for Owned {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Let the stand-in `pid` go from `gate`, where it waits to read. A
    /// fifo opens to write without blocking only while a reader has it
    /// open, and closing it then ends the read. With no reader yet the
    /// open is tried again a moment later; a stand-in gone without
    /// reading is an error as soon as that is seen, and one not at its
    /// gate within `within` is an error then. Nothing here blocks, so a
    /// test whose stand-in never reads fails instead of hanging.
    #[cfg(unix)]
    async fn release(gate: &Path, pid: u32, within: StdDuration) -> Result<(), String> {
        use std::os::unix::fs::OpenOptionsExt;
        let deadline = tokio::time::Instant::now() + within;
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(gate)
            {
                // Closed as it is dropped here, which ends the read.
                Ok(_writer) => return Ok(()),
                Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {}
                Err(e) => return Err(format!("the gate could not be opened: {e}")),
            }
            if !agentdocker_host::procinfo::alive(pid) {
                return Err(format!("stand-in {pid} is gone without reading its gate"));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "stand-in {pid} was not at its gate within {within:?}"
                ));
            }
            tokio::time::sleep(StdDuration::from_millis(10)).await;
        }
    }

    /// A tmux that hangs holds up neither a managed terminal, judged in
    /// the same pass once the capture ends, nor the switch-off, seen while
    /// the capture hangs. The stand-in writes its pid and then blocks on a
    /// fifo until the test lets it go, so the test waits on what it
    /// controls and never on a deadline: the capture's own is left as the
    /// bound a stand-in never let go would meet.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hanging_tmux_holds_neither_a_terminal_nor_the_switch_off() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.98, 0.2, 0.0, 0.0]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let marker = dir.path().join("hung");
        let gate = fifo(&dir, "gate");
        let stand_in = dir.path().join("tmux");
        std::fs::write(
            &stand_in,
            format!(
                "#!/bin/sh\necho $$ > {}\nread line < {}\nexit 1\n",
                marker.display(),
                gate.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o755)).unwrap();
        {
            let mut judge = lock(&daemon.judge);
            judge.tmux = stand_in;
            judge.capture_deadline = TMUX_BOUND;
        }
        /// The stand-in's pid, once the marker holds all of it: the
        /// stand-in is then at its gate or on its way there.
        async fn hanging(marker: &Path) -> u32 {
            eventually(async || std::fs::read_to_string(marker).ok()?.trim().parse().ok()).await
        }
        let mut guest = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let Response::Agent { agent: in_tmux } = daemon
            .handle(Request::Register {
                spec: AgentSpec {
                    name: "in-tmux".into(),
                    workdir: Some(dir.path().to_path_buf()),
                    ..AgentSpec::default()
                },
                pid: Some(guest.id()),
                session: Some(agentdocker_core::multiplexer::Session {
                    kind: "tmux".into(),
                    session: Some("0".into()),
                    pane: Some("%0".into()),
                    socket: Some(dir.path().join("server").display().to_string()),
                    evidence: Evidence::Environment,
                }),
            })
            .await
        else {
            panic!("registered");
        };
        let managed = showing(&daemon, &dir, "managed", DIALOG).await;

        let pass = {
            let daemon = daemon.clone();
            tokio::spawn(async move { daemon.judge_once().await })
        };
        let hung = hanging(&marker).await;
        assert!(!pass.is_finished(), "the capture hangs");
        assert!(
            record(&daemon, &managed).judged.is_none(),
            "nothing judged while the pass reads"
        );
        if let Err(why) = release(&gate, hung, TMUX_BOUND).await {
            panic!("{why}");
        }
        pass.await.unwrap();
        assert!(
            record(&daemon, &managed).judged.is_some(),
            "the terminal was judged in the same pass"
        );
        assert_eq!(calls(&fake), 1, "nothing from the pane was sent");
        assert!(!agentdocker_host::procinfo::alive(hung), "reaped");

        std::fs::remove_file(&marker).unwrap();
        let pass = {
            let daemon = daemon.clone();
            tokio::spawn(async move { daemon.judge_once().await })
        };
        let hung = hanging(&marker).await;
        std::fs::remove_file(dir.path().join(agentdocker_core::config::FILE_NAME)).unwrap();
        let switched = tokio::time::timeout(StdDuration::from_secs(2), daemon.judge_setup())
            .await
            .expect("the switch-off does not wait on the capture");
        assert!(switched.is_none());
        assert_eq!(daemon.judge_status(), JudgeStatus::Off);
        assert!(
            record(&daemon, &managed).judged.is_none(),
            "taken off with it"
        );
        assert!(!pass.is_finished(), "the capture still hangs");
        if let Err(why) = release(&gate, hung, TMUX_BOUND).await {
            panic!("{why}");
        }
        pass.await.unwrap();
        assert_eq!(calls(&fake), 1);
        assert!(!agentdocker_host::procinfo::alive(hung), "reaped");
        let _ = guest.kill();
        let _ = guest.wait();
        stop(&daemon, &managed).await;
        let _ = in_tmux;
    }

    /// Letting a stand-in go never waits without end: a reader gone
    /// before it was let go is reported gone at once, not at the bound,
    /// and a gate nobody comes to read is given up on at the bound the
    /// release was given. The error says which was met; no clock does.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_gate_nobody_reads_is_not_waited_on() {
        let dir = TempDir::new().unwrap();
        let gate = fifo(&dir, "gate");
        let mut reader = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("read line < {}", gate.display()))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        reader.kill().unwrap();
        reader.wait().unwrap();
        let gone = release(&gate, reader.id(), TMUX_BOUND).await.unwrap_err();
        assert!(gone.contains("is gone"), "{gone}");
        // Nobody opens it to read, while the process waited on, this
        // one, is still there.
        let unread = release(&gate, std::process::id(), StdDuration::from_millis(100))
            .await
            .unwrap_err();
        assert!(unread.contains("within"), "{unread}");
    }

    /// How long one tmux command, or a server's exit, may take.
    #[cfg(unix)]
    const TMUX_BOUND: StdDuration = StdDuration::from_secs(10);

    /// tmux servers of the test's own, each on its own socket, ended
    /// however the test ends.
    #[cfg(unix)]
    struct Servers {
        sockets: Vec<PathBuf>,
        pids: Vec<u32>,
    }

    #[cfg(unix)]
    impl Servers {
        fn start(&mut self, socket: &Path, text: &str) {
            let output = Self::bounded(
                std::process::Command::new("tmux")
                    .args(["-f", "/dev/null", "-S"])
                    .arg(socket)
                    .args(["new-session", "-d", "-x", "80", "-y", "24"])
                    .arg(format!("printf '{text}\\n'; trap '' HUP; exec sleep 120")),
                TMUX_BOUND,
            )
            .unwrap();
            // Ended with the rest whatever the answer.
            self.sockets.push(socket.to_owned());
            assert!(
                output.status.success(),
                "tmux new-session on {} failed ({}): {}",
                socket.display(),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            // A pane that ignores hangups outlives its server; it is ended
            // with the rest.
            self.pids.push(Self::pane_pid(socket));
        }

        /// End the server on `socket` and wait until its process is gone.
        /// `kill-server` answers before the server has exited, and a server
        /// on its way out still listens on its socket and closes every
        /// connection it accepts: a `new-session` there in between fails
        /// with "server exited unexpectedly" (seen under coverage on CI).
        /// Once its process has exited nothing accepts there, and the next
        /// client starts a server of its own. Nothing here connects to the
        /// socket itself, so a server that stalls fails the test within
        /// the bound instead of holding it.
        fn kill(socket: &Path) {
            let server = Self::ask(socket, &["display-message", "-p", "-t", "%0", "#{pid}"])
                .parse()
                .unwrap();
            Self::ask(socket, &["kill-server"]);
            assert!(
                Self::exited(server, TMUX_BOUND),
                "the tmux server on {} did not exit",
                socket.display()
            );
        }

        /// Whether `pid` has gone within `bound`. A tmux server is a
        /// daemon, so it is reaped as it exits.
        fn exited(pid: i32, bound: StdDuration) -> bool {
            let deadline = Instant::now() + bound;
            loop {
                if nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None)
                    == Err(nix::errno::Errno::ESRCH)
                {
                    return true;
                }
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(StdDuration::from_millis(20));
            }
        }

        /// Run `command` to its end within `bound`, or end it and say so.
        fn bounded(
            command: &mut std::process::Command,
            bound: StdDuration,
        ) -> Result<std::process::Output, String> {
            let mut child = command
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .map_err(|e| e.to_string())?;
            let deadline = Instant::now() + bound;
            while child.try_wait().map_err(|e| e.to_string())?.is_none() {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{command:?} still ran after {bound:?}"));
                }
                std::thread::sleep(StdDuration::from_millis(10));
            }
            child.wait_with_output().map_err(|e| e.to_string())
        }

        fn ask(socket: &Path, args: &[&str]) -> String {
            let output = Self::bounded(
                std::process::Command::new("tmux")
                    .arg("-S")
                    .arg(socket)
                    .args(args),
                TMUX_BOUND,
            )
            .unwrap();
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }

        fn pane_pid(socket: &Path) -> u32 {
            Self::ask(
                socket,
                &["display-message", "-p", "-t", "%0", "#{pane_pid}"],
            )
            .parse()
            .unwrap()
        }

        fn shows(socket: &Path, text: &str) -> bool {
            Self::ask(socket, &["capture-pane", "-p", "-t", "%0"]).contains(text)
        }
    }

    #[cfg(unix)]
    impl Drop for Servers {
        fn drop(&mut self) {
            for socket in &self.sockets {
                let _ = Self::bounded(
                    std::process::Command::new("tmux")
                        .arg("-S")
                        .arg(socket)
                        .arg("kill-server"),
                    TMUX_BOUND,
                );
            }
            for pid in &self.pids {
                let _ = std::process::Command::new("kill")
                    .arg(pid.to_string())
                    .output();
            }
        }
    }

    /// A tmux that never answers, here a client waiting on a socket
    /// whose listener never accepts, and a server that never exits are
    /// each given up within their bound rather than holding the test.
    #[cfg(unix)]
    #[test]
    fn a_stalled_tmux_is_given_up_within_its_bound() {
        let bound = StdDuration::from_millis(300);
        let started = Instant::now();
        assert!(!Servers::exited(std::process::id() as i32, bound));
        let mut ended = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        ended.kill().unwrap();
        ended.wait().unwrap();
        assert!(Servers::exited(ended.id() as i32, bound));
        if multiplexer::tmux::available() {
            let dir = TempDir::new().unwrap();
            let socket = dir.path().join("stalled");
            let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            assert!(
                Servers::bounded(
                    std::process::Command::new("tmux")
                        .arg("-S")
                        .arg(&socket)
                        .arg("kill-server"),
                    bound,
                )
                .is_err()
            );
        }
        assert!(started.elapsed() < StdDuration::from_secs(5));
    }

    /// Two tmux servers each have a `%0`. Only the screen of the agent's
    /// own server and pane is sent; once the pane or the server is
    /// replaced, the pane no longer holds the agent's process and nothing
    /// of it is sent. The test's servers are its own, on sockets of its
    /// own; nothing here touches any other server.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_tmux_pane_is_read_only_at_the_agents_server_while_it_holds_the_agent() {
        if !multiplexer::tmux::available() {
            eprintln!("tmux is not installed here; skipping");
            return;
        }
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.1, 0.1, 0.0, 0.0]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let mut servers = Servers {
            sockets: Vec::new(),
            pids: Vec::new(),
        };
        let other = dir.path().join("o");
        let own = dir.path().join("a");
        servers.start(&other, "SENTINEL_OTHER_SERVER");
        servers.start(&own, "SENTINEL_AGENTS_SERVER");
        for socket in [&other, &own] {
            assert_eq!(
                Servers::ask(socket, &["display-message", "-p", "-t", "%0", "#{pane_id}"]),
                "%0"
            );
        }
        eventually(async || Servers::shows(&own, "SENTINEL_AGENTS_SERVER").then_some(())).await;
        eventually(async || Servers::shows(&other, "SENTINEL_OTHER_SERVER").then_some(())).await;
        let pid = Servers::pane_pid(&own);
        let Response::Agent { agent } = daemon
            .handle(Request::Register {
                spec: AgentSpec {
                    name: "paned".into(),
                    workdir: Some(dir.path().to_path_buf()),
                    ..AgentSpec::default()
                },
                pid: Some(pid),
                session: Some(agentdocker_core::multiplexer::Session {
                    kind: "tmux".into(),
                    session: Some("0".into()),
                    pane: Some("%0".into()),
                    socket: Some(own.display().to_string()),
                    evidence: Evidence::Environment,
                }),
            })
            .await
        else {
            panic!("registered");
        };
        let sent = |fake: &Shared| -> String {
            fake.lock()
                .unwrap()
                .seen
                .iter()
                .map(|(_, body)| body["state"]["screen"].as_str().unwrap_or("").to_owned())
                .collect::<Vec<_>>()
                .join("\n")
        };
        daemon.judge_once().await;
        assert_eq!(calls(&fake), 1);
        let screens = sent(&fake);
        assert!(screens.contains("SENTINEL_AGENTS_SERVER"), "{screens}");
        assert!(!screens.contains("SENTINEL_OTHER_SERVER"), "{screens}");

        // The pane is given another process under the same id; the agent
        // lives on outside it.
        assert!(
            std::process::Command::new("tmux")
                .arg("-S")
                .arg(&own)
                .args(["respawn-pane", "-k", "-t", "%0"])
                .arg("printf 'SENTINEL_REPLACED_PANE\\n'; exec sleep 120")
                .status()
                .unwrap()
                .success()
        );
        eventually(async || Servers::shows(&own, "SENTINEL_REPLACED_PANE").then_some(())).await;
        assert_ne!(Servers::pane_pid(&own), pid);
        daemon.judge_once().await;
        daemon.judge_once().await;
        assert_eq!(calls(&fake), 1, "nothing of a pane that lost the agent");

        // The server is replaced by another on the same socket, with a %0
        // of its own.
        Servers::kill(&own);
        servers.start(&own, "SENTINEL_NEW_SERVER");
        eventually(async || Servers::shows(&own, "SENTINEL_NEW_SERVER").then_some(())).await;
        daemon.judge_once().await;
        daemon.judge_once().await;
        assert_eq!(
            calls(&fake),
            1,
            "nothing of a server that is not the agent's"
        );
        let screens = sent(&fake);
        assert!(!screens.contains("SENTINEL_REPLACED_PANE"));
        assert!(!screens.contains("SENTINEL_NEW_SERVER"));
        let _ = agent;
    }

    /// The screen a live herdr 0.9.3 gave `pane.read` for a pane showing
    /// an approval dialog under a `$ ` prompt, escapes already stripped.
    #[cfg(unix)]
    const HERDR_DIALOG: &str =
        "Bash command\n\n  rm -rf build\n\nDo you want to proceed?\n> 1. Yes\n  2. No\n$\n";

    /// A herdr server of the test's own, at the default session's socket
    /// under the test's directory, where the judge is told to look; each
    /// herdr request is given half a second.
    #[cfg(unix)]
    fn herdr_fake(
        daemon: &Arc<Daemon>,
        dir: &TempDir,
        panes: Value,
    ) -> super::super::herdr::fake::Fake {
        let herdr_dir = dir.path().join("herdr");
        let fake = super::super::herdr::fake::Fake::start(&herdr_dir.join("herdr.sock"), panes);
        look_for_herdr_in(daemon, herdr_dir, StdDuration::from_millis(500));
        fake
    }

    /// Have the judge find herdr's sockets under `herdr_dir`, giving each
    /// herdr request `timeout`.
    #[cfg(unix)]
    fn look_for_herdr_in(daemon: &Daemon, herdr_dir: PathBuf, timeout: StdDuration) {
        let mut judge = lock(&daemon.judge);
        judge.herdr_socket_of = Arc::new(move |name: Option<&str>| {
            agentdocker_host::multiplexer::herdr_socket_in(&herdr_dir, name)
        });
        judge.herdr_timeout = timeout;
    }

    /// An agent AgentDocker holds no terminal for, recorded in a herdr
    /// pane of the default session — registered from `w1:p1` — and naming
    /// `session` as its provider session.
    #[cfg(unix)]
    async fn in_herdr_pane(
        daemon: &Arc<Daemon>,
        dir: &TempDir,
        name: &str,
        session: &str,
    ) -> AgentId {
        let agent = naming(daemon, dir, name, session).await;
        put_in_herdr(daemon, &agent);
        agent
    }

    /// A live agent AgentDocker holds no terminal for, naming `session` as
    /// its provider session, and in no multiplexer yet.
    #[cfg(unix)]
    async fn naming(daemon: &Arc<Daemon>, dir: &TempDir, name: &str, session: &str) -> AgentId {
        let mut spec = AgentSpec {
            name: name.into(),
            runtime: "gemini".into(),
            workdir: Some(dir.path().to_path_buf()),
            ..AgentSpec::default()
        };
        spec.labels.insert("session_id".into(), session.into());
        let Response::Agent { agent } = daemon
            .handle(Request::Register {
                spec,
                pid: None,
                session: None,
            })
            .await
        else {
            panic!("registered");
        };
        agent.id
    }

    /// Record `agent` in a pane of herdr's default session, registered
    /// from `w1:p1`.
    #[cfg(unix)]
    fn put_in_herdr(daemon: &Daemon, agent: &AgentId) {
        let mut state = lock(&daemon.state);
        let record = state.registry.get_mut(agent).unwrap();
        record.session = Some(agentdocker_core::multiplexer::Session {
            kind: "herdr".into(),
            session: None,
            pane: Some("w1:p1".into()),
            socket: None,
            evidence: Evidence::Environment,
        });
        let record = record.clone();
        state.store.upsert_agent(&record).unwrap();
    }

    /// Every screen sent to the stand-in for the API, joined.
    #[cfg(unix)]
    fn sent(fake: &Shared) -> String {
        fake.lock()
            .unwrap()
            .seen
            .iter()
            .map(|(_, body)| body["state"]["screen"].as_str().unwrap_or("").to_owned())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The acceptance for herdr: the pane holding the agent's provider
    /// session is read as its visible screen and judged as a tmux pane is;
    /// a pane holding another session is never read; every read comes
    /// between two readings of the panes that found the same pane; and
    /// only reads reach herdr.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_herdr_pane_holding_the_agents_session_is_read_and_judged() {
        use super::super::herdr::fake::pane;
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.96, 0.31, 0.02, 0.01]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let herdr = herdr_fake(
            &daemon,
            &dir,
            json!([
                pane("w1:p1", "blocked", Some("thread-1")),
                pane("w1:p2", "idle", Some("thread-2")),
            ]),
        );
        herdr.show("w1:p1", HERDR_DIALOG);
        herdr.show("w1:p2", "SENTINEL_OTHER_PANE\n");
        let agent = in_herdr_pane(&daemon, &dir, "in-herdr", "thread-1").await;

        daemon.judge_once().await;
        assert_eq!(calls(&fake), 1);
        let screens = sent(&fake);
        assert!(screens.contains("Do you want to proceed?"), "{screens}");
        assert!(!screens.contains("SENTINEL_OTHER_PANE"), "{screens}");
        let judged = record(&daemon, &agent).judged.expect("judged");
        assert_eq!(judged.reason, agentdocker_core::WaitReason::Permission);
        assert_eq!(judged.permille, 960);
        assert!(matches!(
            activity(&daemon, &agent).await,
            Activity::Waiting {
                judged: Some(_),
                ..
            }
        ));

        assert_eq!(
            herdr.read_params()[0],
            json!({"pane_id": "w1:p1", "source": "visible", "format": "text", "strip_ansi": true})
        );
        assert!(herdr.panes_read().iter().all(|p| p == "w1:p1"));
        let methods = herdr.methods();
        assert!(
            !methods.is_empty() && methods.len().is_multiple_of(3),
            "{methods:?}"
        );
        assert!(
            methods
                .chunks(3)
                .all(|c| c == ["pane.list", "pane.read", "pane.list"]),
            "each read between two identity checks: {methods:?}"
        );
    }

    /// A pane the session has left is never read: not the pane the agent
    /// registered from once another session holds it, not while no pane
    /// holds the session, and a screen read while the session moved to
    /// another pane is dropped unsent. The pane holding it now is read.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_moved_herdr_pane_is_never_read() {
        use super::super::herdr::fake::{Reads, pane};
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.96, 0.31, 0.02, 0.01]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        // The pane the agent registered from now holds another session.
        let herdr = herdr_fake(
            &daemon,
            &dir,
            json!([pane("w1:p1", "blocked", Some("thread-2"))]),
        );
        herdr.show(
            "w1:p1",
            "SENTINEL_REGISTERED_PANE\nDo you want to proceed?\n",
        );
        herdr.show("w2:p4", HERDR_DIALOG);
        let agent = in_herdr_pane(&daemon, &dir, "in-herdr", "thread-1").await;
        daemon.judge_once().await;
        daemon.judge_once().await;
        assert!(herdr.read_params().is_empty(), "no pane holds the session");
        assert_eq!(calls(&fake), 0);

        // The session is back in w1:p1, and moves to w2:p4 while w1:p1 is
        // read: what was read is dropped.
        herdr.set_panes(json!([pane("w1:p1", "blocked", Some("thread-1"))]));
        herdr.reads(Reads::AnswerThenMove(json!([
            pane("w1:p1", "idle", Some("thread-2")),
            pane("w2:p4", "blocked", Some("thread-1")),
        ])));
        daemon.judge_once().await;
        assert_eq!(herdr.panes_read(), ["w1:p1"]);
        assert_eq!(
            calls(&fake),
            0,
            "a screen read as the pane moved is not sent"
        );
        assert_eq!(lock(&daemon.judge).reads, 0, "nor counted as read");
        assert!(record(&daemon, &agent).judged.is_none());

        // Settled in w2:p4: that pane is read, never w1:p1 by the id the
        // agent registered with.
        herdr.reads(Reads::Answer);
        daemon.judge_once().await;
        assert_eq!(calls(&fake), 1);
        assert!(herdr.panes_read()[1..].iter().all(|p| p == "w2:p4"));
        let screens = sent(&fake);
        assert!(!screens.contains("SENTINEL_REGISTERED_PANE"), "{screens}");
        assert!(record(&daemon, &agent).judged.is_some());
    }

    /// Two panes claiming the agent's provider session: neither is the
    /// agent's, and neither is read.
    #[cfg(unix)]
    #[tokio::test]
    async fn two_herdr_panes_claiming_the_session_are_not_read() {
        use super::super::herdr::fake::pane;
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.96, 0.31, 0.02, 0.01]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let herdr = herdr_fake(
            &daemon,
            &dir,
            json!([
                pane("w1:p1", "blocked", Some("thread-1")),
                pane("w2:p1", "blocked", Some("thread-1")),
            ]),
        );
        herdr.show("w1:p1", HERDR_DIALOG);
        herdr.show("w2:p1", HERDR_DIALOG);
        let agent = in_herdr_pane(&daemon, &dir, "in-herdr", "thread-1").await;
        daemon.judge_once().await;
        daemon.judge_once().await;
        assert!(herdr.read_params().is_empty(), "{:?}", herdr.methods());
        assert!(herdr.methods().iter().all(|m| m == "pane.list"));
        assert_eq!(lock(&daemon.judge).reads, 0);
        assert_eq!(calls(&fake), 0);
        assert!(record(&daemon, &agent).judged.is_none());
    }

    /// Two live agents claiming one provider session on one herdr socket,
    /// with exactly one pane holding it: the session is neither's, as the
    /// status bridge has it, so the pane is not read, nothing is sent and
    /// neither is judged, until one alone claims it.
    #[cfg(unix)]
    #[tokio::test]
    async fn two_agents_claiming_one_herdr_session_are_neither_judged() {
        use super::super::herdr::fake::pane;
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.96, 0.31, 0.02, 0.01]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let herdr = herdr_fake(
            &daemon,
            &dir,
            json!([pane("w1:p1", "blocked", Some("thread-1"))]),
        );
        herdr.show("w1:p1", HERDR_DIALOG);
        let twin_a = in_herdr_pane(&daemon, &dir, "twin-a", "thread-1").await;
        let twin_b = in_herdr_pane(&daemon, &dir, "twin-b", "thread-1").await;
        daemon.judge_once().await;
        daemon.judge_once().await;
        assert!(herdr.read_params().is_empty(), "{:?}", herdr.methods());
        assert_eq!(calls(&fake), 0);
        assert_eq!(lock(&daemon.judge).reads, 0);
        assert!(record(&daemon, &twin_a).judged.is_none());
        assert!(record(&daemon, &twin_b).judged.is_none());

        // One ends: the other alone claims the session, and is judged.
        lock(&daemon.state)
            .registry
            .get_mut(&twin_b)
            .unwrap()
            .status = AgentStatus::Exited { code: Some(0) };
        daemon.judge_once().await;
        assert_eq!(calls(&fake), 1);
        assert!(record(&daemon, &twin_a).judged.is_some());
        assert!(record(&daemon, &twin_b).judged.is_none());
    }

    /// A second agent claiming the session while the pane is read: what was
    /// read is dropped unsent, and the pane is not read again while two
    /// claim it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_second_claimant_arriving_while_a_herdr_pane_is_read_drops_it() {
        use super::super::herdr::fake::pane;
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.96, 0.31, 0.02, 0.01]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let herdr = herdr_fake(
            &daemon,
            &dir,
            json!([pane("w1:p1", "blocked", Some("thread-1"))]),
        );
        herdr.show("w1:p1", HERDR_DIALOG);
        let agent = in_herdr_pane(&daemon, &dir, "first", "thread-1").await;
        let second = naming(&daemon, &dir, "second", "thread-1").await;
        {
            let (daemon, second) = (daemon.clone(), second.clone());
            herdr.on_next_read(move || put_in_herdr(&daemon, &second));
        }
        daemon.judge_once().await;
        assert_eq!(
            herdr.panes_read(),
            ["w1:p1"],
            "read once, before it arrived"
        );
        assert_eq!(calls(&fake), 0, "what was read is not sent");
        assert_eq!(lock(&daemon.judge).reads, 0, "nor counted as read");
        daemon.judge_once().await;
        assert_eq!(herdr.panes_read().len(), 1, "not read while two claim it");
        assert_eq!(calls(&fake), 0);
        assert!(record(&daemon, &agent).judged.is_none());
        assert!(record(&daemon, &second).judged.is_none());
    }

    /// A second claimant arriving after the last read, while the answer is
    /// between its checks and its record: nothing is recorded.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_second_claimant_before_the_record_keeps_the_judgment_off() {
        use super::super::herdr::fake::pane;
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.96, 0.31, 0.02, 0.01]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let mut events = daemon.subscribe_events();
        let herdr = herdr_fake(
            &daemon,
            &dir,
            json!([pane("w1:p1", "blocked", Some("thread-1"))]),
        );
        herdr.show("w1:p1", HERDR_DIALOG);
        let agent = in_herdr_pane(&daemon, &dir, "first", "thread-1").await;
        let second = naming(&daemon, &dir, "second", "thread-1").await;
        let (reached, resume) = (
            Arc::new(tokio::sync::Barrier::new(2)),
            Arc::new(tokio::sync::Barrier::new(2)),
        );
        lock(&daemon.judge).pause = Some((reached.clone(), resume.clone()));
        let pass = {
            let daemon = daemon.clone();
            tokio::spawn(async move { daemon.judge_once().await })
        };
        reached.wait().await;
        assert_eq!(calls(&fake), 1, "the answer is back and checked");
        put_in_herdr(&daemon, &second);
        resume.wait().await;
        pass.await.unwrap();
        assert!(record(&daemon, &agent).judged.is_none(), "nothing recorded");
        assert!(record(&daemon, &second).judged.is_none());
        assert_eq!(promotions(&mut events), 0, "nothing announced");
    }

    /// A herdr that refuses the read, answers out of shape, cuts the screen
    /// to nothing, never answers or is not there leaves the agent unjudged
    /// and is no failure of the judge's: no `judge_failed`, no problem in
    /// its status. A managed terminal in the same pass is judged all the
    /// same, and a hanging read holds a pass only for its timeout.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_herdr_read_that_fails_or_hangs_leaves_the_agent_unjudged_quietly() {
        use super::super::herdr::fake::{Reads, pane};
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.96, 0.31, 0.02, 0.01]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let mut events = daemon.subscribe_events();
        let herdr = herdr_fake(
            &daemon,
            &dir,
            json!([pane("w1:p1", "blocked", Some("thread-1"))]),
        );
        herdr.show("w1:p1", HERDR_DIALOG);
        let agent = in_herdr_pane(&daemon, &dir, "in-herdr", "thread-1").await;
        let managed = showing(&daemon, &dir, "managed", DIALOG).await;

        let read = |kind: &str, text: &str, truncated: bool| {
            json!({"id": "agentdocker-activity", "result": {"type": kind, "read": {
                "pane_id": "w1:p1", "workspace_id": "w1", "tab_id": "w1:t1",
                "source": "visible", "format": "text", "text": text,
                "revision": 0, "truncated": truncated,
            }}})
        };
        for reads in [
            Reads::Hang,
            Reads::Refuse,
            Reads::Reply(read("pane_snapshot", HERDR_DIALOG, false)),
            Reads::Reply(read("pane_read", "", true)),
            Reads::Reply(
                json!({"id": "agentdocker-activity", "result": {"type": "pane_read", "read": {"pane_id": "w1:p1"}}}),
            ),
        ] {
            herdr.reads(reads.clone());
            let started = Instant::now();
            daemon.judge_once().await;
            assert!(
                started.elapsed() < StdDuration::from_secs(5),
                "{reads:?} held the pass"
            );
        }
        // herdr gone.
        lock(&daemon.judge).herdr_socket_of = Arc::new(|name: Option<&str>| {
            agentdocker_host::multiplexer::herdr_socket_in(Path::new("/nonexistent-herdr"), name)
        });
        daemon.judge_once().await;

        assert!(
            record(&daemon, &managed).judged.is_some(),
            "the terminal was judged"
        );
        assert_eq!(calls(&fake), 1, "nothing of the herdr pane was sent");
        assert!(record(&daemon, &agent).judged.is_none());
        assert!(herdr.read_params().len() >= 5, "{:?}", herdr.methods());
        let JudgeStatus::On { problem, .. } = daemon.judge_status() else {
            panic!("on");
        };
        assert_eq!(problem, None, "an unread pane is not the judge's problem");
        while let Ok(event) = events.try_recv() {
            assert!(
                !matches!(event.kind, EventKind::JudgeFailed { .. }),
                "{:?}",
                event.kind
            );
        }
        stop(&daemon, &managed).await;
    }

    /// A herdr that takes connections and never answers `pane.list` costs
    /// a pass one timeout, not one per agent in it: the socket is asked no
    /// more that pass, a managed terminal is judged all the same, and the
    /// next pass asks again.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_silent_herdr_costs_a_pass_one_timeout() {
        use std::sync::atomic::AtomicUsize;
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.96, 0.31, 0.02, 0.01]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let herdr_dir = dir.path().join("herdr");
        std::fs::create_dir_all(&herdr_dir).unwrap();
        let listener = tokio::net::UnixListener::bind(herdr_dir.join("herdr.sock")).unwrap();
        let asked = Arc::new(AtomicUsize::new(0));
        {
            let asked = asked.clone();
            tokio::spawn(async move {
                // Every connection is taken and held open; nothing is
                // ever answered.
                let mut open = Vec::new();
                while let Ok((stream, _)) = listener.accept().await {
                    asked.fetch_add(1, Ordering::SeqCst);
                    open.push(stream);
                }
            });
        }
        let timeout = StdDuration::from_secs(1);
        look_for_herdr_in(&daemon, herdr_dir, timeout);
        let first = in_herdr_pane(&daemon, &dir, "first", "thread-1").await;
        let second = in_herdr_pane(&daemon, &dir, "second", "thread-2").await;
        let managed = showing(&daemon, &dir, "managed", DIALOG).await;

        daemon.judge_once().await;
        // One ask is one timeout at most, not one per agent; a count rather
        // than a stopwatch, so a slow machine cannot fail it.
        assert_eq!(asked.load(Ordering::SeqCst), 1, "asked once this pass");
        assert!(
            record(&daemon, &managed).judged.is_some(),
            "the terminal was judged"
        );
        assert_eq!(calls(&fake), 1);
        assert!(record(&daemon, &first).judged.is_none());
        assert!(record(&daemon, &second).judged.is_none());

        daemon.judge_once().await;
        assert_eq!(asked.load(Ordering::SeqCst), 2, "asked again the next pass");
        stop(&daemon, &managed).await;
    }

    /// What herdr answered — a refused read, or a session no pane holds —
    /// is that pane's alone: every other session on the socket is still
    /// looked for and read in the same pass.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_herdr_read_does_not_silence_the_socket() {
        use super::super::herdr::fake::{Reads, pane};
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.96, 0.31, 0.02, 0.01]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let herdr = herdr_fake(
            &daemon,
            &dir,
            json!([
                pane("w1:p1", "blocked", Some("thread-1")),
                pane("w1:p2", "blocked", Some("thread-2")),
            ]),
        );
        herdr.reads(Reads::Refuse);
        in_herdr_pane(&daemon, &dir, "one", "thread-1").await;
        in_herdr_pane(&daemon, &dir, "two", "thread-2").await;
        in_herdr_pane(&daemon, &dir, "nowhere", "thread-9").await;
        daemon.judge_once().await;
        let mut read = herdr.panes_read();
        read.sort();
        assert_eq!(read, ["w1:p1", "w1:p2"], "each held pane was read");
        assert_eq!(
            herdr.methods().iter().filter(|m| *m == "pane.list").count(),
            3,
            "every session was looked for"
        );
        assert_eq!(calls(&fake), 0);
    }

    /// Every `agent_judgment_cleared` so far, as agent and reason.
    fn clearings(events: &mut tokio::sync::broadcast::Receiver<Event>) -> Vec<(AgentId, String)> {
        let mut cleared = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let EventKind::AgentJudgmentCleared { agent, reason } = event.kind {
                cleared.push((agent, reason));
            }
        }
        cleared
    }

    const UNREADABLE: &str = "screen_unreadable";

    /// A second agent claiming the session after the judgment: the screen
    /// is no longer the judged agent's to read, so its judgment comes off
    /// in the next pass, with one event however many passes follow, and
    /// the pane is not read while two claim it. Once one alone claims it
    /// again, its screen is asked about afresh.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_herdr_twin_arriving_after_a_judgment_clears_it() {
        use super::super::herdr::fake::pane;
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.96, 0.31, 0.02, 0.01]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let mut events = daemon.subscribe_events();
        let herdr = herdr_fake(
            &daemon,
            &dir,
            json!([pane("w1:p1", "blocked", Some("thread-1"))]),
        );
        herdr.show("w1:p1", HERDR_DIALOG);
        let agent = in_herdr_pane(&daemon, &dir, "first", "thread-1").await;
        daemon.judge_once().await;
        assert!(record(&daemon, &agent).judged.is_some());
        assert_eq!(calls(&fake), 1);
        let read = herdr.panes_read().len();

        let twin = in_herdr_pane(&daemon, &dir, "twin", "thread-1").await;
        for _ in 0..3 {
            daemon.judge_once().await;
        }
        assert!(record(&daemon, &agent).judged.is_none(), "taken off");
        assert!(!matches!(
            activity(&daemon, &agent).await,
            Activity::Waiting { .. }
        ));
        assert_eq!(
            clearings(&mut events),
            [(agent.clone(), UNREADABLE.to_owned())],
            "one event for the judgment"
        );
        assert_eq!(
            herdr.panes_read().len(),
            read,
            "not read while two claim it"
        );
        assert!(record(&daemon, &twin).judged.is_none());
        assert_eq!(calls(&fake), 1);

        // The twin ends: the screen is the first agent's again, watched
        // from the start and asked about anew.
        lock(&daemon.state).registry.get_mut(&twin).unwrap().status =
            AgentStatus::Exited { code: Some(0) };
        daemon.judge_once().await;
        assert_eq!(calls(&fake), 2);
        assert!(record(&daemon, &agent).judged.is_some());
    }

    /// The session moving to another pane while it is read, and later its
    /// pane holding another session with none holding the agent's: each
    /// time the screen is lost, and the judgment comes off in that pass,
    /// one event for each judgment.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_moved_or_replaced_herdr_pane_clears_its_judgment() {
        use super::super::herdr::fake::{Reads, pane};
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.96, 0.31, 0.02, 0.01]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let mut events = daemon.subscribe_events();
        let herdr = herdr_fake(
            &daemon,
            &dir,
            json!([pane("w1:p1", "blocked", Some("thread-1"))]),
        );
        herdr.show("w1:p1", HERDR_DIALOG);
        herdr.show("w2:p4", HERDR_DIALOG);
        let agent = in_herdr_pane(&daemon, &dir, "in-herdr", "thread-1").await;
        daemon.judge_once().await;
        assert!(record(&daemon, &agent).judged.is_some());

        // Moved to w2:p4 as w1:p1 is read.
        herdr.reads(Reads::AnswerThenMove(json!([
            pane("w1:p1", "idle", Some("thread-2")),
            pane("w2:p4", "blocked", Some("thread-1")),
        ])));
        daemon.judge_once().await;
        assert!(record(&daemon, &agent).judged.is_none(), "moved");
        assert_eq!(
            clearings(&mut events),
            [(agent.clone(), UNREADABLE.to_owned())]
        );

        // Settled in w2:p4, where it is read and judged afresh.
        herdr.reads(Reads::Answer);
        daemon.judge_once().await;
        assert_eq!(calls(&fake), 2);
        assert!(record(&daemon, &agent).judged.is_some());

        // The pane is given to another session; none holds the agent's.
        herdr.set_panes(json!([pane("w2:p4", "idle", Some("thread-9"))]));
        for _ in 0..3 {
            daemon.judge_once().await;
        }
        assert!(record(&daemon, &agent).judged.is_none(), "replaced");
        assert_eq!(
            clearings(&mut events),
            [(agent.clone(), UNREADABLE.to_owned())],
            "one event for the second judgment"
        );
        assert_eq!(calls(&fake), 2);
    }

    /// A herdr that does not answer `pane.list` says nothing of the
    /// agent's screen: the judgment stands through fewer than
    /// [`judgment::OUTAGE_PASSES`] silent passes in a row, a pass that reads
    /// the screen starts the count again, and the judgment comes off once
    /// on the last of that many in a row.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_silent_herdr_clears_a_judgment_only_after_passes_in_a_row() {
        use super::super::herdr::fake::pane;
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.96, 0.31, 0.02, 0.01]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let mut events = daemon.subscribe_events();
        let herdr = herdr_fake(
            &daemon,
            &dir,
            json!([pane("w1:p1", "blocked", Some("thread-1"))]),
        );
        herdr.show("w1:p1", HERDR_DIALOG);
        let agent = in_herdr_pane(&daemon, &dir, "in-herdr", "thread-1").await;
        daemon.judge_once().await;
        let judged = record(&daemon, &agent).judged.expect("judged");

        let passes = async |n: u32| {
            for _ in 0..n {
                daemon.judge_once().await;
            }
        };
        herdr.silence(true);
        passes(1).await;
        assert_eq!(record(&daemon, &agent).judged.as_ref(), Some(&judged));
        assert!(
            clearings(&mut events).is_empty(),
            "one silent pass clears nothing"
        );
        passes(judgment::OUTAGE_PASSES - 2).await;
        assert_eq!(record(&daemon, &agent).judged.as_ref(), Some(&judged));
        assert!(clearings(&mut events).is_empty());

        // Answering again: the same screen, and the count starts over.
        herdr.silence(false);
        passes(1).await;
        assert_eq!(record(&daemon, &agent).judged.as_ref(), Some(&judged));
        herdr.silence(true);
        passes(judgment::OUTAGE_PASSES - 1).await;
        assert_eq!(
            record(&daemon, &agent).judged.as_ref(),
            Some(&judged),
            "silent passes not in a row"
        );
        assert!(clearings(&mut events).is_empty());

        passes(1).await;
        assert!(record(&daemon, &agent).judged.is_none());
        passes(2).await;
        assert_eq!(
            clearings(&mut events),
            [(agent.clone(), UNREADABLE.to_owned())],
            "once, on the last pass in a row"
        );
        assert_eq!(calls(&fake), 1);
    }

    /// A tmux pane the agent registered from, read through a stand-in for
    /// tmux: a tmux that runs past its deadline clears the judgment only
    /// after [`judgment::OUTAGE_PASSES`] passes in a row; a pane tmux says
    /// is not there, or one that no longer holds the agent's process,
    /// clears it in the pass that finds it so, one event each. The
    /// hanging stand-in blocks on a gate nothing ever opens, so only the
    /// capture's deadline ends it. The outage is counted at a short
    /// deadline, whether or not a stand-in started in time to reach its
    /// gate; that the deadline ends and reaps one is checked apart, on a
    /// pass whose stand-in is seen to have reached its gate, the deadline
    /// doubled from half a second up to the suite's bound until one is.
    /// The agent's process and the stranger's are the test's own, ended
    /// with it however it ends.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_tmux_pane_clears_its_judgment() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.98, 0.2, 0.0, 0.0]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let mut events = daemon.subscribe_events();
        let guest = Owned::sleeping();
        let stranger = Owned::sleeping();
        // How the stand-in answers: `ok`, `hang` (past its deadline),
        // `gone` (tmux says the pane is not there) or `replaced` (the pane
        // holds a process that is not the agent's). A hanging stand-in
        // leaves its pid in `hung` before it blocks.
        let mode = dir.path().join("mode");
        let set = |how: &str| std::fs::write(&mode, how).unwrap();
        set("ok");
        let gate = fifo(&dir, "gate");
        let hung = dir.path().join("hung");
        let stand_in = dir.path().join("tmux");
        std::fs::write(
            &stand_in,
            format!(
                "#!/bin/sh\n\
                 mode=$(cat '{mode}')\n\
                 case \"$mode\" in\n\
                 hang) echo $$ >> '{hung}'; read line < '{gate}'; exit 1;;\n\
                 gone) echo \"can't find pane: %0\" >&2; exit 1;;\n\
                 esac\n\
                 case \"$3\" in\n\
                 display-message) if [ \"$mode\" = replaced ]; then echo {stranger}; else echo {guest}; fi;;\n\
                 capture-pane) printf 'Bash command\\n\\n  rm -rf build\\n\\nDo you want to proceed?\\n> 1. Yes\\n  2. No\\n';;\n\
                 esac\n",
                mode = mode.display(),
                hung = hung.display(),
                gate = gate.display(),
                stranger = stranger.id(),
                guest = guest.id(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A stand-in that answers is given the bound, so a slow start on a
        // loaded machine is not taken for a hang; only the hanging phase
        // shortens the deadline, which is then what ends the stand-in.
        let bound = |deadline| lock(&daemon.judge).capture_deadline = deadline;
        lock(&daemon.judge).tmux = stand_in;
        bound(TMUX_BOUND);
        let Response::Agent { agent } = daemon
            .handle(Request::Register {
                spec: AgentSpec {
                    name: "in-tmux".into(),
                    workdir: Some(dir.path().to_path_buf()),
                    ..AgentSpec::default()
                },
                pid: Some(guest.id()),
                session: Some(agentdocker_core::multiplexer::Session {
                    kind: "tmux".into(),
                    session: Some("0".into()),
                    pane: Some("%0".into()),
                    socket: Some(dir.path().join("server").display().to_string()),
                    evidence: Evidence::Environment,
                }),
            })
            .await
        else {
            panic!("registered");
        };
        let agent = agent.id;
        daemon.judge_once().await;
        assert_eq!(calls(&fake), 1);
        assert!(
            record(&daemon, &agent).judged.is_some(),
            "judged from the pane"
        );

        // tmux runs past its deadline: its server, not the pane. The
        // stand-in waits at a gate nobody opens, so the deadline is all
        // that ends it, whatever the machine is doing meanwhile.
        set("hang");
        bound(StdDuration::from_millis(300));
        for _ in 1..judgment::OUTAGE_PASSES {
            daemon.judge_once().await;
        }
        assert!(record(&daemon, &agent).judged.is_some(), "stands for now");
        assert!(clearings(&mut events).is_empty());
        daemon.judge_once().await;
        assert!(record(&daemon, &agent).judged.is_none());
        assert_eq!(
            clearings(&mut events),
            [(agent.clone(), UNREADABLE.to_owned())]
        );
        // A stand-in that reached its gate in those passes was ended at
        // the deadline and reaped before its pass went on. On a loaded
        // machine none may reach it in 300 ms; the passes' counting does
        // not depend on it, and what follows does not either.
        let gated = || -> Vec<u32> {
            std::fs::read_to_string(&hung)
                .unwrap_or_default()
                .lines()
                .map(|line| line.trim().parse().unwrap())
                .collect()
        };
        for pid in gated() {
            assert!(!agentdocker_host::procinfo::alive(pid), "{pid} reaped");
        }
        // And one seen to reach its gate is ended by the deadline alone. A
        // pass whose stand-in wrote its pid had it at the gate before the
        // deadline; nothing opens the gate, so the deadline is what ended
        // it. A pass whose stand-in had not started by then proves
        // nothing, and is run again with twice the deadline, up to the
        // suite's bound to start in: half a second on a machine at rest,
        // never a race on a loaded one.
        let mut deadline = StdDuration::from_millis(500);
        let at_gate = loop {
            let before = gated().len();
            bound(deadline);
            daemon.judge_once().await;
            if let Some(pid) = gated().get(before).copied() {
                break pid;
            }
            assert!(
                deadline < TMUX_BOUND,
                "no stand-in reached its gate within {TMUX_BOUND:?}"
            );
            deadline = (deadline * 2).min(TMUX_BOUND);
        };
        assert!(
            !agentdocker_host::procinfo::alive(at_gate),
            "{at_gate} ended at the deadline and reaped"
        );
        bound(TMUX_BOUND);

        for (how, calls_before) in [("gone", 2), ("replaced", 3)] {
            set("ok");
            daemon.judge_once().await;
            assert_eq!(calls(&fake), calls_before, "asked about afresh");
            assert!(record(&daemon, &agent).judged.is_some());
            set(how);
            for _ in 0..3 {
                daemon.judge_once().await;
            }
            assert!(record(&daemon, &agent).judged.is_none(), "{how}");
            assert_eq!(
                clearings(&mut events),
                [(agent.clone(), UNREADABLE.to_owned())],
                "{how}: one event"
            );
        }
        assert_eq!(calls(&fake), 3, "nothing sent of an unreadable pane");
        drop((guest, stranger));
    }

    /// A judged agent whose screen there is no longer any source for — its
    /// terminal gone while its record still lives — loses the judgment in
    /// the next pass, once.
    #[tokio::test]
    async fn a_judged_agent_left_with_no_screen_is_cleared() {
        let dir = TempDir::new().unwrap();
        let (url, _fake) = server([0.98, 0.2, 0.0, 0.0]);
        configure(&dir, &url, "");
        let daemon = open(&dir);
        let mut events = daemon.subscribe_events();
        let agent = showing(&daemon, &dir, "managed", DIALOG).await;
        daemon.judge_once().await;
        assert!(record(&daemon, &agent).judged.is_some());
        let session = daemon.take_terminal_for_test(&agent).unwrap();
        daemon.judge_once().await;
        daemon.judge_once().await;
        assert!(record(&daemon, &agent).judged.is_none());
        assert_eq!(
            clearings(&mut events),
            [(agent.clone(), UNREADABLE.to_owned())]
        );
        daemon.put_terminal_for_test(&agent, session);
        stop(&daemon, &agent).await;
    }

    /// A key file anyone else can read is refused, as is a relative path
    /// or an address that is neither https nor this machine; the judge
    /// says why and sends nothing.
    #[tokio::test]
    async fn an_unsafe_key_or_address_is_refused() {
        let dir = TempDir::new().unwrap();
        let (url, fake) = server([0.99, 0.0, 0.0, 0.0]);
        let daemon = open(&dir);
        let agent = showing(&daemon, &dir, "kept", DIALOG).await;
        #[cfg(unix)]
        for mode in [0o640, 0o604, 0o644] {
            let key = write_key(&dir, mode);
            std::fs::write(
                dir.path().join(agentdocker_core::config::FILE_NAME),
                format!(
                    "[judge]\njudgments = [\"screens\"]\nkey_file = {:?}\nurl = {url:?}\n",
                    key.display().to_string()
                ),
            )
            .unwrap();
            daemon.judge_once().await;
            let JudgeStatus::Unusable { reason } = daemon.judge_status() else {
                panic!("a key readable by others is refused ({mode:o})");
            };
            assert!(reason.contains("0600"), "{reason}");
            assert!(!reason.contains(KEY));
        }
        for (key_file, address) in [
            ("typesafe.key".to_owned(), url.clone()),
            (
                write_key(&dir, 0o600).display().to_string(),
                "http://api.typesafe.ai/v1/systemone".to_owned(),
            ),
        ] {
            std::fs::write(
                dir.path().join(agentdocker_core::config::FILE_NAME),
                format!(
                    "[judge]\njudgments = [\"screens\"]\nkey_file = {key_file:?}\nurl = {address:?}\n"
                ),
            )
            .unwrap();
            daemon.judge_once().await;
            assert!(
                matches!(daemon.judge_status(), JudgeStatus::Unusable { .. }),
                "{key_file} {address}"
            );
        }
        assert_eq!(calls(&fake), 0, "nothing was sent");
        assert_eq!(lock(&daemon.judge).reads, 0, "no screen was read");
        stop(&daemon, &agent).await;
    }

    /// A pane is read only when tmux named it to the agent itself, with
    /// the server it is on.
    #[test]
    fn only_a_pane_tmux_named_with_its_server_is_read() {
        let mut record = AgentRecord::new(AgentSpec::default(), false, Utc::now());
        assert_eq!(tmux_pane(&record), None);
        let session =
            |kind: &str, socket: Option<&str>, evidence| agentdocker_core::multiplexer::Session {
                kind: kind.into(),
                session: Some("0".into()),
                pane: Some("%3".into()),
                socket: socket.map(str::to_owned),
                evidence,
            };
        let server = "/private/tmp/tmux-501/default";
        let socket = Some(server);
        record.session = Some(session("tmux", socket, Evidence::Environment));
        assert_eq!(
            tmux_pane(&record),
            Some((PathBuf::from(server), "%3".to_owned()))
        );
        record.session = Some(session("tmux", None, Evidence::Environment));
        assert_eq!(tmux_pane(&record), None, "a pane id alone is any server's");
        record.session = Some(session("tmux", Some("default"), Evidence::Environment));
        assert_eq!(tmux_pane(&record), None, "a server is an absolute socket");
        record.session = Some(session("tmux", socket, Evidence::Ancestry));
        assert_eq!(tmux_pane(&record), None, "ancestry cannot name a pane");
        record.session = Some(session("herdr", socket, Evidence::Environment));
        assert_eq!(
            tmux_pane(&record),
            None,
            "a herdr pane is found by its session, not as tmux's"
        );
    }

    /// The agent must be the pane's process or descend from it.
    #[test]
    fn an_agent_belongs_to_a_pane_only_by_descent() {
        let parents: HashMap<u32, u32> =
            [(500, 400), (400, 300), (300, 1), (600, 1), (1, 0)].into();
        assert!(descends(&parents, 500, 500), "the pane's own process");
        assert!(descends(&parents, 500, 300), "a grandchild");
        assert!(!descends(&parents, 600, 300), "a stranger");
        assert!(!descends(&parents, 300, 500), "an ancestor is not a child");
        assert!(
            !descends(&parents, 700, 700 - 1),
            "a process not in the table"
        );
        let cycle: HashMap<u32, u32> = [(10, 11), (11, 10)].into();
        assert!(!descends(&cycle, 10, 99), "a loop ends");
    }

    /// A window as large as a client can ask for is drawn at a bounded
    /// size: the emulator never allocates billions of cells.
    #[tokio::test]
    async fn an_oversized_window_is_drawn_at_a_bounded_size() {
        let dir = TempDir::new().unwrap();
        let daemon = open(&dir);
        let agent = showing(&daemon, &dir, "huge", "Do you want to proceed?\\n").await;
        let session = daemon.session(&agent).unwrap();
        session.resize(u16::MAX, u16::MAX).unwrap();
        let (bytes, size) = session.screen();
        assert_eq!(size, (supervisor::SCREEN_COLS, supervisor::SCREEN_ROWS));
        let started = Instant::now();
        let drawn = judgment::screen_tail(&draw(&bytes, (u16::MAX, u16::MAX)));
        assert!(
            drawn
                .iter()
                .any(|line| line.contains("Do you want to proceed?"))
        );
        assert!(started.elapsed() < StdDuration::from_secs(2));
        session.resize(0, 0).unwrap();
        assert_eq!(
            session.screen().1,
            (supervisor::SCREEN_COLS, supervisor::SCREEN_ROWS),
            "a zero size is not a size"
        );
        stop(&daemon, &agent).await;
    }

    /// A managed agent's screen is what a terminal would show, escapes
    /// drawn, not the bytes it printed.
    #[test]
    fn a_terminal_is_drawn_as_the_agent_drew_it() {
        let printed = b"old line\r\n\x1b[2J\x1b[H\x1b[1mDo you want to proceed?\x1b[0m\r\n\x1b[32m> 1. Yes\x1b[0m\r\n";
        let screen = judgment::screen_tail(&draw(printed, (80, 24)));
        assert_eq!(screen, ["Do you want to proceed?", "> 1. Yes"]);
        assert_eq!(digest(&screen).len(), 16);
        assert_ne!(digest(&screen), digest(&screen[..1]));
    }
}
