//! The Antigravity CLI's hooks, put onto the adapter Claude Code's run on.
//!
//! The CLI runs a command at its session's start, before each call to the
//! model, before and after each tool, and when a turn ends. Each event is
//! translated into the shape the shared engine reads
//! ([`super::claude_code`]), the engine does what it does for any session
//! (registers it, tells it what waits, observes a read, leases an edit,
//! gives the turn's leases back), and its answer is translated into what
//! this CLI takes. Printing is delivery here, as it is for Claude Code.
//!
//! What differs from Claude Code, and why each translation is what it is:
//!
//! - There is no prompt event. The first call to the model in a turn
//!   (`PreInvocation` with `invocationNum` 0) is the prompt; the later
//!   ones come between tools, and are where a message that arrived
//!   mid-turn is told.
//! - The CLI's own `PostToolUse` takes no context back, so it must not
//!   read the queue: it only observes what the tool edited
//!   ([`Step::Observe`]).
//! - Its tools are not one fixed set: which ones a session has goes by
//!   its agent and its mode, and their names and arguments differ
//!   (`edit_file` with `Path`, `replace_file_content` with `TargetFile`,
//!   …). So a call is read by what its name says it does and by every
//!   argument that names a file, not by a list of tools.
//! - A tool is passed by answering nothing at all. An empty object is
//!   read as a refusal, and `allow` would approve the tool over the
//!   CLI's own permission rules, so neither is ever sent.
//! - A turn's end says how it ended. Only a turn the model finished is
//!   handed waiting messages; one the person cancelled, one that failed
//!   or one that hit a limit gives its leases back and is left alone.
//! - There is no event for a session ending. Its process going is that,
//!   which the daemon's liveness check finds.
//! - A process holds one conversation at a time and can leave it for
//!   another (`/clear`, a switch) with nothing saying the first ended. So
//!   the session is the process: its record is made at the first
//!   conversation and stays the record of whichever conversation the
//!   process is in ([`session_of`]), with its name, its roles, its queue
//!   and the MCP server that speaks for it.
//! - The hooks file is read by every Antigravity surface on the machine,
//!   not by the CLI alone. The adapter answers only where the process
//!   it runs under is a session of this runtime as discovery knows one;
//!   under anything else it does nothing.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};

use super::{BackgroundTask, HookInput};

/// The runtime name an Antigravity CLI session registers with.
pub const RUNTIME: &str = "antigravity";

/// Seconds the CLI gives each of our hooks before it gives up on it. The
/// adapter bounds itself to one; this is room for a slow machine, since a
/// pre-tool hook that times out is not one that passed.
const HOOK_TIMEOUT_SECONDS: u64 = 10;

/// AgentDocker's entry in the CLI's hooks file, where every hook is a
/// named one: each event the adapter answers, running `command`. A tool
/// event's entries are groups under a matcher; the others are the
/// handlers themselves.
pub fn named_hook(command: &str) -> Value {
    let mut hook = serde_json::Map::new();
    for (event, matcher) in agentdocker_core::runtime::ANTIGRAVITY_HOOKS {
        // The turn's end is where a standby waits: room for its bound. Its
        // hook answers in a second when the session is not armed.
        let timeout = agentdocker_core::runtime::hook_timeout_floor(RUNTIME, event)
            .unwrap_or(HOOK_TIMEOUT_SECONDS);
        let handler = json!({
            "type": "command",
            "command": command,
            "timeout": timeout,
        });
        let entries = match matcher {
            Some(matcher) => json!([{ "matcher": matcher, "hooks": [handler] }]),
            None => json!([handler]),
        };
        hook.insert((*event).to_owned(), entries);
    }
    Value::Object(hook)
}

/// Put AgentDocker's named hook into a hooks document, leaving every
/// other named hook as it is. Returns how many of its events were added
/// or put right; none when the entry already runs the adapter for every
/// event, in which case the document is not touched (a rewrite would
/// re-sort and re-indent the person's file). An entry the person
/// switched off stays off, and is judged without its switch: off and
/// complete is their choice, with nothing to add.
pub fn merge(document: &mut Value, command: &str) -> anyhow::Result<usize> {
    use agentdocker_core::runtime::ANTIGRAVITY_HOOK_NAME;
    use anyhow::Context;
    let hooks = document
        .as_object()
        .context("the hooks file must be a JSON object")?;
    let existing = hooks.get(ANTIGRAVITY_HOOK_NAME);
    if let Some(existing) = existing {
        anyhow::ensure!(
            existing.is_object(),
            "the reserved `{ANTIGRAVITY_HOOK_NAME}` entry is not a hook; left unchanged"
        );
    }
    let switch = existing.and_then(|hook| hook.get("enabled")).cloned();
    let mut judged = document.clone();
    if let Some(entry) = judged
        .get_mut(ANTIGRAVITY_HOOK_NAME)
        .and_then(Value::as_object_mut)
    {
        entry.remove("enabled");
    }
    if agentdocker_host::runtimes::hooks_run(RUNTIME, &judged, "agentdocker") {
        return Ok(0);
    }
    let common = agentdocker_host::runtimes::hooks_document(RUNTIME, judged);
    let missing =
        agentdocker_host::runtimes::missing_hook_events(&common, "agentdocker", RUNTIME).len();
    let mut ours = named_hook(command);
    if let Some(switch) = switch {
        ours["enabled"] = switch;
    }
    document
        .as_object_mut()
        .expect("checked above")
        .insert(ANTIGRAVITY_HOOK_NAME.to_owned(), ours);
    // An entry too malformed to name what it lacks is put right whole.
    Ok(missing.max(1))
}

/// Take AgentDocker's named hook out of a hooks document: true when
/// there was one that runs the adapter. An entry under the name that
/// runs nothing of AgentDocker's is not its own, and stays.
pub fn remove(document: &mut Value) -> bool {
    use agentdocker_core::runtime::ANTIGRAVITY_HOOK_NAME;
    fn runs_adapter(value: &Value) -> bool {
        match value {
            Value::String(command) => agentdocker_host::runtimes::hook_command_matches_for(
                command,
                "agentdocker",
                RUNTIME,
            ),
            Value::Array(items) => items.iter().any(runs_adapter),
            Value::Object(fields) => fields.values().any(runs_adapter),
            _ => false,
        }
    }
    let Some(hooks) = document.as_object_mut() else {
        return false;
    };
    if !hooks.get(ANTIGRAVITY_HOOK_NAME).is_some_and(runs_adapter) {
        return false;
    }
    hooks.remove(ANTIGRAVITY_HOOK_NAME).is_some()
}

/// The session a process of this runtime is, whatever conversation it is
/// in now: the one its live record was registered under, if it has one.
/// `agents` is every agent the daemon knows; `pid` and `born` are the
/// process the hook runs under. `None` where the process has no live
/// record of this runtime yet, and the conversation in hand starts one.
pub fn session_of(
    agents: &[agentdocker_core::AgentRecord],
    pid: u32,
    born: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    record_of(agents, pid, born).and_then(|agent| agent.spec.labels.get("session_id").cloned())
}

/// The live record of the CLI process `pid`, born at `born`, where it has
/// one that names its session.
pub fn record_of(
    agents: &[agentdocker_core::AgentRecord],
    pid: u32,
    born: chrono::DateTime<chrono::Utc>,
) -> Option<&agentdocker_core::AgentRecord> {
    agents.iter().find(|agent| {
        agent.status.is_live()
            && agent.spec.runtime == RUNTIME
            && agent.pid == Some(pid)
            && agent.process_started_at == Some(born)
            && agent.spec.labels.contains_key("session_id")
    })
}

/// The timeout of AgentDocker's turn-end hook as installed beneath `home`,
/// in seconds: what a standby's bound must stay under, since the CLI kills
/// a hook at its timeout and loses its answer.
pub fn installed_stop_timeout(home: &Path) -> Option<u64> {
    stop_timeout_in(&home.join(".gemini").join("config"))
}

/// The report a session's record needs when the CLI's event names a
/// conversation other than the one the record knows (after a `/clear`, or
/// a switch to another conversation in the same process): what a relaunch
/// resumes. None when it is the one known, when the record knows none yet
/// (its session binding learns the first), or when the event names none.
pub fn moved_conversation(
    record: &agentdocker_core::AgentRecord,
    conversation: &str,
) -> Option<agentdocker_core::Request> {
    let known = record
        .conversation
        .as_deref()
        .or_else(|| record.spec.labels.get("session_id").map(String::as_str));
    (!conversation.is_empty() && known.is_some_and(|known| known != conversation)).then(|| {
        agentdocker_core::Request::ReportConversation {
            agent: record.id.to_string(),
            conversation: conversation.to_owned(),
        }
    })
}

/// The timeout of AgentDocker's turn-end hook in the hooks file of
/// `folder`, in seconds. The CLI runs a hook in the folder of the file
/// that names it (the machine's, or a trusted workspace's `.agents`), so
/// a hook reads its own room from its working directory.
pub fn stop_timeout_in(folder: &Path) -> Option<u64> {
    let raw = std::fs::read_to_string(folder.join("hooks.json")).ok()?;
    let document: Value = serde_json::from_str(&raw).ok()?;
    document
        .get(agentdocker_core::runtime::ANTIGRAVITY_HOOK_NAME)?
        .get("Stop")?
        .as_array()?
        .iter()
        .filter_map(|handler| handler.get("timeout").and_then(Value::as_u64))
        .min()
}

/// What a woken standby tells the session: the messages, worded for a
/// session that was idle, not for one at work on the person's task.
pub fn standby_wake(count: usize, messages: &str) -> String {
    format!(
        "AgentDocker: {count} message(s) arrived while you stood by. Read them and act on what they ask; use the original conversation's reply destination below:\n{messages}"
    )
}

/// What a session is told when one wait of its standby ran out and its
/// listening goes on: nothing to do, and how to say so in the fewest
/// words, since the answer is a call to its model.
pub fn standby_keep(left: chrono::Duration) -> String {
    format!(
        "AgentDocker: no message came while you stood by, and you are still standing by ({} left). There is nothing to do. Reply with the two words \"Standing by.\" and end your turn; do not call a tool or start any work.",
        agentdocker_core::agent::clock_span(left)
    )
}

/// The standby's clock where the person looks: the title of the session's
/// terminal tab, which says how long the session still listens and, once
/// it does not, that it stopped and when. The title is the one place a
/// hook can write that the CLI's own screen does not repaint, and what
/// the model last said on that screen ("standing by") stays there long
/// after it is untrue. Best effort: a session with no terminal of its own
/// has no title, and nothing here ever fails a hook.
pub struct TitleClock {
    listening: chrono::DateTime<chrono::Utc>,
    shown: Option<String>,
}

impl TitleClock {
    pub fn new(listening: chrono::DateTime<chrono::Utc>) -> Self {
        let mut clock = Self {
            listening,
            shown: None,
        };
        clock.tick();
        clock
    }

    /// Show how long is left, when the words for it have changed.
    pub fn tick(&mut self) {
        let left = self.listening - chrono::Utc::now();
        self.show(format!(
            "standing by · {} left",
            agentdocker_core::agent::clock_span(left)
        ));
    }

    /// The listening goes on to `until`: what the daemon answered when a
    /// wait ran out, which is later than this clock began with when the
    /// standby was armed again while it waited.
    pub fn listen_until(&mut self, until: chrono::DateTime<chrono::Utc>) {
        self.listening = until;
        self.tick();
    }

    /// The standby is over and nothing wakes the session now.
    pub fn ended(&mut self) {
        self.show(ended_words());
    }

    /// The session is at work again: the title is its own.
    pub fn clear(&mut self) {
        self.shown = None;
        title("");
    }

    fn show(&mut self, words: String) {
        if self.shown.as_deref() != Some(words.as_str()) {
            title(&format!("AgentDocker: {words}"));
            self.shown = Some(words);
        }
    }
}

/// What the title says of a session that no longer listens, with when it
/// stopped, by the clock on the wall.
fn ended_words() -> String {
    format!(
        "standby ended {} · not listening",
        chrono::Local::now().format("%H:%M")
    )
}

/// Say in the terminal tab's title that the session no longer listens:
/// for a turn of an armed session that ends with no standby after it,
/// where no [`TitleClock`] runs and the last one's words would stay.
pub fn standby_stopped_title() {
    title(&format!("AgentDocker: {}", ended_words()));
}

/// Set the title of the terminal this process is in, by the escape every
/// terminal takes for it, written to the terminal itself: the hook's own
/// output is the CLI's to read.
fn title(text: &str) {
    #[cfg(all(unix, not(test)))]
    {
        use std::io::Write;
        if let Ok(mut terminal) = std::fs::OpenOptions::new().write(true).open("/dev/tty") {
            let _ = write!(terminal, "\x1b]2;{text}\x07");
        }
    }
    #[cfg(not(all(unix, not(test))))]
    let _ = text;
}

/// What an event asks of the adapter.
#[derive(Debug)]
pub enum Step {
    /// Run the shared engine on this, and answer with what it says.
    Engine(HookInput),
    /// A tool finished: observe what it edited, and nothing else. The
    /// CLI's after-tool answer carries no context, so the queue is left
    /// for an event that can deliver it.
    Observe(HookInput),
    /// Non-file tool before/after, or a failed/read-only after-tool event:
    /// answer plainly and report lifecycle activity (`F1`: sets `tool` on
    /// `PreToolUse` and clears `tool` on `PostToolUse`).
    Activity(HookInput),
}

/// One event as the Antigravity CLI writes it to a hook's stdin: protojson,
/// so camelCase. Only what the adapter reads.
#[derive(Deserialize, Debug, Default, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    /// The conversation, which is the session: one per CLI process at a
    /// time, the same across its turns.
    #[serde(default)]
    pub conversation_id: String,
    /// The agent's working directory.
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    pub hook_event_name: String,
    /// The model the conversation runs on, as the CLI names it.
    #[serde(default)]
    pub model_name: Option<String>,
    /// What the person last typed: the prompt, at a turn's first call.
    #[serde(default)]
    pub last_user_input: Option<String>,
    #[serde(default)]
    pub tool_call: Option<ToolCall>,
    /// After a tool: why it failed, where it did.
    #[serde(default)]
    pub error: Option<String>,
    /// Which call to the model this is within its turn, from 0.
    #[serde(default)]
    pub invocation_num: Option<u64>,
    /// How many steps the conversation had when this turn's call began.
    #[serde(default)]
    pub initial_num_steps: Option<u64>,
    /// How many times this turn's end has already been put off by a
    /// hook's `continue`, from 0.
    #[serde(default)]
    pub execution_num: Option<u64>,
    /// Why the turn ended (`NO_TOOL_CALL`, `USER_CANCELED`, `ERROR`, …).
    #[serde(default)]
    pub termination_reason: Option<String>,
    #[serde(default)]
    pub continuation_active: bool,
    /// At a turn's end: false while something the session started still
    /// runs in the background.
    #[serde(default)]
    pub fully_idle: Option<bool>,
    /// The conversation's own record of its steps, the turn's prompt among
    /// them (`transcript_full.jsonl`).
    #[serde(default)]
    pub transcript_path: Option<PathBuf>,
}

/// How much of the end of a file the standby reads: the history's newest
/// lines, the transcript's last steps.
const TAIL_BYTES: u64 = 256 * 1024;

/// The end of `path`, at most [`TAIL_BYTES`], from the start of a line.
fn tail(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let from = length.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut bytes = Vec::new();
    file.take(TAIL_BYTES).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Some(if from > 0 {
        text.split_once('\n')
            .map_or(String::new(), |(_, rest)| rest.to_owned())
    } else {
        text
    })
}

/// The CLI's history of what the person typed, a line a prompt, written
/// as it is entered, a line typed while a turn runs included: `{display,
/// timestamp (ms), workspace, conversationId}`. Beside its settings.
pub fn history_path(home: &Path) -> PathBuf {
    home.join(".gemini")
        .join("antigravity-cli")
        .join("history.jsonl")
}

/// When the turn's prompt came, in milliseconds: the last step the person
/// gave the conversation (`USER_INPUT`) in its transcript, which the CLI
/// dates to the second. `None` when the transcript cannot be read.
pub fn turn_began(transcript: &Path) -> Option<i64> {
    let step = last_line(transcript, |step| {
        step.get("type").and_then(Value::as_str) == Some("USER_INPUT")
    })?;
    let at = step.get("created_at")?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.timestamp_millis())
}

/// How far back from its end a transcript is read for the turn's prompt.
const TRANSCRIPT_BACK: u64 = 64 * 1024 * 1024;

/// The last line of `path` that is JSON `wanted` takes, read backward
/// from the end a chunk at a time: the full transcript keeps every step
/// whole, so one large tool output can put the turn's prompt far from the
/// end. At most [`TRANSCRIPT_BACK`] is read.
fn last_line(path: &Path, wanted: impl Fn(&Value) -> bool) -> Option<Value> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let mut end = length;
    // The start of the line the last chunk began inside, read already.
    let mut pending: Vec<u8> = Vec::new();
    while end > 0 && length - end < TRANSCRIPT_BACK {
        let start = end.saturating_sub(TAIL_BYTES);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut chunk = vec![0; usize::try_from(end - start).ok()?];
        file.read_exact(&mut chunk).ok()?;
        chunk.extend_from_slice(&pending);
        // Before the first newline is the end of an earlier line, unless
        // the chunk is the file's start.
        let first = if start == 0 {
            0
        } else {
            match chunk.iter().position(|byte| *byte == b'\n') {
                Some(at) => at + 1,
                None => {
                    pending = chunk;
                    end = start;
                    continue;
                }
            }
        };
        let found = String::from_utf8_lossy(&chunk[first..])
            .lines()
            .rev()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|value| wanted(value));
        if found.is_some() {
            return found;
        }
        pending = chunk[..first].to_vec();
        end = start;
    }
    None
}

/// Whether the history holds a line of `conversation` entered after
/// `after` (milliseconds): a line the person typed that waits for the
/// session. Never the text: only whose it is and when. A history that
/// cannot be read says nothing was typed.
pub fn typed_after(history: &Path, conversation: &str, after: i64) -> bool {
    let Some(text) = tail(history) else {
        return false;
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .any(|entry| {
            entry.get("conversationId").and_then(Value::as_str) == Some(conversation)
                && entry
                    .get("timestamp")
                    .and_then(Value::as_i64)
                    .is_some_and(|at| at > after)
                && !entry
                    .get("display")
                    .and_then(Value::as_str)
                    .is_some_and(agentdocker_core::pty_channel::is_wake_prompt)
        })
}

#[derive(Deserialize, Debug, Default, Clone, PartialEq)]
pub struct ToolCall {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub args: Value,
}

/// What a tool call does to a file it names, as far as its name says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Touch {
    Read,
    Write,
}

impl ToolCall {
    /// Every file the call names: each argument whose name says it holds
    /// a path (`Path`, `AbsolutePath`, `TargetFile`, `SourcePath`, …, or
    /// a list of them under a plural), absolute, a relative one against
    /// the agent's working directory. Both ends of a move are among them.
    fn paths(&self, cwd: Option<&Path>) -> Vec<PathBuf> {
        let names_a_path = |key: &str| {
            let key = key.to_ascii_lowercase();
            ["path", "file", "paths", "files"]
                .iter()
                .any(|end| key.ends_with(end))
        };
        let mut paths: Vec<PathBuf> = Vec::new();
        let mut take = |raw: &str| {
            if raw.is_empty() {
                return;
            }
            let path = PathBuf::from(raw);
            let path = match cwd {
                Some(cwd) if path.is_relative() => cwd.join(path),
                _ => path,
            };
            if !paths.contains(&path) {
                paths.push(path);
            }
        };
        for (key, value) in self.args.as_object().into_iter().flatten() {
            if !names_a_path(key) {
                continue;
            }
            match value {
                Value::String(raw) => take(raw),
                Value::Array(items) => items.iter().filter_map(Value::as_str).for_each(&mut take),
                _ => {}
            }
        }
        paths
    }

    /// The files a patch names, for a tool that takes one: whichever
    /// argument holds the patch, read as the engine reads any patch.
    fn patched(&self, cwd: Option<&Path>) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = Vec::new();
        for text in self
            .args
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(_, v)| v.as_str())
        {
            for path in super::patch_paths(&Value::String(text.to_owned()), cwd) {
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }
        paths
    }

    /// Whether the call reads or writes the files it names. The CLI's
    /// tools differ by agent and by mode, so this goes by the name's
    /// verb: a tool that names a file and says neither is left alone.
    fn touch(&self) -> Option<Touch> {
        let name = self.name.to_ascii_lowercase();
        // A verb is a word of the name, at its start: `sed_file` and not
        // `used`, `view_file` and not `review` or `preview`.
        let says = |verbs: &[&str]| {
            name.split('_')
                .any(|word| verbs.iter().any(|verb| word.starts_with(verb)))
        };
        if says(&[
            "write",
            "overwrite",
            "edit",
            "replace",
            "create",
            "delete",
            "remove",
            "rename",
            "move",
            "copy",
            "save",
            "patch",
            "sed",
        ]) {
            Some(Touch::Write)
        } else if says(&["read", "view"]) {
            Some(Touch::Read)
        } else {
            None
        }
    }

    /// The call as the engine reads one: a read of one file (`Read`), or
    /// an edit of every file it writes (`Edit`, with all of them in
    /// [`HookInput::paths`]). `None` for a call that touches no file.
    fn as_claude(&self, cwd: Option<&Path>) -> Option<(&'static str, Value, Vec<PathBuf>)> {
        let mut paths = self.paths(cwd);
        let touch = self.touch()?;
        if touch == Touch::Write {
            for path in self.patched(cwd) {
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }
        let first = paths.first()?.to_string_lossy().into_owned();
        Some(match touch {
            Touch::Read => ("Read", json!({ "file_path": first }), Vec::new()),
            Touch::Write => ("Edit", json!({ "file_path": first }), paths),
        })
    }
}

impl Event {
    /// What the event asks of the adapter, or `None` for one it has
    /// nothing to do with (a tool that touches no file, an event it does
    /// not install).
    pub fn step(&self) -> Option<Step> {
        let base = || HookInput {
            session_id: self.conversation_id.clone(),
            orientation_session: Some(self.conversation_id.clone()),
            cwd: self.cwd.clone(),
            runtime: Some(RUNTIME),
            ..HookInput::default()
        };
        let tool = |event: &str| {
            let (name, input, paths) = self
                .tool_call
                .as_ref()
                .and_then(|call| call.as_claude(self.cwd.as_deref()))?;
            Some(HookInput {
                hook_event_name: event.into(),
                tool_name: Some(name.into()),
                tool_input: Some(input),
                paths,
                ..base()
            })
        };
        Some(match self.hook_event_name.as_str() {
            "SessionStart" => Step::Engine(HookInput {
                hook_event_name: "SessionStart".into(),
                ..base()
            }),
            // A turn's first call to the model is the person's prompt.
            "PreInvocation" if self.invocation_num.unwrap_or(0) == 0 => Step::Engine(HookInput {
                hook_event_name: "UserPromptSubmit".into(),
                prompt: self.last_user_input.clone(),
                ..base()
            }),
            // A later one is between tools: where a message that arrived
            // while the session worked is told.
            "PreInvocation" => Step::Engine(HookInput {
                hook_event_name: "PostToolUse".into(),
                ..base()
            }),
            "PreToolUse" => match tool("PreToolUse") {
                Some(input) => Step::Engine(input),
                None => Step::Activity(HookInput {
                    hook_event_name: "PreToolUse".into(),
                    ..base()
                }),
            },
            "PostToolUse" => {
                // A tool that failed wrote nothing to have seen, and a read
                // was observed before it ran; both still report completion so
                // `InToolCall` clears (`F1`).
                let activity_only = || {
                    Step::Activity(HookInput {
                        hook_event_name: "PostToolUse".into(),
                        ..base()
                    })
                };
                if self.error.as_deref().is_some_and(|error| !error.is_empty()) {
                    return Some(activity_only());
                }
                let Some(observed) = tool("PostToolUse") else {
                    return Some(activity_only());
                };
                if observed.paths.is_empty() {
                    return Some(activity_only());
                }
                Step::Observe(observed)
            }
            "Stop" => Step::Engine(HookInput {
                hook_event_name: "Stop".into(),
                // Already put off once in this turn: not again. The count
                // starts over with each prompt. The CLI's own
                // `continuationActive` is read as well, but it has been
                // seen to stay false across continuations.
                stop_hook_active: self.execution_num.unwrap_or(0) > 0 || self.continuation_active,
                // A cancel, an error or a limit: the turn's leases go
                // back, and nothing is taken as the provider recovering
                // or as a moment to hand over messages.
                unfinished: !self.wakes(),
                // Something it started still runs: it is still at work.
                background_tasks: (self.fully_idle == Some(false)).then(|| {
                    vec![BackgroundTask {
                        status: "running".into(),
                    }]
                }),
                ..base()
            }),
            _ => return None,
        })
    }

    /// Whether this turn's end may be handed waiting messages: only one
    /// the model finished by itself. A cancel, an error or a limit is the
    /// person's or the provider's word, and is not answered with more
    /// work.
    pub fn wakes(&self) -> bool {
        matches!(
            self.termination_reason.as_deref(),
            None | Some("NO_TOOL_CALL" | "TERMINAL_STEP_TYPE")
        )
    }

    /// Active tool name on `PreToolUse` (`F1`); `None` on every other event.
    pub fn active_tool(&self) -> Option<String> {
        if self.hook_event_name != "PreToolUse" {
            return None;
        }
        self.tool_call
            .as_ref()
            .and_then(|call| agentdocker_core::wait::settled_tool_name(&call.name))
    }

    /// Turn-end classification for `SessionStart` and `Stop` (`F1`).
    pub fn turn_end(&self) -> Option<agentdocker_core::TurnEndKind> {
        use agentdocker_core::TurnEndKind;
        match self.hook_event_name.as_str() {
            "SessionStart" => Some(TurnEndKind::SessionReady),
            "Stop" if self.fully_idle == Some(false) => Some(TurnEndKind::BackgroundWork),
            "Stop" if self.termination_reason.as_deref() == Some("USER_CANCELED") => {
                Some(TurnEndKind::UserCanceled)
            }
            "Stop" if self.wakes() || self.termination_reason.as_deref() == Some("COMPLETED") => {
                Some(TurnEndKind::Completed)
            }
            "Stop" => Some(TurnEndKind::StoppedOrError),
            _ => None,
        }
    }

    /// The model this turn runs on and a name for the turn, at the turn's
    /// first call to the model: what the daemon records as the model of
    /// the session's run.
    pub fn reported_model(&self) -> Option<(String, String)> {
        if self.hook_event_name != "PreInvocation" || self.invocation_num.unwrap_or(0) != 0 {
            return None;
        }
        let model = self.model_name.clone().filter(|model| !model.is_empty())?;
        // The conversation's length when the turn began: one per turn,
        // and growing, which is all a turn's name has to be.
        let turn = format!("step-{}", self.initial_num_steps?);
        Some((model, turn))
    }

    /// What the CLI is answered with, from the engine's answer in Claude
    /// Code's shape. `None` is no output at all, which is how a tool is
    /// passed; every other event with nothing to say gets an empty
    /// object.
    pub fn answer(&self, engine: Option<&Value>) -> Option<Value> {
        let context = engine
            .and_then(|out| out.pointer("/hookSpecificOutput/additionalContext"))
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty());
        let user_message = engine
            .and_then(|out| out.get("systemMessage"))
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty());
        match self.hook_event_name.as_str() {
            "PreToolUse" => {
                let denied = engine
                    .and_then(|out| out.pointer("/hookSpecificOutput/permissionDecision"))
                    .and_then(Value::as_str)
                    == Some("deny");
                denied.then(|| {
                    let reason = engine
                        .and_then(|out| out.pointer("/hookSpecificOutput/permissionDecisionReason"))
                        .and_then(Value::as_str)
                        .unwrap_or("AgentDocker: another agent holds a lease on this file.");
                    json!({ "decision": "deny", "reason": reason })
                })
            }
            "Stop" => Some(
                match engine
                    .filter(|out| out.get("decision").and_then(Value::as_str) == Some("block"))
                {
                    Some(block) => json!({
                        "decision": "continue",
                        "reason": block.get("reason").and_then(Value::as_str).unwrap_or_default(),
                    }),
                    None => json!({}),
                },
            ),
            "SessionStart" | "PreInvocation" => {
                let mut steps = Vec::new();
                if let Some(text) = context {
                    steps.push(json!({ "systemMessage": { "systemMessage": text } }));
                }
                if let Some(markdown) = user_message {
                    // Antigravity's terminal UI does not render `systemMessage`
                    // or `metadata.user_markdown` directly to the person (only
                    // its web UI renders `user_markdown`, while `errorMessage`
                    // marks turns errored in `-p` mode). Ask the model to tell
                    // the person once in those exact words, and keep
                    // `metadata.user_markdown` for UI surfaces that render it.
                    let relay = if context == Some(markdown) {
                        String::new()
                    } else {
                        format!(
                            "AgentDocker: Tell the person once in your reply, in these exact words: {markdown}"
                        )
                    };
                    steps.push(json!({
                        "systemMessage": {
                            "systemMessage": relay,
                            "metadata": { "user_markdown": markdown },
                        }
                    }));
                }
                Some(if steps.is_empty() {
                    json!({})
                } else {
                    json!({ "injectSteps": steps })
                })
            }
            // Its after-tool answer is an empty object, always.
            _ => Some(json!({})),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session's record learns the conversation it moved to, from the
    /// one it knew: not the one it knows, nor one before its binding.
    #[test]
    fn a_moved_conversation_is_reported_from_the_one_known() {
        let mut record = agentdocker_core::AgentRecord::new(
            agentdocker_core::AgentSpec {
                name: "card-1".into(),
                runtime: RUNTIME.into(),
                ..Default::default()
            },
            true,
            chrono::Utc::now(),
        );
        assert!(
            moved_conversation(&record, "first").is_none(),
            "before its binding"
        );
        record
            .spec
            .labels
            .insert("session_id".into(), "first".into());
        assert!(moved_conversation(&record, "first").is_none());
        assert!(moved_conversation(&record, "").is_none());
        let Some(agentdocker_core::Request::ReportConversation {
            agent,
            conversation,
        }) = moved_conversation(&record, "second")
        else {
            panic!("not reported")
        };
        assert_eq!(
            (agent, conversation.as_str()),
            (record.id.to_string(), "second")
        );
        record.conversation = Some("second".into());
        assert!(moved_conversation(&record, "second").is_none());
        assert!(
            moved_conversation(&record, "first").is_some(),
            "back to the first"
        );
    }

    fn event(json: Value) -> Event {
        serde_json::from_value(json).unwrap()
    }

    /// The fields every event carries, as the CLI writes them.
    fn common(name: &str) -> Value {
        json!({
            "conversationId": "c0ffee00-0000-4000-8000-000000000001",
            "workspacePaths": ["/work/app"],
            "transcriptPath": "/home/agent/.gemini/antigravity-cli/brain/x/transcript.jsonl",
            "artifactDirectoryPath": "/home/agent/.gemini/antigravity-cli/brain/x",
            "modelName": "gemini-example-high",
            "lastUserInput": "Fix the failing test",
            "hookEventName": name,
            "cwd": "/work/app",
        })
    }

    fn with(name: &str, extra: Value) -> Event {
        let mut value = common(name);
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        event(value)
    }

    fn engine(event: &Event) -> HookInput {
        match event.step() {
            Some(Step::Engine(input)) => input,
            other => panic!("the engine's: {other:?}"),
        }
    }

    fn call(event: &str, name: &str, args: Value) -> Event {
        with(
            event,
            json!({"toolCall": {"id": "call_1", "name": name, "args": args}, "stepIdx": 3}),
        )
    }

    fn paths(of: &[&str]) -> Vec<PathBuf> {
        of.iter().map(PathBuf::from).collect()
    }

    /// Each event becomes the engine's event for the same moment: the
    /// start; a turn's first call to the model as the prompt, with what
    /// the person typed; a later call as the between-tools delivery, with
    /// no tool; the turn's end. All of them under the conversation's id
    /// and the runtime's name.
    #[test]
    fn each_event_is_the_engines_event_for_the_same_moment() {
        let start = engine(&event(common("SessionStart")));
        assert_eq!(start.hook_event_name, "SessionStart");
        assert_eq!(start.session_id, "c0ffee00-0000-4000-8000-000000000001");
        assert_eq!(start.cwd.as_deref(), Some(Path::new("/work/app")));
        assert_eq!(start.runtime(), RUNTIME);

        let prompt = engine(&with(
            "PreInvocation",
            json!({"invocationNum": 0, "initialNumSteps": 4}),
        ));
        assert_eq!(prompt.hook_event_name, "UserPromptSubmit");
        assert_eq!(prompt.prompt.as_deref(), Some("Fix the failing test"));

        let between = engine(&with(
            "PreInvocation",
            json!({"invocationNum": 2, "initialNumSteps": 9}),
        ));
        assert_eq!(between.hook_event_name, "PostToolUse");
        assert!(super::super::edited_paths(&between).is_empty());
        assert_eq!((between.tool_name, between.prompt), (None, None));

        let stop = engine(&with(
            "Stop",
            json!({"executionNum": 0, "terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
        ));
        assert_eq!(stop.hook_event_name, "Stop");
        assert!(!stop.stop_hook_active && !stop.unfinished);
        assert!(stop.background_tasks.is_none());

        // An event the adapter does not install is none of its business.
        assert!(event(common("PostInvocation")).step().is_none());
    }

    /// A tool is read by what its name says it does and by every argument
    /// that names a file, whatever the tool is called in the session's
    /// mode: one that reads a file is the engine's read of it, one that
    /// writes is the engine's edit of every file it names, both ends of a
    /// move among them. A relative path is the agent's working
    /// directory's. A tool that touches no file is none of the adapter's
    /// business.
    #[test]
    fn a_file_tool_is_a_read_or_an_edit_of_every_file_it_names() {
        for (name, args) in [
            (
                "read_file",
                json!({"Path": "/work/app/a.rs", "StartLine": 1}),
            ),
            ("view_file", json!({"AbsolutePath": "/work/app/a.rs"})),
        ] {
            let read = engine(&call("PreToolUse", name, args));
            assert_eq!(read.hook_event_name, "PreToolUse", "{name}");
            assert_eq!(read.tool_name.as_deref(), Some("Read"), "{name}");
            assert_eq!(
                read.tool_input,
                Some(json!({"file_path": "/work/app/a.rs"}))
            );
            assert!(super::super::edited_paths(&read).is_empty(), "{name}");
        }
        for (name, args) in [
            (
                "edit_file",
                json!({"Path": "/work/app/a.rs", "Target": "x", "Replacement": "y"}),
            ),
            (
                "write_file",
                json!({"Path": "/work/app/a.rs", "Content": "x"}),
            ),
            (
                "write_to_file",
                json!({"TargetFile": "/work/app/a.rs", "CodeContent": "x"}),
            ),
            (
                "replace_file_content",
                json!({"TargetFile": "/work/app/a.rs"}),
            ),
            (
                "multi_replace_file_content",
                json!({"TargetFile": "/work/app/a.rs"}),
            ),
            (
                "sed_file",
                json!({"FilePath": "/work/app/a.rs", "Expression": "s/a/b/"}),
            ),
            ("notebook_edit", json!({"NotebookPath": "/work/app/a.rs"})),
            ("delete_file", json!({"Path": "/work/app/a.rs"})),
            ("create_file", json!({"file_path": "/work/app/a.rs"})),
        ] {
            let edit = engine(&call("PreToolUse", name, args));
            assert_eq!(edit.tool_name.as_deref(), Some("Edit"), "{name}");
            assert_eq!(
                super::super::edited_paths(&edit),
                paths(&["/work/app/a.rs"]),
                "{name}"
            );
        }
        // Both ends of a move, and each of several files.
        let moved = engine(&call(
            "PreToolUse",
            "rename_file",
            json!({"SourcePath": "/work/app/a.rs", "DestinationPath": "/work/app/b.rs"}),
        ));
        let mut both = super::super::edited_paths(&moved);
        both.sort();
        assert_eq!(both, paths(&["/work/app/a.rs", "/work/app/b.rs"]));
        let several = engine(&call(
            "PreToolUse",
            "delete_files",
            json!({"Paths": ["/work/app/a.rs", "/work/app/b.rs", "/work/app/a.rs"]}),
        ));
        assert_eq!(
            super::super::edited_paths(&several),
            paths(&["/work/app/a.rs", "/work/app/b.rs"])
        );
        // A patch names its files in its text.
        let patch = engine(&call(
            "PreToolUse",
            "apply_patch",
            json!({"Patch": "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-x\n+y\n*** Add File: /work/app/new.rs\n+z\n*** End Patch"}),
        ));
        assert_eq!(
            super::super::edited_paths(&patch),
            paths(&["/work/app/src/a.rs", "/work/app/new.rs"])
        );
        // A relative path is the working directory's.
        let relative = engine(&call(
            "PreToolUse",
            "edit_file",
            json!({"Path": "src/a.rs"}),
        ));
        assert_eq!(
            super::super::edited_paths(&relative),
            paths(&["/work/app/src/a.rs"])
        );
        let read = engine(&call(
            "PreToolUse",
            "read_file",
            json!({"Path": "src/a.rs"}),
        ));
        assert_eq!(
            read.tool_input,
            Some(json!({"file_path": "/work/app/src/a.rs"}))
        );

        for (name, args) in [
            ("run_command", json!({"CommandLine": "npm test"})),
            (
                "grep_search",
                json!({"SearchPath": "/work/app", "Query": "x"}),
            ),
            ("list_dir", json!({"DirectoryPath": "/work/app"})),
            (
                "call_mcp_tool",
                json!({"ServerName": "agentdocker", "ToolName": "send_message"}),
            ),
            ("edit_file", json!({"Path": ""})),
            ("edit_file", json!({"Target": "/work/app/a.rs"})),
            ("edit_file", json!({})),
        ] {
            assert!(
                matches!(
                    call("PreToolUse", name, args.clone()).step(),
                    Some(Step::Activity(_))
                ),
                "{name}"
            );
            assert!(
                matches!(
                    call("PostToolUse", name, args).step(),
                    Some(Step::Activity(_))
                ),
                "{name}"
            );
        }
    }

    /// After a tool, an edit is observed and nothing else is done: the
    /// CLI's after-tool answer carries no context. A read was observed
    /// before it ran, and is not again.
    #[test]
    fn an_edit_is_observed_after_it_and_a_read_is_not() {
        let after = call(
            "PostToolUse",
            "edit_file",
            json!({"Path": "/work/app/a.rs"}),
        );
        let Some(Step::Observe(observed)) = after.step() else {
            panic!("observed")
        };
        assert_eq!(
            super::super::edited_paths(&observed),
            paths(&["/work/app/a.rs"])
        );
        assert_eq!(after.answer(None), Some(json!({})));
        let read = call(
            "PostToolUse",
            "read_file",
            json!({"Path": "/work/app/a.rs"}),
        );
        assert!(matches!(read.step(), Some(Step::Activity(_))));
        assert_eq!(read.answer(None), Some(json!({})));
        // An edit that failed wrote nothing to have seen.
        let mut failed = after.clone();
        failed.error = Some("exit status 1".into());
        assert!(matches!(failed.step(), Some(Step::Activity(_))));
        assert_eq!(failed.answer(None), Some(json!({})));
        failed.error = Some(String::new());
        assert!(matches!(failed.step(), Some(Step::Observe(_))));
    }

    /// A verb is a word of a tool's name, at the word's start: a tool
    /// whose name merely contains one is not taken to read or write.
    #[test]
    fn a_tools_verb_is_a_word_of_its_name() {
        let touches = |name: &str| {
            call("PreToolUse", name, json!({"Path": "/work/app/a.rs"}))
                .step()
                .and_then(|step| match step {
                    Step::Engine(input) | Step::Observe(input) => input.tool_name,
                    Step::Activity(_) => None,
                })
        };
        for name in [
            "write_file",
            "edit_file",
            "notebook_edit",
            "multi_replace_file_content",
            "create_file",
            "delete_file",
            "remove_file",
            "rename_file",
            "move_file",
            "copy_file",
            "save_file",
            "apply_patch",
            "sed_file",
            "write_to_file",
        ] {
            assert_eq!(touches(name).as_deref(), Some("Edit"), "{name}");
        }
        for name in [
            "read_file",
            "view_file",
            "read_notebook",
            "view_file_outline",
        ] {
            assert_eq!(touches(name).as_deref(), Some("Read"), "{name}");
        }
        for name in [
            "list_used_files",
            "review_file",
            "preview_file",
            "thread_file",
            "dispatch_file",
            "unseded_file",
            "proofread_file",
            "underwrite_file",
            "run_command",
        ] {
            assert_eq!(touches(name), None, "{name}");
        }
    }

    /// The session is the process: a record made for its first
    /// conversation is the record of whichever one it is in now. Another
    /// process, another runtime's record under the same pid, an ended
    /// record and a recycled pid are not this session.
    #[test]
    fn a_process_is_one_session_across_its_conversations() {
        use agentdocker_core::{AgentRecord, AgentSpec, AgentStatus};
        let born = chrono::Utc::now();
        let record = |runtime: &str, pid: u32, born, session: Option<&str>| {
            let mut record = AgentRecord::new(
                AgentSpec {
                    name: "agy-c0ffee00".into(),
                    runtime: runtime.into(),
                    ..AgentSpec::default()
                },
                false,
                born,
            );
            record.status = AgentStatus::Running;
            record.pid = Some(pid);
            record.process_started_at = Some(born);
            if let Some(session) = session {
                record
                    .spec
                    .labels
                    .insert("session_id".into(), session.into());
            }
            record
        };
        let mine = record(RUNTIME, 40, born, Some("first-conversation"));
        assert_eq!(
            session_of(std::slice::from_ref(&mine), 40, born).as_deref(),
            Some("first-conversation")
        );
        assert_eq!(session_of(&[], 40, born), None);
        let later = born + chrono::Duration::seconds(5);
        for other in [
            record(RUNTIME, 41, born, Some("x")),
            record(RUNTIME, 40, later, Some("x")),
            record("claude-code", 40, born, Some("x")),
            record(RUNTIME, 40, born, None),
        ] {
            assert_eq!(session_of(&[other], 40, born), None);
        }
        let mut ended = mine.clone();
        ended.status = AgentStatus::Exited { code: None };
        assert_eq!(session_of(&[ended], 40, born), None);
    }

    /// A turn's end is put off at most once, and only where the model
    /// finished the turn itself: a cancel, an error or a limit is
    /// unfinished. Background work it left says so.
    #[test]
    fn a_turns_end_is_handed_messages_once_and_only_when_the_model_finished() {
        let stop = |extra: Value| with("Stop", extra);
        let again = stop(json!({"executionNum": 1, "terminationReason": "NO_TOOL_CALL"}));
        assert!(engine(&again).stop_hook_active);
        let said = stop(json!({"executionNum": 0, "continuationActive": true}));
        assert!(engine(&said).stop_hook_active);
        // The count starts over with the next prompt.
        let next = stop(json!({"executionNum": 0, "terminationReason": "NO_TOOL_CALL"}));
        assert!(!engine(&next).stop_hook_active);

        for reason in ["NO_TOOL_CALL", "TERMINAL_STEP_TYPE"] {
            let ended = stop(json!({"terminationReason": reason}));
            assert!(ended.wakes() && !engine(&ended).unfinished, "{reason}");
        }
        for reason in [
            "USER_CANCELED",
            "ERROR",
            "MAX_INVOCATIONS",
            "MAX_FORCED_INVOCATIONS",
            "MAX_TOKEN_BUDGET_EXCEEDED",
            "TERMINAL_CUSTOM_HOOK",
            "INJECTED_RESPONSE",
            "SOMETHING_NEW",
        ] {
            let ended = stop(json!({"terminationReason": reason}));
            assert!(!ended.wakes() && engine(&ended).unfinished, "{reason}");
        }

        let busy = engine(&stop(
            json!({"terminationReason": "NO_TOOL_CALL", "fullyIdle": false}),
        ));
        assert!(!busy.unfinished);
        assert_eq!(busy.background_tasks.map(|tasks| tasks.len()), Some(1));
        let idle = engine(&stop(
            json!({"terminationReason": "NO_TOOL_CALL", "fullyIdle": true}),
        ));
        assert!(!idle.unfinished);
        assert!(idle.background_tasks.is_none());
    }

    /// The model is reported once a turn, at its first call to the
    /// model, under a name for that turn.
    #[test]
    fn a_turns_first_call_reports_its_model() {
        let first = with(
            "PreInvocation",
            json!({"invocationNum": 0, "initialNumSteps": 12}),
        );
        assert_eq!(
            first.reported_model(),
            Some(("gemini-example-high".into(), "step-12".into()))
        );
        let later = with(
            "PreInvocation",
            json!({"invocationNum": 1, "initialNumSteps": 14}),
        );
        assert_eq!(later.reported_model(), None);
        assert_eq!(event(common("SessionStart")).reported_model(), None);
        let unnamed = with(
            "PreInvocation",
            json!({"invocationNum": 0, "initialNumSteps": 1, "modelName": ""}),
        );
        assert_eq!(unnamed.reported_model(), None);
        let uncounted = with("PreInvocation", json!({"invocationNum": 0}));
        assert_eq!(uncounted.reported_model(), None);
    }

    /// The engine's answer becomes what this CLI takes: context as an
    /// injected system message, a refused edit as a denial with its
    /// reason, a turn kept going as `continue` with the messages. A tool
    /// that is not refused is answered with nothing at all, since an
    /// empty object would refuse it; everything else with nothing to say
    /// is an empty object.
    #[test]
    fn an_answer_is_what_the_cli_takes_and_a_passed_tool_is_no_answer() {
        let context = json!({"hookSpecificOutput": {
            "hookEventName": "SessionStart", "additionalContext": "you are agy-c0ffee00"}});
        let injected = json!({"injectSteps": [
            {"systemMessage": {"systemMessage": "you are agy-c0ffee00"}}]});
        let start = event(common("SessionStart"));
        assert_eq!(start.answer(Some(&context)), Some(injected.clone()));
        assert_eq!(start.answer(None), Some(json!({})));
        let prompt = with("PreInvocation", json!({"invocationNum": 0}));
        assert_eq!(prompt.answer(Some(&context)), Some(injected));
        assert_eq!(prompt.answer(None), Some(json!({})));

        let tool = call("PreToolUse", "edit_file", json!({"Path": "/work/app/a.rs"}));
        assert_eq!(
            tool.answer(None),
            None,
            "a passed tool is answered with nothing"
        );
        let deny = json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": "another agent holds a lease on /work/app/a.rs"}});
        assert_eq!(
            tool.answer(Some(&deny)),
            Some(json!({
                "decision": "deny",
                "reason": "another agent holds a lease on /work/app/a.rs"}))
        );
        // Whatever else the engine says, a tool is never approved, asked
        // about or answered with an empty object from here.
        for other in [
            json!({}),
            context.clone(),
            json!({"decision": "block", "reason": "x"}),
            json!({"hookSpecificOutput": {"permissionDecision": "allow"}}),
            json!({"hookSpecificOutput": {"permissionDecision": "ask"}}),
        ] {
            assert_eq!(tool.answer(Some(&other)), None, "{other}");
        }
        // And a tool the adapter has no business with is passed.
        let other = call("PreToolUse", "run_command", json!({"CommandLine": "ls"}));
        assert_eq!(other.answer(None), None);

        let stop = with(
            "Stop",
            json!({"executionNum": 0, "terminationReason": "NO_TOOL_CALL"}),
        );
        assert_eq!(stop.answer(None), Some(json!({})));
        let block = json!({"decision": "block", "reason": "AgentDocker: 1 message(s) arrived"});
        assert_eq!(
            stop.answer(Some(&block)),
            Some(json!({"decision": "continue", "reason": "AgentDocker: 1 message(s) arrived"}))
        );
    }

    /// An event with fields this adapter does not know, or without the
    /// ones it reads, still parses: the CLI adds to its payloads.
    #[test]
    fn an_event_parses_whatever_else_it_carries() {
        let sparse = event(json!({"hookEventName": "Stop"}));
        assert_eq!(sparse.conversation_id, "");
        assert!(sparse.wakes(), "no reason given is the model's own end");
        let rich = with(
            "Stop",
            json!({"fullyIdle": true, "error": "", "somethingNew": {"a": 1}, "executionNum": 0}),
        );
        assert_eq!(rich.hook_event_name, "Stop");
    }

    const COMMAND: &str = "/opt/agentdocker/bin/agentdocker hook antigravity || true";

    /// The entry setup writes runs the adapter for every event it
    /// answers, a tool event under the every-tool matcher and the others
    /// as plain handlers, and the host's inventory reads it as wired.
    #[test]
    fn the_named_hook_runs_the_adapter_for_every_event() {
        let hook = named_hook(COMMAND);
        for (event, matcher) in agentdocker_core::runtime::ANTIGRAVITY_HOOKS {
            let entries = hook[*event].as_array().unwrap();
            assert_eq!(entries.len(), 1, "{event}");
            let handler = match matcher {
                Some(matcher) => {
                    assert_eq!(entries[0]["matcher"], json!(matcher), "{event}");
                    &entries[0]["hooks"][0]
                }
                None => &entries[0],
            };
            assert_eq!(handler["type"], "command", "{event}");
            assert_eq!(handler["command"], COMMAND, "{event}");
            // The turn's end has room for a standby; the rest a few
            // seconds.
            let room = if *event == "Stop" { 3600 } else { 10 };
            assert_eq!(handler["timeout"].as_u64(), Some(room), "{event}");
        }
        assert!(hook.get("PostInvocation").is_none());
        let file = json!({ "agentdocker": hook });
        assert!(agentdocker_host::runtimes::hooks_run(
            RUNTIME,
            &file,
            "agentdocker"
        ));
    }

    /// Setup adds its one named hook beside whatever else the file names,
    /// and a second run changes nothing. An entry an earlier version
    /// wrote, or one somebody cut down, is put right; one switched off
    /// stays off; a reserved name that is not a hook is refused.
    #[test]
    fn the_named_hook_is_added_once_beside_the_others_and_put_right() {
        let theirs = json!({"PreToolUse": [{"matcher": "run_command", "hooks": [
            {"type": "command", "command": "./scripts/lint.sh"}]}]});
        let mut file = json!({ "lint-checker": theirs.clone() });
        let events = agentdocker_core::runtime::ANTIGRAVITY_HOOKS.len();
        assert_eq!(merge(&mut file, COMMAND).unwrap(), events);
        assert_eq!(file["lint-checker"], theirs, "left as it was");
        assert_eq!(file["agentdocker"], named_hook(COMMAND));
        let written = file.clone();
        assert_eq!(merge(&mut file, COMMAND).unwrap(), 0);
        assert_eq!(file, written, "a second run changes nothing");
        // The same adapter installed somewhere else is still installed.
        let moved = "/usr/local/bin/agentdocker hook antigravity || true";
        assert_eq!(merge(&mut file, moved).unwrap(), 0);
        assert_eq!(file, written);

        // An empty document, as the CLI makes its files.
        let mut empty = json!({});
        assert_eq!(merge(&mut empty, COMMAND).unwrap(), events);

        // One event short: put right, and counted as that one.
        let mut short = written.clone();
        short["agentdocker"].as_object_mut().unwrap().remove("Stop");
        assert_eq!(merge(&mut short, COMMAND).unwrap(), 1);
        assert_eq!(short, written);
        // An entry from before standbys, its turn end at ten seconds: put
        // right, so a standby is not killed at ten.
        let mut older = written.clone();
        older["agentdocker"]["Stop"][0]["timeout"] = json!(10);
        assert_eq!(merge(&mut older, COMMAND).unwrap(), 1);
        assert_eq!(older, written);
        // A tool event under a narrower matcher does not cover every tool.
        let mut narrow = written.clone();
        narrow["agentdocker"]["PreToolUse"][0]["matcher"] = json!("edit_file");
        assert_eq!(merge(&mut narrow, COMMAND).unwrap(), 1);
        assert_eq!(narrow, written);

        // Switched off by the person: complete, so nothing to add.
        let mut off = written.clone();
        off["agentdocker"]["enabled"] = json!(false);
        let kept = off.clone();
        assert_eq!(merge(&mut off, COMMAND).unwrap(), 0);
        assert_eq!(off, kept);
        assert!(!agentdocker_host::runtimes::hooks_run(
            RUNTIME,
            &off,
            "agentdocker"
        ));
        // Switched off and short: put right, and still off.
        off["agentdocker"].as_object_mut().unwrap().remove("Stop");
        assert_eq!(merge(&mut off, COMMAND).unwrap(), 1);
        assert_eq!(off, kept);

        for mut reserved in [json!({"agentdocker": "x"}), json!({"agentdocker": []})] {
            let before = reserved.clone();
            assert!(merge(&mut reserved, COMMAND).is_err());
            assert_eq!(reserved, before, "left unchanged");
        }
        assert!(merge(&mut json!([]), COMMAND).is_err());
    }

    /// Removal takes out the one entry that runs the adapter and leaves
    /// the rest; an entry under the name that runs nothing of
    /// AgentDocker's is somebody else's, and stays.
    #[test]
    fn removal_takes_out_only_the_entry_that_runs_the_adapter() {
        let theirs = json!({"Stop": [{"type": "command", "command": "./scripts/done.sh"}]});
        let mut file = json!({ "notifier": theirs.clone() });
        merge(&mut file, COMMAND).unwrap();
        assert!(remove(&mut file));
        assert_eq!(file, json!({ "notifier": theirs }));
        assert!(!remove(&mut file), "nothing of ours is left");

        let mut foreign = json!({"agentdocker": {"Stop": [
            {"type": "command", "command": "./scripts/other.sh"}]}});
        let before = foreign.clone();
        assert!(!remove(&mut foreign));
        assert_eq!(foreign, before);
        // One cut down to a single event is still ours to take out.
        let mut short = json!({"agentdocker": {"Stop": [
            {"type": "command", "command": COMMAND}]}});
        assert!(remove(&mut short));
        assert_eq!(short, json!({}));
        assert!(!remove(&mut json!([])));
    }
}

#[cfg(test)]
mod standby_tests {
    use super::*;

    /// A line of the CLI's history, as it writes them.
    fn entry(conversation: &str, at: i64) -> String {
        json!({
            "display": "whatever the person typed",
            "timestamp": at,
            "workspace": "/work/app",
            "conversationId": conversation,
        })
        .to_string()
    }

    /// A line the person typed into this conversation after the turn
    /// began waits for it; their text is never looked at, a line of
    /// another conversation is not this one's, and a history that cannot
    /// be read has nothing typed.
    #[test]
    fn a_typed_line_is_one_of_this_conversation_after_the_turn_began() {
        let dir = tempfile::tempdir().unwrap();
        let history = dir.path().join("history.jsonl");
        assert!(!typed_after(&history, "c-1", 0), "no history");
        std::fs::write(
            &history,
            [
                entry("c-1", 1_000),
                entry("c-2", 9_000),
                "not json".into(),
                entry("c-1", 5_000),
            ]
            .join("\n"),
        )
        .unwrap();
        assert!(typed_after(&history, "c-1", 4_999));
        assert!(!typed_after(&history, "c-1", 5_000), "not after");
        assert!(!typed_after(&history, "c-3", 0), "another conversation's");
        assert!(typed_after(&history, "c-2", 8_999));
        // A long history is read from its end, a whole line at a time.
        let mut long: Vec<String> = (0..20_000).map(|n| entry("c-old", n)).collect();
        long.push(entry("c-1", 7_000));
        std::fs::write(&history, long.join("\n")).unwrap();
        assert!(typed_after(&history, "c-1", 6_000));
    }

    /// The turn began with the last step the person gave the
    /// conversation, by the transcript, dated to its second.
    #[test]
    fn a_turn_began_with_the_last_input_in_its_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript_full.jsonl");
        assert_eq!(turn_began(&transcript), None);
        let step = |kind: &str, at: &str| {
            json!({"step_index": "0", "type": kind, "status": "DONE", "created_at": at}).to_string()
        };
        std::fs::write(
            &transcript,
            [
                step("USER_INPUT", "2026-01-02T03:04:05Z"),
                step("PLANNER_RESPONSE", "2026-01-02T03:04:06Z"),
                step("USER_INPUT", "2026-01-02T03:05:00Z"),
                step("PLANNER_RESPONSE", "2026-01-02T03:05:09Z"),
            ]
            .join("\n"),
        )
        .unwrap();
        let began = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:05:00Z")
            .unwrap()
            .timestamp_millis();
        assert_eq!(turn_began(&transcript), Some(began));
        // A long turn: one step after its prompt larger than a tail, and
        // steps whose lines cross a chunk's edge.
        let big = json!({"type": "TOOL_RESULT", "created_at": "2026-01-02T03:06:00Z", "content": "x".repeat(700_000)}).to_string();
        let mut lines = vec![step("USER_INPUT", "2026-01-02T03:05:00Z")];
        lines.extend((0..3000).map(|_| step("PLANNER_RESPONSE", "2026-01-02T03:05:30Z")));
        lines.push(big);
        lines.push(step("PLANNER_RESPONSE", "2026-01-02T03:07:00Z"));
        std::fs::write(&transcript, lines.join("\n")).unwrap();
        assert!(std::fs::metadata(&transcript).unwrap().len() > 3 * TAIL_BYTES);
        assert_eq!(turn_began(&transcript), Some(began), "found past the tail");
        // The prompt's own line across a chunk's edge: read whole.
        let input = json!({"type": "USER_INPUT", "created_at": "2026-01-02T03:05:00Z", "content": "y".repeat(4000)}).to_string();
        let earlier =
            json!({"type": "PLANNER_RESPONSE", "content": "z".repeat(300_000)}).to_string();
        let after = usize::try_from(TAIL_BYTES).unwrap() - 1000;
        let bare = json!({"type": "PLANNER_RESPONSE", "content": ""}).to_string();
        let last = json!({"type": "PLANNER_RESPONSE", "content": "w".repeat(after - bare.len())})
            .to_string();
        assert_eq!(last.len(), after);
        std::fs::write(&transcript, [earlier, input, last].join("\n")).unwrap();
        assert_eq!(
            turn_began(&transcript),
            Some(began),
            "a line across an edge"
        );
        // No input at all: none, after the whole file.
        std::fs::write(
            &transcript,
            step("PLANNER_RESPONSE", "2026-01-02T03:07:00Z"),
        )
        .unwrap();
        assert_eq!(turn_began(&transcript), None);
    }

    /// The installed turn-end hook's timeout is read from the hooks file
    /// beneath the home; none without it.
    #[test]
    fn the_installed_turn_end_timeout_is_read_from_the_hooks_file() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(installed_stop_timeout(home.path()), None);
        let config = home.path().join(".gemini").join("config");
        std::fs::create_dir_all(&config).unwrap();
        let file = json!({ "agentdocker": named_hook("agentdocker hook antigravity || true") });
        std::fs::write(config.join("hooks.json"), file.to_string()).unwrap();
        assert_eq!(installed_stop_timeout(home.path()), Some(3600));
        assert_eq!(
            stop_timeout_in(&config),
            Some(3600),
            "the hook's own folder"
        );
        assert_eq!(
            history_path(home.path()),
            home.path().join(".gemini/antigravity-cli/history.jsonl")
        );
    }

    /// A woken standby's words are for a session that was idle.
    #[test]
    fn a_wake_says_the_messages_came_while_the_session_stood_by() {
        let said = standby_wake(2, "the messages");
        assert!(
            said.contains("2 message(s) arrived while you stood by"),
            "{said}"
        );
        assert!(!said.contains("current task"), "{said}");
        assert!(said.ends_with("the messages"));
    }

    #[test]
    fn answer_renders_system_message_as_user_markdown_step_after_context() {
        for hook_name in ["SessionStart", "PreInvocation"] {
            let ev = Event {
                hook_event_name: hook_name.into(),
                conversation_id: "conv-1".into(),
                ..Default::default()
            };
            let both = ev
                .answer(Some(&json!({
                    "systemMessage": "A message cannot wake this session while it is idle.",
                    "hookSpecificOutput": {
                        "hookEventName": hook_name,
                        "additionalContext": "AgentDocker orientation"
                    }
                })))
                .unwrap();
            let steps = both["injectSteps"].as_array().unwrap();
            assert_eq!(steps.len(), 2, "{hook_name}");
            assert_eq!(
                steps[0],
                json!({"systemMessage": {"systemMessage": "AgentDocker orientation"}})
            );
            assert_eq!(
                steps[1],
                json!({
                    "systemMessage": {
                        "systemMessage": "AgentDocker: Tell the person once in your reply, in these exact words: A message cannot wake this session while it is idle.",
                        "metadata": {
                            "user_markdown": "A message cannot wake this session while it is idle."
                        }
                    }
                })
            );

            let notice_only = ev
                .answer(Some(&json!({
                    "systemMessage": "Only user notice"
                })))
                .unwrap();
            assert_eq!(
                notice_only["injectSteps"],
                json!([{
                    "systemMessage": {
                        "systemMessage": "AgentDocker: Tell the person once in your reply, in these exact words: Only user notice",
                        "metadata": { "user_markdown": "Only user notice" }
                    }
                }])
            );

            let context_only = ev
                .answer(Some(&json!({
                    "hookSpecificOutput": {
                        "hookEventName": hook_name,
                        "additionalContext": "Only context"
                    }
                })))
                .unwrap();
            assert_eq!(
                context_only["injectSteps"],
                json!([{"systemMessage": {"systemMessage": "Only context"}}])
            );

            assert_eq!(ev.answer(Some(&json!({}))), Some(json!({})));
        }
    }
}
