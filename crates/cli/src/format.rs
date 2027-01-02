//! Terminal output helpers.

use agentdocker_core::journal;
pub use agentdocker_core::short;
use agentdocker_core::{
    Activity, AgentActivity, Envelope, Event, EventKind, Question, QuestionForm, QuestionKind,
    QuestionOption, ResourceKey, StaleAction,
};
use chrono::{DateTime, Local, Utc};
use serde_json::Value;

/// Answer where the original conversation happened, using complete IDs.
pub(crate) fn reply_destination(message: &Envelope) -> String {
    use agentdocker_core::Destination;
    match &message.to {
        Destination::Agent(_) => message.from.clone(),
        Destination::Project(project) => format!("project:{project}"),
        Destination::Channel(channel) => format!("channel:{channel}"),
        Destination::Topic(topic) => format!("topic:{topic}"),
        Destination::Broadcast => "all".into(),
    }
}

/// Print rows as left-aligned columns, `docker ps` style: what a script
/// reads, the same bytes whatever stdout is.
pub fn table(headers: &[&str], rows: &[Vec<String>]) {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(cell.chars().count());
            }
        }
    }
    let render = |cells: Vec<&str>| {
        let line: Vec<String> = cells
            .iter()
            .enumerate()
            .map(|(i, cell)| format!("{:<width$}", cell, width = widths[i]))
            .collect();
        line.join("   ").trim_end().to_owned()
    };
    println!("{}", render(headers.to_vec()));
    for row in rows {
        println!("{}", render(row.iter().map(String::as_str).collect()));
    }
}

/// "5s ago", "3m ago", "2h ago", "4d ago": core's rendering, against the
/// clock, which the CLI may read.
pub fn ago(at: DateTime<Utc>) -> String {
    journal::ago(Utc::now(), at)
}

/// "in 4m", or "expired".
pub fn until(at: DateTime<Utc>) -> String {
    let secs = (at - Utc::now()).num_seconds();
    if secs <= 0 {
        "expired".to_owned()
    } else {
        format!("in {}", journal::span(secs))
    }
}

pub fn span_secs(secs: u64) -> String {
    journal::span(i64::try_from(secs).unwrap_or(i64::MAX))
}

/// `file:` keys carry a full project id; show twelve characters of it.
pub fn resource(key: &ResourceKey) -> String {
    if key.kind() != "file" {
        return key.to_string();
    }
    let (project, rest) = key
        .value()
        .split_once('/')
        .map_or((key.value(), ""), |(p, r)| (p, r));
    if rest.is_empty() {
        format!("file:{}", short(project))
    } else {
        format!("file:{}/{rest}", short(project))
    }
}

pub fn clock(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local).format("%H:%M:%S").to_string()
}

/// `{"text": "..."}` payloads print as plain text; anything else as JSON.
pub fn payload_text(payload: &Value) -> String {
    match payload.get("text").and_then(Value::as_str) {
        Some(text) if payload.as_object().is_some_and(|o| o.len() == 1) => text.to_owned(),
        _ => payload.to_string(),
    }
}

/// One archived message: its archive seq, then the message line.
pub fn archived_line(message: &agentdocker_core::ArchivedMessage) -> String {
    let replies = if message.replies > 0 {
        format!("  ({} replies)", message.replies)
    } else {
        String::new()
    };
    format!(
        "#{}  {}{replies}",
        message.seq,
        message_line(&message.envelope)
    )
}

/// One conversation as the sidebar shows it: unread count, name or
/// title, and the last line said.
pub fn conversation_line(c: &agentdocker_core::ConversationSummary) -> String {
    let label = match &c.name {
        Some(name) => format!("#{name}"),
        None => c.title.clone(),
    };
    let unread = if c.unread > 0 {
        format!("{:>4} ", c.unread)
    } else {
        "     ".to_owned()
    };
    let last = match (&c.last_from, &c.last_line) {
        (Some(from), Some(line)) => format!("  {}: {}", short(from), line),
        _ => String::new(),
    };
    let when = c.last_at.map(clock).unwrap_or_default();
    format!("{unread}{when:<6}  {label}  [{}]{last}", c.conversation)
}

pub fn message_line(message: &Envelope) -> String {
    message_line_at(message, None)
}

/// A message line, with a kept topic message's sequence after its id: the
/// point `watch --after-seq` picks up from.
pub fn message_line_at(message: &Envelope, seq: Option<u64>) -> String {
    let from = short(&message.from);
    let reply = message
        .reply_to
        .as_ref()
        .map(|id| format!(" re:{id}"))
        .unwrap_or_default();
    let seq = seq.map(|seq| format!("  seq:{seq}")).unwrap_or_default();
    format!(
        "{}  {}{seq}  {from} → {}  [{}{reply}]  {}",
        clock(message.sent_at),
        message.id,
        message.to,
        message.kind,
        payload_text(&message.payload)
    )
}

/// A question somebody is blocked on. The id comes first because
/// answering means naming it: `agentdocker answer <id> "..."`. A kind
/// other than a plain question is named, a stale one says so, and the
/// options follow the words as the recipient would number them.
pub fn question_line(question: &Question) -> String {
    let now = Utc::now();
    let mut marks = String::new();
    if question.kind() != QuestionKind::Question {
        marks.push_str(&format!("  [{}]", question.kind()));
    }
    if question.stale(now) {
        marks.push_str("  [stale]");
    }
    let mut line = format!(
        "{}  {}  {} → {}  ({} left){marks}  {}",
        clock(question.asked_at),
        question.id,
        short(&question.from),
        question.to,
        span_secs(
            (question.expires_at - now)
                .num_seconds()
                .max(0)
                .unsigned_abs()
        ),
        single_line(&question.text)
    );
    // The options as their own rows under the words, headed by how they
    // are chosen, on separators of this function's own: a label or
    // description is kept to one row.
    if !question.form.options.is_empty() {
        line.push_str(&format!("\n    {}", question.form.choose_line()));
    }
    for (index, option) in question.form.options.iter().enumerate() {
        line.push_str(&format!(
            "\n    {}. {}",
            index + 1,
            single_line(&option.label)
        ));
        if !option.description.trim().is_empty() {
            line.push_str(&format!(" — {}", single_line(option.description.trim())));
        }
    }
    if !question.form.options.is_empty() && question.form.allow_other {
        line.push_str("\n    Other: answer in your own words.");
    }
    line
}

/// The typed part of `ask`, from its flags. An option is `Label` or
/// `Label: what choosing it means`; the kind and the stale action are
/// their wire spellings.
pub fn question_form(
    kind: &str,
    options: &[String],
    multi_select: bool,
    allow_other: bool,
    stale_after_secs: Option<u64>,
    stale_action: Option<&str>,
) -> anyhow::Result<QuestionForm> {
    let kind = QuestionKind::parse(kind)
        .ok_or_else(|| anyhow::anyhow!("--kind takes question, permission or access"))?;
    let options = options
        .iter()
        .map(|option| match option.split_once(':') {
            Some((label, description)) => QuestionOption {
                label: label.trim().to_owned(),
                description: description.trim().to_owned(),
            },
            None => QuestionOption {
                label: option.trim().to_owned(),
                description: String::new(),
            },
        })
        .collect();
    let stale_action = match stale_action {
        Some(action) => StaleAction::parse(action).ok_or_else(|| {
            anyhow::anyhow!("--stale-action takes keep_waiting, withdraw or answer:<label>")
        })?,
        None => StaleAction::KeepWaiting,
    };
    Ok(QuestionForm {
        kind,
        options,
        multi_select,
        allow_other,
        stale_after_secs,
        stale_action,
    })
}

/// One cell for a `ps` row: the daemon's three-part answer in words —
/// state, status and, when it waits on the person, what for — and for a
/// block on a lease, the resource. From a daemon predating the three
/// parts, the one activity word as before.
pub fn activity_cell(activity: &AgentActivity) -> String {
    let on = match &activity.activity {
        Activity::Blocked { resource: key, .. } => format!(" on {}", resource(key)),
        _ => String::new(),
    };
    match activity.identity() {
        Some(identity) => {
            let mut cell = format!("{} · {}", identity.state.word(), identity.status.word());
            if identity.waiting_for != agentdocker_core::status::WaitingFor::None {
                cell.push_str(" · ");
                cell.push_str(identity.waiting_for.word());
            } else if let Some(tool) = activity.tool.as_deref()
                && !tool.is_empty()
                && matches!(activity.activity, Activity::Working { .. })
            {
                cell.push_str(" · tool: ");
                cell.push_str(tool);
            }
            cell.push_str(&on);
            cell
        }
        None => format!("{}{on}", activity.activity.label()),
    }
}

/// What an agent judged waiting on the person is waiting for, in words.
pub fn judged_errand(reason: agentdocker_core::WaitReason) -> &'static str {
    match reason {
        agentdocker_core::WaitReason::Permission => "for permission",
        agentdocker_core::WaitReason::Question => "for an answer",
        agentdocker_core::WaitReason::Draft => "with an unsent draft",
        agentdocker_core::WaitReason::Sandbox => "for a sandbox request",
        agentdocker_core::WaitReason::Other => "for you",
    }
}

pub fn event_line(event: &Event) -> String {
    let body = match &event.kind {
        EventKind::SecretReviewChanged { review, agent } => {
            format!("temporary review {review} updated for {}", agent.short())
        }
        EventKind::QuestionStale { question, action } => {
            format!("question {question} went stale: {action}")
        }
        EventKind::QuestionCancelled { question, agent } => {
            format!("{} cancelled question {question}", agent.short())
        }
        EventKind::AgentActivityReported { agent, observation } => {
            let by = match observation.source {
                Some(agentdocker_core::ActivitySource::Herdr) => " (herdr)",
                Some(agentdocker_core::ActivitySource::CodexServer) => " (Codex server)",
                Some(agentdocker_core::ActivitySource::Other) => " (observed)",
                None => "",
            };
            format!(
                "activity reported   {} {:?}{by}",
                agent.short(),
                observation.activity
            )
        }
        EventKind::AgentStatusChanged {
            agent,
            state,
            status,
            waiting_for,
            evidence,
            ..
        } => format!(
            "status   {} {} · {} · waiting for {} ({} evidence)",
            agent.short(),
            state.word(),
            status.word(),
            waiting_for.word(),
            evidence.word()
        ),
        EventKind::AgentJudgedNeedsYou { agent, judgment } => format!(
            "judged waiting   {} {} ({}, from its screen)",
            agent.short(),
            judged_errand(judgment.reason),
            agentdocker_core::Judged {
                permille: judgment.permille
            }
            .percent()
        ),
        EventKind::AgentJudgmentCleared { agent, reason } => {
            format!("judgment cleared   {} {reason}", agent.short())
        }
        EventKind::JudgeStatusChanged { status, reason } => match reason {
            Some(reason) => format!("judge status   {}: {reason}", status.word()),
            None => format!("judge status   {}", status.word()),
        },
        EventKind::JudgeFailed { reason, failures } => {
            format!("judge failed   {reason}, {failures} calls")
        }
        EventKind::AgentRenamed { agent, name, .. } => {
            format!("renamed   {} {name}", agent.short())
        }
        EventKind::AgentLaunchedBy { agent, by, .. } => {
            format!("launched by   {} {by}", agent.short())
        }
        EventKind::RoleSet {
            agent,
            role: Some(role),
            ..
        } => format!("role set   {} {role}", agent.short()),
        EventKind::RoleSet {
            agent, role: None, ..
        } => format!("role cleared   {}", agent.short()),
        EventKind::AdapterContactReported { agent, adapter, .. } => {
            format!("adapter contact   {} {:?}", agent.short(), adapter)
        }
        EventKind::InputRetained {
            agent,
            message,
            from,
        } => format!(
            "input retained   {} message {message} from {from}",
            agent.short()
        ),
        EventKind::InputRetentionCleared {
            agent,
            message,
            received,
        } => format!(
            "input resumed    {} message {message} {}",
            agent.short(),
            if *received {
                "received"
            } else {
                "read by the person"
            }
        ),
        EventKind::InputDeliveryReported { agent, delivery } => {
            format!(
                "input delivery   {} {}",
                agent.short(),
                if delivery.paused { "paused" } else { "updated" }
            )
        }
        EventKind::InputBoundaryMissed {
            agent,
            message,
            kind,
            consecutive,
        } => format!(
            "input boundary   {} missed {consecutive}x ({kind} {message})",
            agent.short()
        ),
        EventKind::InputBoundaryCleared { agent } => {
            format!("input boundary   {} cleared", agent.short())
        }
        EventKind::AgentPtyChannelUpdated { agent, pty_channel } => {
            let detail = match &pty_channel.paused {
                Some(pause) => format!("paused ({})", pause.kind.words()),
                None if pty_channel.wake_in_flight.is_some() => "wake injected".to_owned(),
                None => format!("{:?}", pty_channel.screen).to_ascii_lowercase(),
            };
            format!("pty channel      {} {detail}", agent.short())
        }
        EventKind::InputHeldForTyping { agent, until } => format!(
            "input held       {} while the person types, until {}",
            agent.short(),
            clock(*until)
        ),
        EventKind::InputBound {
            agent,
            controller,
            resumed,
        } => format!(
            "input bound      {} to controller pid {}{}",
            agent.short(),
            controller.pid,
            if *resumed { " (resumed)" } else { "" }
        ),
        EventKind::CodexQueueRecovered {
            agent,
            missing_binding,
        } => format!(
            "Codex queue recovered for {}{}",
            agent.short(),
            if *missing_binding {
                " after an earlier reconnect"
            } else {
                ""
            }
        ),
        EventKind::InputUnbound { agent, reason } => {
            format!("input unbound    {} ({reason})", agent.short())
        }
        EventKind::InputControllerEnded { agent, controller } => {
            format!("controller ended {} pid {}", agent.short(), controller.pid)
        }
        EventKind::InputControllerLaunched {
            agent,
            controller,
            attempt,
        } => format!(
            "controller launched {} pid {} (attempt {attempt})",
            agent.short(),
            controller.pid
        ),
        EventKind::InputControllerLaunchFailed {
            agent,
            attempt,
            error,
        } => format!(
            "controller launch failed {} (attempt {attempt}): {error}",
            agent.short()
        ),
        EventKind::InputRestartsExhausted { agent, attempts } => format!(
            "controller restarts exhausted {} after {attempts}",
            agent.short()
        ),
        EventKind::InputControllerUpgraded {
            agent, executable, ..
        } => {
            format!(
                "controller upgraded {} → {}",
                agent.short(),
                executable.display()
            )
        }
        EventKind::InputRestartsReset { agent } => {
            format!("controller restart requested {}", agent.short())
        }
        EventKind::InputResumed {
            agent,
            retired,
            provider,
        } => format!(
            "input resumed    {} from {} (provider pid {})",
            agent.short(),
            retired.short(),
            provider.process.pid
        ),
        EventKind::SessionResumed {
            agent,
            retired,
            pid,
            ..
        } => format!(
            "session resumed  {} from {} (pid {pid})",
            agent.short(),
            retired
                .iter()
                .map(|id| id.short())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        EventKind::SessionDuplicatesFolded {
            agent,
            retired,
            pid,
            ..
        } => format!(
            "duplicates folded {} took {} (pid {pid})",
            agent.short(),
            retired
                .iter()
                .map(|id| id.short())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        EventKind::ProviderAvailabilityReported {
            agent,
            availability,
            ..
        } => format!(
            "provider availability   {} {}",
            agent.short(),
            match availability.standing() {
                agentdocker_core::ProviderStanding::Blocked { issue, .. } => {
                    issue.kind.label().to_owned()
                }
                agentdocker_core::ProviderStanding::Retrying { .. } => {
                    "retrying the provider".to_owned()
                }
                agentdocker_core::ProviderStanding::Recovered { by, .. } => match by {
                    Some(agentdocker_core::ClearedBy::Provider) => {
                        "delivery resumed (recovery reported)".to_owned()
                    }
                    Some(agentdocker_core::ClearedBy::Person) => {
                        "delivery resumed (resumed by the person)".to_owned()
                    }
                    Some(agentdocker_core::ClearedBy::Unknown) | None => {
                        "delivery resumed".to_owned()
                    }
                },
            }
        ),
        EventKind::ContestOpened {
            contest,
            task,
            measure,
            entrants,
        } => format!(
            "contest opened   {contest} on {task}, ranked by {measure} ({} entrant(s))",
            entrants.len()
        ),
        EventKind::ContestEntered { contest, agent } => {
            format!("contest entered  {contest} by {}", agent.short())
        }
        EventKind::ContestSubmitted {
            contest,
            agent,
            score,
            ..
        } => format!(
            "contest entry    {contest}: {} scored {score}",
            agent.short()
        ),
        EventKind::ContestClosed {
            contest,
            winner,
            resolution,
        } => format!(
            "contest closed   {contest}{}{}",
            winner
                .as_ref()
                .map(|w| format!(": {} wins", w.short()))
                .unwrap_or_else(|| " with no winner".to_owned()),
            resolution
                .as_ref()
                .map(|r| format!(" — {r}"))
                .unwrap_or_default()
        ),
        EventKind::PolicyUpdated {
            project,
            rules,
            quotas,
            error,
            using_last_good,
        } => format!(
            "policy updated   {} ({rules} rules, {quotas} quotas){}",
            project
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "host".to_owned()),
            error
                .as_ref()
                .map(|error| format!(
                    " — {error}; {}",
                    if *using_last_good {
                        "keeping last good rules"
                    } else {
                        "admission denied"
                    }
                ))
                .unwrap_or_default()
        ),
        EventKind::PolicyDenied {
            agent,
            action,
            rule,
        } => format!("policy denied    {} {action} ({rule})", agent.short()),
        EventKind::TaskCreated {
            task, by, title, ..
        } => {
            format!("card filed       {task} by {by}: {title}")
        }
        EventKind::TaskPulled {
            task, agent, from, ..
        } => match from {
            Some(from) => format!(
                "card taken over  {task} by {} from {}, whose hold had lapsed",
                agent.short(),
                from.short()
            ),
            None => format!("card pulled      {task} by {}", agent.short()),
        },
        EventKind::TaskMoved {
            task, by, column, ..
        } => format!("card moved       {task} to {column} by {by}"),
        EventKind::TaskUpdated { task, by, .. } => format!("card edited      {task} by {by}"),
        EventKind::TaskArchived { task, by, .. } => format!("card archived    {task} by {by}"),
        EventKind::TaskUnarchived { task, by, .. } => format!("card restored    {task} by {by}"),
        EventKind::TaskCommented { task, by, .. } => format!("card comment     {task} by {by}"),
        EventKind::TaskUnblocked { task, by, .. } => format!("card unblocked   {task} by {by}"),
        EventKind::TaskCommentChanged {
            task, by, deleted, ..
        } => format!(
            "card comment {}  {task} by {by}",
            if *deleted { "gone" } else { "edit" }
        ),
        EventKind::BoardChanged { board, by, .. } => format!("board changed    {board} by {by}"),
        EventKind::RuleChanged {
            board,
            rule,
            by,
            deleted,
            ..
        } => format!(
            "rule {}     {rule} on {board} by {by}",
            if *deleted { "gone" } else { "set " }
        ),
        EventKind::RuleFired { rule, task, .. } => format!("rule acted       {rule} on {task}"),
        EventKind::TagChanged {
            name,
            by,
            renamed_to,
            deleted,
            ..
        } => match (renamed_to, deleted) {
            (_, true) => format!("tag gone         {name} by {by}"),
            (Some(to), _) => format!("tag renamed      {name} → {to} by {by}"),
            _ => format!("tag set          {name} by {by}"),
        },
        EventKind::RoleChanged {
            role,
            by,
            deleted,
            tools,
            ..
        } => match (deleted, tools.as_deref()) {
            (true, _) => format!("role taken out   {role} by {by}"),
            (_, Some([])) => format!("role set         {role} by {by}, every tool"),
            (_, Some(tools)) => format!(
                "role set         {role} by {by}, tools {}",
                tools.join(", ")
            ),
            _ => format!("role set         {role} by {by}"),
        },
        EventKind::CrewSaved {
            revision,
            by,
            members,
            ..
        } => format!("team saved       revision {revision}, {members} member(s), by {by}"),
        EventKind::PlanChanged { plan, by, .. } => format!("plan written     {plan} by {by}"),
        EventKind::MemoryAdded { memory, by, .. } => format!("memory kept     {memory} by {by}"),
        EventKind::MemoryForgotten { memory, by, .. } => {
            format!("memory forgot   {memory} by {by}")
        }
        EventKind::MemoryRetired { memory, by, .. } => {
            format!("memory retired  {memory} by {by}")
        }
        EventKind::MemoryMirrored { added, removed, .. } => {
            format!("memory mirrored +{added} -{removed}")
        }
        EventKind::ProjectFileChanged {
            file, by, deleted, ..
        } => format!(
            "file {}     {file} by {by}",
            if *deleted { "gone" } else { "kept" }
        ),
        EventKind::WebhookFailed {
            name,
            kind,
            reason,
            dropped,
        } => format!("webhook failed   {name}: {kind} {reason}, {dropped} dropped"),
        EventKind::ProjectPaused {
            project,
            by,
            reason,
        } => format!("project paused   {} by {by}: {reason}", project.short()),
        EventKind::ProjectResumed { project, by } => {
            format!("project resumed  {} by {by}", project.short())
        }
        EventKind::AgentRestarted {
            agent,
            pid,
            attempt,
        } => format!(
            "agent restarted: {} (attempt {attempt}, pid {})",
            agent.short(),
            pid.map(|p| p.to_string()).unwrap_or_else(|| "-".to_owned())
        ),
        EventKind::LeaseWaiting {
            resource: key,
            requester,
            position,
        } => format!(
            "lease waiting    {} for {} (#{})",
            requester.short(),
            resource(key),
            position + 1
        ),
        EventKind::LeaseWaitEnded {
            resource: key,
            requester,
            outcome,
        } => format!(
            "lease wait ended {} for {} ({outcome:?})",
            requester.short(),
            resource(key)
        ),
        EventKind::LeaseDeadlock { cycle, victim } => format!(
            "lease deadlock   {}{}",
            cycle
                .iter()
                .map(|step| format!(
                    "{} waits for {} held by {}",
                    step.agent.short(),
                    resource(&step.resource),
                    step.held_by.short()
                ))
                .collect::<Vec<_>>()
                .join("; "),
            victim
                .as_ref()
                .map(|v| format!(
                    " (ended {}'s wait for {})",
                    v.agent.short(),
                    resource(&v.resource)
                ))
                .unwrap_or_default()
        ),
        EventKind::AgentRestoring { agent } => format!("restoring {}", agent.short()),
        EventKind::AgentRestored { agent, pid, stale } => format!(
            "agent restored: {} (pid {}){}",
            agent.short(),
            pid.map(|p| p.to_string()).unwrap_or_else(|| "-".to_owned()),
            if *stale > 0 {
                format!(", {stale} path(s) changed while it was down")
            } else {
                String::new()
            }
        ),
        EventKind::ContainerUpdated { agent } => format!("{agent} container state updated"),
        EventKind::ImageBuilt {
            build,
            engine,
            image_id,
        } => format!("{engine} built {image_id} ({build})"),
        EventKind::WorktreeCreated { agent, path } => {
            format!("{agent} created worktree {}", path.display())
        }
        EventKind::WorktreeWitnessed { agent, path } => {
            format!("{agent}'s worktree {} reports its commits", path.display())
        }
        EventKind::AuthorshipRecorded {
            agent,
            branch,
            commit,
            witness,
            ..
        } => format!(
            "authored         {} {} on {} ({})",
            agent.short(),
            commit.chars().take(8).collect::<String>(),
            branch.strip_prefix("refs/heads/").unwrap_or(branch),
            witness.as_str()
        ),
        EventKind::BranchMerged {
            agent,
            branch,
            target,
            commit,
        } => {
            let short: String = commit.chars().take(7).collect();
            format!("{branch} ({agent}) merged into {target} as {short}")
        }
        EventKind::Committed {
            agent,
            head,
            branch,
            files,
            pushed,
        } => {
            let short: String = head.chars().take(7).collect();
            format!(
                "{agent} committed {short}{} ({files} file{}){}",
                branch
                    .as_ref()
                    .map(|b| format!(" on {b}"))
                    .unwrap_or_default(),
                if *files == 1 { "" } else { "s" },
                if *pushed { ", pushed" } else { "" }
            )
        }
        EventKind::WorktreeCleanup {
            agent,
            path,
            worktree_removed,
            branch_removed,
            reason,
        } => format!(
            "{agent} cleanup {}: worktree removed={worktree_removed}, branch removed={branch_removed}{}",
            path.display(),
            reason
                .as_ref()
                .map(|r| format!(", {r}"))
                .unwrap_or_default()
        ),
        EventKind::WorktreeRemoved {
            by,
            path,
            branch,
            branch_removed,
            reason,
        } => format!(
            "{by} removed the worktree {}{}{}",
            path.display(),
            match (branch, branch_removed) {
                (Some(branch), true) => format!(" and its branch {branch}"),
                (Some(branch), false) => format!("; its branch {branch} stays"),
                (None, _) => String::new(),
            },
            reason
                .as_ref()
                .map(|r| format!(" ({r})"))
                .unwrap_or_default()
        ),
        EventKind::RepoCleaned {
            by,
            project_root,
            receipt_id,
            worktrees_removed,
            branches_deleted,
            exclude_cleaned,
            hook_cleaned,
            probes_removed,
            kept,
            ..
        } => {
            let mut parts = Vec::new();
            if !worktrees_removed.is_empty() {
                parts.push(format!(
                    "{} worktree{}",
                    worktrees_removed.len(),
                    if worktrees_removed.len() == 1 {
                        ""
                    } else {
                        "s"
                    }
                ));
            }
            if !branches_deleted.is_empty() {
                parts.push(format!(
                    "{} branch{}",
                    branches_deleted.len(),
                    if branches_deleted.len() == 1 {
                        ""
                    } else {
                        "es"
                    }
                ));
            }
            if *exclude_cleaned {
                parts.push("info/exclude".to_owned());
            }
            if *hook_cleaned {
                parts.push("witness hook".to_owned());
            }
            if *probes_removed > 0 {
                parts.push(format!(
                    "{probes_removed} probe{}",
                    if *probes_removed == 1 { "" } else { "s" }
                ));
            }
            let summary = if parts.is_empty() {
                "nothing to remove".to_owned()
            } else {
                format!("removed {}", parts.join(", "))
            };
            let stayed = if kept.is_empty() {
                String::new()
            } else {
                format!("; {} kept", kept.len())
            };
            format!(
                "{by} cleaned repository {} ({summary}{stayed}; receipt {receipt_id})",
                project_root.display()
            )
        }
        EventKind::IntegrationPrepared {
            agent,
            source_head,
            clean,
        } => format!("{agent} prepared integration of {source_head}, clean={clean}"),
        EventKind::AccessGranted { agent, grant } => {
            format!("{agent} received restricted access {grant}")
        }
        EventKind::AccessRevoked { grant } => format!("restricted access {grant} revoked"),
        EventKind::CheckpointSaved { agent, checkpoint } => {
            format!("{agent} saved checkpoint {checkpoint}")
        }
        EventKind::HandoffAccepted { agent, checkpoint } => {
            format!("{agent} accepted handoff {checkpoint}")
        }
        EventKind::HandoffSent { from, to, handoff } => match to {
            Some(to) => format!("{} handed off {handoff} to {}", from.short(), to.short()),
            None => format!("{} exported handoff {handoff}", from.short()),
        },
        EventKind::HandoffImported { agent, handoff } => {
            format!("{} imported handoff {handoff}", agent.short())
        }
        EventKind::LeaseTransferred { lease, from, to } => format!(
            "lease moved      {} {} from {} to {}",
            lease.id,
            resource(&lease.resource),
            from.short(),
            to.short()
        ),
        EventKind::ValidationStarted { agent, validation } => {
            format!("{agent} started validation {validation}")
        }
        EventKind::ValidationFinished {
            agent,
            validation,
            passed,
        } => format!("{agent} validation {validation} passed={passed}"),
        EventKind::ChannelOpened {
            channel,
            title,
            members,
            ..
        } => format!(
            "channel opened   {channel} on {title} ({} members)",
            members.len()
        ),
        EventKind::ChannelInvited { channel, by, agent } => {
            format!(
                "channel invited  {} by {} for {}",
                channel.as_str(),
                by.short(),
                agent.short()
            )
        }
        EventKind::ChannelJoined { channel, agent } => {
            format!("channel joined   {channel} by {}", agent.short())
        }
        EventKind::ChannelLeft { channel, agent } => {
            format!("channel left     {channel} by {}", agent.short())
        }
        EventKind::ConversationRead {
            reader,
            conversation,
            through,
        } => format!(
            "read             {} through {through} by {}",
            conversation,
            reader.short()
        ),
        EventKind::MessagesPruned { removed } => {
            format!("messages pruned  {removed} archived messages")
        }
        EventKind::TopicMessagesPruned { removed } => {
            format!("topics pruned    {removed} kept topic messages")
        }
        EventKind::TopicCursorsAdvanced { agent, cursors } => format!(
            "{agent} read {}",
            cursors
                .iter()
                .map(|cursor| format!("{} through seq:{}", cursor.topic, cursor.seq))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        EventKind::AgentsPruned { removed } => {
            format!("agents pruned    {removed} finished agents past retention")
        }
        EventKind::ChannelClosed {
            channel,
            resolution,
        } => match resolution {
            Some(reason) => format!("channel closed   {channel}: {reason}"),
            None => format!("channel closed   {channel}"),
        },
        EventKind::ChannelsPruned { channels } => {
            format!("channels pruned  {}", channels.len())
        }
        EventKind::ReviewSubmitted {
            channel,
            by,
            of,
            verdict,
        } => format!(
            "review           {} {verdict} on {} in {channel}",
            by.short(),
            of.short()
        ),
        EventKind::GateRunRecorded { run } => format!(
            "gate run         {} {} on {} at {}",
            run.report.mode,
            agentdocker_core::verification::outcome(&run.report).word(),
            run.report.branch.as_deref().unwrap_or("(no branch)"),
            run.report
                .start
                .head
                .as_deref()
                .map(|head| head.chars().take(8).collect::<String>())
                .unwrap_or_else(|| "unknown".to_owned())
        ),
        EventKind::CodeVerdictGiven {
            branch,
            head,
            by,
            verdict,
            findings,
            findings_presence,
            runtime,
            ..
        } => format!(
            "verdict          {} {verdict} on {branch} at {} ({}; {})",
            by.short(),
            head.chars().take(8).collect::<String>(),
            if runtime.is_empty() {
                "unknown"
            } else {
                runtime.as_str()
            },
            findings.said_as(*findings_presence)
        ),
        EventKind::CodeVerdictSuperseded {
            branch,
            verdict,
            was_by,
            by,
            reason,
            role,
            ..
        } => format!(
            "verdict          {} set aside {}'s {verdict} on {branch} ({}{})",
            by.short(),
            was_by.short(),
            reason.as_str(),
            role.as_deref()
                .map(|role| format!(", at the {role} gate"))
                .unwrap_or_default()
        ),
        EventKind::WatcherStarting => "watcher starting".to_owned(),
        EventKind::WatcherStarted => "watcher started".to_owned(),
        EventKind::WatcherUnavailable { reason } => format!("watcher unavailable ({reason})"),
        EventKind::RestrictedEndpointListening { socket } => {
            format!("container endpoint at {}", socket.display())
        }
        EventKind::RestrictedEndpointUnavailable { reason } => {
            format!("container endpoint off ({reason})")
        }
        EventKind::WatcherGap { reason } => {
            format!("watcher coverage gap: {reason}; verify content with stale")
        }
        EventKind::ReadsObserved { agent, paths } => {
            format!("{agent} observed {} paths", paths.len())
        }
        EventKind::AgentStale { agent, paths } => format!(
            "{agent} has stale context for {} paths; reread",
            paths.len()
        ),

        EventKind::InboxAcknowledged { agent, messages } => {
            format!("{agent} acknowledged {} messages", messages.len())
        }
        EventKind::MessagesCaughtUp { agent, messages } => format!(
            "{agent} opened after {} message(s) to everyone; queued for it",
            messages.len()
        ),
        EventKind::AgentDiscovered {
            pid,
            runtime,
            project,
            ..
        } => format!(
            "agent found      {runtime} pid {pid}{}; `agentdocker adopt {pid}` brings it in",
            project
                .as_ref()
                .map(|p| format!(" in {}", p.short()))
                .unwrap_or_default()
        ),
        EventKind::AgentVanished {
            pid,
            runtime,
            adopted,
            ..
        } => {
            if *adopted {
                format!("agent adopted    {runtime} pid {pid}")
            } else {
                format!("agent gone       {runtime} pid {pid}")
            }
        }
        EventKind::DiscoveryUnavailable { reason } => {
            format!("agent discovery unavailable: {reason}; previous snapshot retained")
        }
        EventKind::DiscoveryAvailable => "agent discovery available".into(),
        EventKind::AgentCreated {
            agent,
            name,
            project,
        } => {
            let project = project
                .as_ref()
                .map(|p| format!(" in {}", p.short()))
                .unwrap_or_default();
            format!("agent created    {} ({name}){project}", agent.short())
        }
        EventKind::AgentSessionBound { agent, session } => {
            format!("agent bound      {} to session {session}", agent.short())
        }
        EventKind::AgentModelStated {
            agent,
            provider,
            model,
        } => format!(
            "agent model      {} states {}/{}",
            agent.short(),
            crate::out::text::shown(provider.as_deref().unwrap_or("?")),
            crate::out::text::shown(model.as_deref().unwrap_or("?"))
        ),
        EventKind::AgentModelReported {
            agent, model, turn, ..
        } => format!(
            "agent model      {} reported {} for turn {}",
            agent.short(),
            crate::out::text::shown(model),
            crate::out::text::shown(turn)
        ),
        EventKind::AgentConversationMoved {
            agent,
            conversation,
        } => format!(
            "agent conversation {} now {}",
            agent.short(),
            crate::out::text::shown(conversation)
        ),
        EventKind::AgentStandbySet {
            agent,
            bound_secs,
            by,
            ..
        } => match bound_secs {
            0 => format!("agent standby    {} off, by {by}", agent.short()),
            bound => format!(
                "agent standby    {} up to {}, by {by}",
                agent.short(),
                span_secs(*bound)
            ),
        },
        EventKind::AgentStandingBy { agent, until } => format!(
            "agent standing by {} until {}",
            agent.short(),
            until.format("%H:%M:%S")
        ),
        EventKind::AgentStandbyEnded { agent, reason } => format!(
            "agent standby    {} ended: {}",
            agent.short(),
            reason.word()
        ),
        EventKind::LaunchGrantExpired {
            project,
            role,
            pid,
            reason,
        } => {
            let what = role.as_deref().unwrap_or("standby");
            let where_text = project
                .as_ref()
                .map(|p| format!(" in {p}"))
                .unwrap_or_default();
            format!(
                "launch grant     {what}{where_text} pid {pid} expired: {}",
                reason.word()
            )
        }
        EventKind::AgentThreadLearned {
            agent,
            role,
            parent,
        } => {
            let role = role
                .as_deref()
                .map(|role| format!(" as {role}"))
                .unwrap_or_default();
            let parent = parent
                .as_ref()
                .map(|parent| match &parent.agent {
                    Some(agent) => format!(", spawned by {}", agent.short()),
                    None => format!(", spawned by thread {}", short(&parent.thread)),
                })
                .unwrap_or_else(|| ", a root thread".to_owned());
            format!("thread learned   {}{role}{parent}", agent.short())
        }
        EventKind::HumanLocationChanged { agent, workdir, .. } => {
            format!(
                "human moved      {} to {}",
                agent.short(),
                workdir.display()
            )
        }
        EventKind::AgentStarted { agent, pid } => {
            let pid = pid.map(|p| format!(" pid {p}")).unwrap_or_default();
            format!("agent started    {}{pid}", agent.short())
        }
        EventKind::AgentStopping { agent, force } => {
            format!("agent stopping   {} force={force}", agent.short())
        }
        EventKind::AgentExited {
            agent,
            status,
            ending,
        } => match ending.filter(|e| *e != agentdocker_core::RunEnd::Unknown) {
            Some(ending) => format!(
                "agent exited     {} {status}, {}",
                agent.short(),
                ending.words()
            ),
            None => format!("agent exited     {} {status}", agent.short()),
        },
        EventKind::AgentOutputFailed { agent, reason } => {
            format!("agent log incomplete {}: {reason}", agent.short())
        }
        EventKind::AgentRemoved { agent } => format!("agent removed    {}", agent.short()),
        EventKind::QuestionOpened {
            question,
            expires_at,
        } => {
            format!("question opened  {question} until {expires_at}")
        }
        EventKind::AnswerRouted {
            question,
            answer,
            route,
        } => format!(
            "answer routed    {} for {} via {}",
            answer.as_str(),
            question.as_str(),
            match route {
                agentdocker_core::AnswerRoute::ToolResult => "the waiting ask",
                agentdocker_core::AnswerRoute::Queue => "the queue",
            }
        ),
        EventKind::QuestionClosed {
            question,
            answer,
            reason,
        } => format!(
            // An answer is said by its message, whatever the reason; an
            // ending with no recorded reason says so.
            "question {question} {}",
            agentdocker_core::QuestionEnding::of(answer.as_ref(), *reason).words()
        ),
        EventKind::MessageHeld {
            message,
            question,
            from,
            to,
            rule,
        } => format!(
            "message held     {message} {} → {to} for you as question {question} ({rule})",
            short(from)
        ),
        EventKind::HeldMessageReleased {
            message,
            question,
            by,
        } => format!(
            "message released {message} from question {question} by {}",
            short(by)
        ),
        EventKind::HeldMessageDropped {
            message,
            question,
            by,
        } => format!(
            "message dropped  {message} from question {question} by {}",
            short(by)
        ),
        EventKind::MessageSent {
            message,
            from,
            to,
            kind,
        } => {
            format!("message sent     {message} {} → {to} [{kind}]", short(from))
        }
        EventKind::LeaseClaimed { lease } => format!(
            "lease claimed    {} {} {} by {}",
            lease.id,
            lease.mode,
            resource(&lease.resource),
            lease.holder.short()
        ),
        EventKind::LeaseRenewed { lease } => format!(
            "lease renewed    {} {} by {}",
            lease.id,
            resource(&lease.resource),
            lease.holder.short()
        ),
        EventKind::LeaseReleased { lease } => format!(
            "lease released   {} {} by {}",
            lease.id,
            resource(&lease.resource),
            lease.holder.short()
        ),
        EventKind::LeaseExpired { lease } => format!(
            "lease expired    {} {} held by {}",
            lease.id,
            resource(&lease.resource),
            lease.holder.short()
        ),
        EventKind::LeaseConflict {
            resource,
            requester,
            held_by,
        } => {
            let holders: Vec<&str> = held_by.iter().map(|h| h.short()).collect();
            format!(
                "lease conflict   {} wanted by {} held by {}",
                self::resource(resource),
                requester.short(),
                holders.join(", ")
            )
        }
        EventKind::ReleaseRequested { request } => format!(
            "release asked    {} of {} by {} ({})",
            resource(&request.resource),
            request.holder.short(),
            request.requester.short(),
            request.message
        ),
        EventKind::ReleaseAnswered { request } => {
            let answer = request.answer.as_ref();
            format!(
                "release {:<8} {} by {} for {} ({})",
                if answer.is_some_and(|a| a.accepted) {
                    "granted"
                } else {
                    "declined"
                },
                resource(&request.resource),
                request.holder.short(),
                request.requester.short(),
                request.message
            )
        }
        EventKind::ReleaseRequestExpired { request } => format!(
            "release expired  {} of {} by {} ({}): no answer in a day",
            resource(&request.resource),
            request.holder.short(),
            request.requester.short(),
            request.message
        ),
        EventKind::ProjectDiscovered { project } => format!(
            "project found    {} {} ({})",
            project.id().short(),
            project.root.display(),
            project.name()
        ),
        EventKind::FileChanged { change } => {
            let by = change
                .by
                .agent()
                .map_or_else(|| "external".to_owned(), |a| a.short().to_owned());
            format!(
                "file {:<9} {} by {by} [{}]",
                change.kind.to_string(),
                change.path.display(),
                change.project.short()
            )
        }
        EventKind::JournalAppended { entry } => format!(
            "journal          {} #{} {}",
            entry.project.short(),
            entry.seq,
            entry.line()
        ),
        EventKind::JournalRead {
            reader,
            project,
            seq,
        } => format!(
            "journal read     {} by {} up to #{seq}",
            project.short(),
            reader.get(..12).unwrap_or(reader)
        ),
        EventKind::JournalPruned {
            project,
            before_seq,
            removed,
            reason,
        } => format!(
            "journal pruned   {} below #{before_seq}: {removed} entries ({reason})",
            project.short()
        ),
        EventKind::AgentOwnerReattached { agent, owner_pid } => {
            format!("owner reattached {} (owner pid {owner_pid})", agent.short())
        }
        EventKind::AgentRestartCleared { agent, previous } => match previous {
            Some(previous) => format!(
                "restart cleared  {} (was {})",
                agent.short(),
                previous.describe()
            ),
            None => format!("restart cleared  {}", agent.short()),
        },
        EventKind::AgentRestartsExhausted {
            agent,
            attempts,
            policy,
        } => format!(
            "restarts given up {} ({}, {attempts} restarts)",
            agent.short(),
            policy.describe()
        ),
        EventKind::AgentRestartChanged { agent, view, .. } => match view {
            Some(view) => format!(
                "restart          {} {}",
                agent.short(),
                view.words(chrono::Utc::now())
            ),
            None => format!("restart          {} none pending", agent.short()),
        },
        EventKind::AgentRestoreCleared { agent } => {
            format!("restore cleared  {}", agent.short())
        }
        EventKind::AgentInputDropped { agent, reason } => {
            format!("input dropped    {} {reason}", agent.short())
        }
        EventKind::AgentOwnerLost { agent, reason } => {
            format!("owner lost       {} {reason}", agent.short())
        }
        EventKind::CheckpointsPruned { checkpoints } => {
            format!("checkpoints pruned {}", checkpoints.len())
        }
        EventKind::AgentVcsChanged { agent, vcs } => {
            format!("checkout moved   {} {}", agent.short(), vcs.describe())
        }
        EventKind::AgentTeamChanged { agent, team } => format!(
            "team changed     {} {}",
            agent.short(),
            team.as_ref()
                .map_or_else(|| "no team".to_owned(), |t| t.describe())
        ),
        EventKind::DaemonStopPrepared {
            running,
            managed,
            hold_secs,
            ..
        } => format!(
            "daemon ready to stop for {hold_secs}s  ({running} sessions running, {managed} supervised)"
        ),
        EventKind::DaemonStopCancelled => "daemon stop cancelled".to_owned(),
        EventKind::DaemonStopping { reason } => format!("daemon stopping  ({reason})"),
        EventKind::DaemonTransferOffered {
            transfer,
            successor_pid,
        } => format!(
            "transfer offered {} to pid {successor_pid}",
            short(transfer)
        ),
        EventKind::DaemonTransferReaddressed {
            transfer,
            successor_pid,
        } => format!(
            "transfer {} now addressed to pid {successor_pid}",
            short(transfer)
        ),
        EventKind::DaemonTransferAccepted { transfer } => {
            format!("transfer accepted {}", short(transfer))
        }
        EventKind::DaemonTransferAborted { transfer, reason } => {
            format!("transfer aborted {} {reason}", short(transfer))
        }
        // A newer daemon than this CLI. Saying so beats a blank line,
        // and beats refusing to print the rest of the stream.
        EventKind::AgentReconciled {
            canonical, retired, ..
        } => {
            format!("reconciled {} into {}", retired.short(), canonical.short())
        }
        EventKind::SessionRelaunched { agent, session, .. } => {
            format!("session relaunched {} ({session})", agent.short())
        }
        EventKind::UsageRecorded {
            generation,
            samples,
            gaps,
        } => format!(
            "usage recorded   generation {generation}: {samples} sample(s){}",
            if *gaps > 0 {
                format!(", {gaps} gap(s)")
            } else {
                String::new()
            }
        ),
        EventKind::UsageReconciled { agent, samples } => {
            format!("usage reconciled {} {samples} sample(s)", agent.short())
        }
        EventKind::UsageJoined { priced, folded } => {
            format!("usage joined     {priced} priced, {folded} counted twice now once")
        }
        EventKind::UsageEmissionRecorded { agent, emission } => {
            format!(
                "output counted  {} {} bytes ({:?})",
                agent.short(),
                emission.bytes,
                emission.channel
            )
        }
        EventKind::Unknown => "(an event this version does not know)".to_owned(),
    };
    format!("{}  {}", clock(event.at), single_line(&body))
}

/// Escape control characters so untrusted metadata cannot create terminal commands or extra rows.
/// One line of `text`: every control character spelled out, so nothing
/// read from a log or a provider can break a row or move the cursor.
pub(crate) fn single_line(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            if c.is_control() {
                c.escape_default().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}

/// One `seed_build` directory's line under `worktree-create`: `target:
/// cloned`, `node_modules: skipped (the source checkout has no such
/// directory)`.
pub fn seeded(seed: &agentdocker_core::seed::Seeded) -> String {
    match &seed.note {
        Some(note) => format!("{}: {} ({note})", seed.dir, seed.outcome),
        None => format!("{}: {}", seed.dir, seed.outcome),
    }
}

/// A token count as the report knows it: the sum when every sample in
/// the row said, the sum marked `~` when some did not, `—` when none
/// did. A number never stands where the report has none.
pub fn counter(report: &agentdocker_core::usage::CounterReport) -> String {
    use agentdocker_core::usage::Coverage;
    match (report.sum, report.coverage) {
        (None, _) | (_, Coverage::Unknown) => "—".to_owned(),
        (Some(sum), Coverage::Complete) => thousands(sum),
        (Some(sum), Coverage::Partial) => format!("{}~", thousands(sum)),
    }
}

/// The provider-reported estimated cost as the report knows it: the sum
/// when every sample in the row carried one, marked `~` when some did not
/// (transcripts carry none; telemetry events do), `—` when none did.
pub fn cost(report: &agentdocker_core::usage::CounterReport) -> String {
    use agentdocker_core::usage::{Coverage, dollars};
    match (report.sum, report.coverage) {
        (None, _) | (_, Coverage::Unknown) => "—".to_owned(),
        (Some(sum), Coverage::Complete) => dollars(sum),
        (Some(sum), Coverage::Partial) => format!("{}~", dollars(sum)),
    }
}

/// Where the telemetry receiver stands, when one is configured: the
/// address it takes Claude Code's events on, or why it takes none.
fn telemetry_line(collection: &agentdocker_core::usage::report::Collection) -> Option<String> {
    match (&collection.otlp_listen, &collection.otlp_error) {
        (Some(address), _) => Some(format!(
            "Telemetry: taking Claude Code's events on {address}"
        )),
        (None, Some(reason)) => Some(format!("Telemetry: not listening: {reason}")),
        (None, None) => None,
    }
}

/// Where collection stands, in a line: its phase in core's word (the one
/// the app's chip says), how far it has got, and over how many roots.
fn collection_line(
    collection: &agentdocker_core::usage::report::Collection,
    now: DateTime<Utc>,
) -> String {
    use agentdocker_core::usage::report::CollectionPhase;
    let phase = collection.phase();
    let progress = match phase {
        CollectionPhase::Reading { files: Some(files) } => format!(", {files} file(s) to read"),
        CollectionPhase::CaughtUp { at: Some(at) } => format!(" {}", journal::ago(now, at)),
        _ => String::new(),
    };
    let roots = match collection.scope.roots.len() {
        0 => String::new(),
        roots => format!(" ({roots} root(s))"),
    };
    format!("Collection: {}{progress}{roots}", phase.word())
}

/// The share of input read from the cache, `87%`, or `—` when the row
/// cannot say.
fn cache_share(percent: Option<u8>) -> String {
    percent.map_or_else(|| "—".to_owned(), |p| format!("{p}%"))
}

/// One line for a card's usage to date: its price, its tokens, how
/// many responses and the share of input read from cache.
pub fn card_usage(row: &agentdocker_core::usage::report::Row) -> String {
    let mut line = format!(
        "cost to date {} ({} in, {} out; {} response(s)",
        cost(&row.cost_usd_micros),
        counter(&row.counters.input_tokens),
        counter(&row.counters.output_tokens),
        thousands(row.samples)
    );
    if let Some(percent) = row.cache_read_share_percent {
        line.push_str(&format!("; {percent}% of input from cache"));
    }
    line.push(')');
    line
}

/// What EST. COST is and is not, under a table that shows it.
pub const ESTIMATE_NOTE: &str = "EST. COST is your own price table in agentd.toml applied to the tokens reported: an estimate, not the cost the provider reported (COST), and not a bill";

/// A row's estimate from the person's price table: `$1.23`, marked `~`
/// when some of its usage had no price or some samples did not say, `—`
/// when no price matched or nothing priced was reported. Never the
/// reported cost, which [`cost`] shows.
pub fn estimate(report: Option<&agentdocker_core::usage::price::CostReport>) -> String {
    report.map_or_else(|| "—".to_owned(), |estimate| estimate.label())
}

/// Each agent's tokens over a usage report grouped by agent, as `ps`
/// cells keyed by agent id.
pub fn tokens_by_agent(
    report: &agentdocker_core::usage::report::Report,
) -> std::collections::HashMap<String, String> {
    report
        .tokens()
        .into_iter()
        .map(|(agent, tokens)| (agent, tokens.label()))
        .collect()
}

pub use agentdocker_core::usage::thousands;

/// A usage row's first column: the agent or project by name when it is
/// still known, else its ID (history outlives the registry), and
/// `(unattributed)` for usage no session could be matched to.
/// Whether a row's figures are the provider's own per-response counts.
fn usage_source(source: Option<agentdocker_core::usage::UsageSource>) -> &'static str {
    use agentdocker_core::usage::UsageSource;
    match source {
        Some(UsageSource::Exact) => "exact",
        Some(UsageSource::Estimated) => "estimated",
        None => "—",
    }
}

fn usage_key(key: Option<&str>, names: &std::collections::HashMap<String, String>) -> String {
    match key {
        None => "(unattributed)".to_owned(),
        Some(id) => names.get(id).cloned().unwrap_or_else(|| id.to_owned()),
    }
}

/// Each agent a message was queued for and where it stands, in the order
/// it was queued; a message nobody was followed for says so.
pub fn delivery(recipients: &[agentdocker_core::delivery::Recipient]) {
    if recipients.is_empty() {
        println!(
            "No recipients recorded: only your own messages are followed, and only from this version on."
        );
        return;
    }
    let rows: Vec<Vec<String>> = recipients
        .iter()
        .map(|r| {
            vec![
                r.name.clone().unwrap_or_else(|| r.agent.to_string()),
                r.state.label().to_owned(),
                ago(r.queued_at),
                r.taken_at.map(ago).unwrap_or_else(|| "-".to_owned()),
            ]
        })
        .collect();
    table(&["AGENT", "WHERE IT STANDS", "QUEUED", "TAKEN"], &rows);
}

/// The command a branch that is ready is merged with, as the review's
/// hint prints it. A function so that a test can hold it to a command the
/// CLI has: it named `agentdocker merge`, which never existed.
pub fn merge_hint(agent: impl std::fmt::Display, head: &str) -> String {
    format!("agentdocker merge-branch {agent} --head {head}")
}

/// An agent's branch against the main checkout's: what it brings, and
/// what stops a merge now, then the diff when asked.
pub fn review(review: &agentdocker_core::review::Review, patch: bool) {
    let target = review
        .target
        .clone()
        .unwrap_or_else(|| "(no branch)".to_owned());
    let branch = review
        .branch
        .clone()
        .unwrap_or_else(|| "(detached)".to_owned());
    let (added, removed) = review.totals();
    println!(
        "{branch} into {target}: {} commit{} · {} file{} · +{added} -{removed}",
        review.commits.len(),
        if review.commits.len() == 1 { "" } else { "s" },
        review.files.len(),
        if review.files.len() == 1 { "" } else { "s" },
    );
    if let Some(head) = &review.head {
        println!("head {head}");
    }
    for commit in &review.commits {
        println!(
            "  {} {}",
            commit.sha.chars().take(7).collect::<String>(),
            commit.subject
        );
    }
    for file in &review.files {
        let counts = match (file.added, file.removed) {
            (Some(a), Some(r)) => format!("+{a} -{r}"),
            _ => "binary".to_owned(),
        };
        println!("  {} {}  {counts}", file.status, file.path);
    }
    let blockers = review.blockers();
    if blockers.is_empty() {
        println!(
            "Ready to merge: `{}`",
            merge_hint(&review.agent, review.head.as_deref().unwrap_or_default())
        );
    } else {
        for blocker in blockers {
            println!("not ready: {}", blocker.label(&target));
        }
    }
    if patch {
        println!();
        print!("{}", review.patch);
        if review.truncated {
            println!("(diff cut short; the file list above is complete)");
        }
    }
}

/// The table of a usage report and, under it, what the totals cover:
/// the range actually answered, retention, gaps, whether collection is
/// on and where it stands, and the overhead — never zero when it is
/// simply not measured.
pub fn usage_report(
    report: &agentdocker_core::usage::report::Report,
    names: &std::collections::HashMap<String, String>,
) {
    use agentdocker_core::usage::report::{CollectionPhase, Group};
    let key = match report.by {
        Group::Agent => "AGENT",
        Group::Model => "MODEL",
        Group::Provider => "PROVIDER",
        Group::Project => "PROJECT",
        Group::Hour => "HOUR",
        Group::Card => "CARD",
        Group::Role => "ROLE",
    };
    let collection = &report.coverage.collection;
    let off = collection.phase() == CollectionPhase::Off;
    if report.rows.is_empty() {
        // With the receiver taking events, collection being off is not why
        // there is nothing to show.
        if off && collection.otlp_listen.is_none() {
            println!(
                "Collection is off. Enable it in agentd.toml ([usage] enabled = true) to read the providers' local usage logs. Existing totals remain available."
            );
        } else {
            println!("No usage in this range.");
        }
    } else {
        // The cost column only when some row has a price: the person's
        // own price table applied to the tokens reported, not a bill.
        let priced = report.priced();
        let rows: Vec<Vec<String>> = report
            .rows
            .iter()
            .map(|row| {
                let mut cells = vec![
                    usage_key(row.key.as_deref(), names),
                    thousands(row.samples),
                    counter(&row.counters.input_tokens),
                    counter(&row.counters.cache_read_input_tokens),
                    cache_share(row.cache_read_share_percent),
                    counter(&row.counters.cache_write_input_tokens),
                    counter(&row.counters.output_tokens),
                    counter(&row.counters.reasoning_output_tokens),
                    usage_source(row.usage_source).to_owned(),
                    cost(&row.cost_usd_micros),
                ];
                if priced {
                    cells.push(estimate(row.estimated_cost.as_ref()));
                }
                cells
            })
            .collect();
        let mut headers = vec![
            key,
            "SAMPLES",
            "INPUT",
            "CACHE READ",
            "CACHED",
            "CACHE WRITE",
            "OUTPUT",
            "REASONING",
            "FIGURES",
            "COST",
        ];
        if priced {
            headers.push("EST. COST");
        }
        table(&headers, &rows);
        println!(
            "~ some samples did not say; — none did; CACHED is cache reads over input; FIGURES: exact are the provider's own per-response counts, estimated has differences between its running totals in it; COST is the provider-reported estimated cost"
        );
        if priced {
            println!("{ESTIMATE_NOTE}");
        }
    }
    println!(
        "Range {} to {}{}{}; retained since {}{}",
        report
            .effective_since
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        report
            .effective_until
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        if report.coverage.includes_current_hour {
            " (the current hour is still filling)"
        } else {
            ""
        },
        if report.coverage.future_until_clamped {
            ", until clamped to now"
        } else {
            ""
        },
        report
            .coverage
            .retained_since
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        if report.coverage.history_truncated {
            "; older history is gone"
        } else {
            ""
        },
    );
    if report.coverage.source_gaps > 0 {
        println!(
            "{} gap(s) in the sources: totals are lower bounds",
            report.coverage.source_gaps
        );
    }
    if let Some(tracking) = &report.coverage.tracking {
        println!(
            "Tracking: {} of {} bytes; SQLite files also contain indexes and other state",
            tracking.logical_bytes, tracking.capacity_bytes
        );
        if tracking.capacity_gap {
            println!(
                "Tracking reached its storage limit: some records were not counted. Prior dedupe evidence was preserved; totals remain lower bounds."
            );
        }
    }
    println!("{}", collection_line(collection, Utc::now()));
    if let Some(note) = collection.phase().note() {
        println!("{note}");
    }
    if let Some(line) = telemetry_line(collection) {
        println!("{line}");
    }
    let overhead = &report.overhead;
    let overhead_line = match (&overhead.estimated_tokens, overhead.injected_bytes) {
        (Some(estimate), _) => format!(
            "Overhead: about {} tokens injected by AgentDocker ({} {}), from {} known event(s)",
            thousands(estimate.value),
            estimate.algorithm,
            estimate.version,
            overhead.known_events
        ),
        (None, Some(bytes)) => format!(
            "Overhead: {} bytes injected by AgentDocker over {} known event(s); tokens not estimated",
            thousands(bytes),
            overhead.known_events
        ),
        (None, None) => "Overhead: not measured yet".to_owned(),
    };
    println!("{overhead_line}{}", overhead.coverage_suffix());
}

/// Readiness is separate from queue acceptance; keep stdout stable for scripts.
pub fn send_readiness(readiness: &agentdocker_core::SendReadiness) {
    if readiness.needs_attention == 0 {
        return;
    }
    eprintln!(
        "{} session(s) need input attention:",
        readiness.needs_attention
    );
    for recipient in &readiness.details {
        recipient_readiness(recipient);
    }
    if readiness.omitted() > 0 {
        eprintln!(
            "  {} more; inspect sessions with agentdocker ps --input-details.",
            readiness.omitted()
        );
    }
}

pub fn recipient_readiness(recipient: &agentdocker_core::RecipientReadiness) {
    for line in recipient_lines(recipient) {
        eprintln!("{line}");
    }
}

/// A recipient that needs attention, as `send` and `ps --input-details`
/// print it: who and where it stands, then the one fix in full — the
/// decision's own words (`agentdocker_core::readiness`).
pub fn recipient_lines(recipient: &agentdocker_core::RecipientReadiness) -> [String; 2] {
    [
        format!(
            "  {} ({}): {}",
            recipient.name,
            recipient.agent.short(),
            recipient.label()
        ),
        format!("    {}", recipient.guidance()),
    ]
}

/// A browser extension as an app of the browser's: "Claude in Chrome
/// 1.0.93", with the profile when the browser has more than one.
pub fn extension(extension: &agentdocker_core::runtime::InstalledExtension) -> String {
    let mut text = format!("{} in {}", extension.label, extension.browser);
    if let Some(profile) = &extension.profile {
        text.push_str(&format!(" ({profile})"));
    }
    if let Some(version) = &extension.version {
        text.push(' ');
        text.push_str(version);
    }
    text
}

/// What the runtimes listing says under a browser extension, so that
/// nobody waits for a session that cannot appear.
pub fn in_browser_note(labels: &[&str]) -> String {
    format!(
        "{} {} installed in the browser. {}",
        labels.join(" and "),
        if labels.len() == 1 { "is" } else { "are" },
        agentdocker_core::runtime::IN_BROWSER,
    )
}

/// A rule in a line: `into Review → comment`, by lane slug.
pub fn rule_line(rule: &agentdocker_core::Rule) -> String {
    use agentdocker_core::{RuleAction, Trigger};
    let when = match &rule.trigger {
        Trigger::Enter { lane } => format!("into {lane}"),
        Trigger::Idle { lane, days } => format!("{lane} for {days}d"),
    };
    let what = match &rule.action {
        RuleAction::Comment { text } => format!("comment \"{text}\""),
        RuleAction::Move { lane } => format!("move to {lane}"),
        RuleAction::Archive => "archive".to_owned(),
        RuleAction::Start { runtime, max, .. } => format!("start {runtime} (at most {max})"),
    };
    format!("{when} → {what}")
}

/// The columns of `webhook deliveries`.
pub const WEBHOOK_ATTEMPT_HEADERS: &[&str] = &[
    "AT", "SEQ", "EVENT", "TRY", "RESULT", "ANSWER", "TOOK", "NEXT", "DELIVERY",
];

/// One delivery attempt as a row: when, which event, which attempt, what
/// came of it, the status code or a word for why there was none, how long
/// it took, when the next attempt is due, and the delivery's short id.
pub fn webhook_attempt_row(attempt: &agentdocker_core::WebhookAttempt) -> Vec<String> {
    let answer = match (attempt.status, attempt.error.as_deref()) {
        (Some(status), _) => status.to_string(),
        (None, Some(error)) => error.to_owned(),
        (None, None) => "-".to_owned(),
    };
    vec![
        attempt
            .at
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
        attempt.seq.to_string(),
        attempt.event.clone(),
        attempt.attempt.to_string(),
        attempt.result.as_str().replace('_', " "),
        answer,
        format!("{}ms", attempt.duration_ms),
        attempt.next_retry.map_or_else(|| "-".to_owned(), clock),
        short(&attempt.delivery).to_owned(),
    ]
}

#[cfg(test)]
mod tests {

    /// A closing says its ending: an answer by its message, whatever its
    /// reason, and an unanswered close with no recorded reason says so.
    #[test]
    fn a_question_closing_says_its_ending() {
        use agentdocker_core::{CloseReason, Event, EventKind};
        let line = |answer: Option<&str>, reason| {
            super::event_line(&Event::new(
                EventKind::QuestionClosed {
                    question: "q1".to_owned().into(),
                    answer: answer.map(|id| id.to_owned().into()),
                    reason,
                },
                chrono::Utc::now(),
            ))
        };
        assert!(line(Some("m1"), None).ends_with("question q1 answered by message m1"));
        assert!(
            line(Some("m1"), Some(CloseReason::Expired))
                .ends_with("question q1 answered by message m1")
        );
        assert!(
            line(Some("m1"), Some(CloseReason::Default))
                .ends_with("question q1 answered by message m1 (its default)")
        );
        assert!(line(None, None).ends_with("question q1 closed; reason unknown"));
        assert!(
            line(None, Some(CloseReason::Unknown)).ends_with("question q1 closed; reason unknown")
        );
        assert!(
            line(None, Some(CloseReason::Withdrawn))
                .ends_with("question q1 closed; withdrawn as stale")
        );
        assert!(
            line(None, Some(CloseReason::Dropped))
                .ends_with("question q1 closed; its held message was dropped")
        );
    }
    /// `questions` prints a typed question's options as rows under its
    /// words, with the Other line, on separators of its own: a control
    /// character in the words, a label or a description is escaped, never
    /// a row.
    #[test]
    fn a_question_line_lists_its_options_and_escapes_what_they_carry() {
        use agentdocker_core::{Destination, MessageId, Question, QuestionForm, QuestionOption};
        use chrono::Utc;
        let question = Question {
            id: MessageId::from("q".to_owned()),
            from: "asker".into(),
            to: Destination::Agent("human".into()),
            text: "Which\ntheme?".into(),
            presentation: None,
            asked_at: Utc::now(),
            expires_at: Utc::now() + chrono::Duration::minutes(5),
            form: QuestionForm {
                options: vec![
                    QuestionOption {
                        label: "Blue\nRed".into(),
                        description: "the current\ntheme".into(),
                    },
                    QuestionOption {
                        label: "Green".into(),
                        description: String::new(),
                    },
                ],
                ..QuestionForm::default()
            },
            stale_since: None,
        };
        let line = super::question_line(&question);
        let rows: Vec<&str> = line.split('\n').collect();
        assert_eq!(rows.len(), 5, "{line}");
        assert!(rows[0].ends_with("Which\\ntheme?"), "{line}");
        assert_eq!(rows[1], "    Choose one, by number or label:");
        assert_eq!(rows[2], "    1. Blue\\nRed — the current\\ntheme");
        assert_eq!(rows[3], "    2. Green");
        assert_eq!(rows[4], "    Other: answer in your own words.");
        let mut strict = question;
        strict.form.allow_other = false;
        strict.form.multi_select = true;
        let rows: Vec<String> = super::question_line(&strict)
            .split('\n')
            .map(str::to_owned)
            .collect();
        assert_eq!(rows.len(), 4, "no Other line");
        assert!(
            rows[1].starts_with("    Choose any that apply")
                && rows[1].contains("a text answer is one choice"),
            "{}",
            rows[1]
        );
    }

    /// `ask`'s flags make the question form: an option is a label with an
    /// optional description after a colon, the kind and the stale action
    /// are their wire spellings, and a spelling outside them is refused.
    #[test]
    fn ask_flags_make_a_question_form() {
        use agentdocker_core::{QuestionKind, StaleAction};
        let form = super::question_form(
            "permission",
            &["Blue: the current theme".to_owned(), "Green".to_owned()],
            true,
            false,
            Some(60),
            Some("answer:Green"),
        )
        .unwrap();
        assert_eq!(form.kind, QuestionKind::Permission);
        assert_eq!(form.options[0].label, "Blue");
        assert_eq!(form.options[0].description, "the current theme");
        assert_eq!(form.options[1].label, "Green");
        assert_eq!(form.options[1].description, "");
        assert!(form.multi_select);
        assert!(!form.allow_other);
        assert_eq!(form.stale_after_secs, Some(60));
        assert_eq!(
            form.stale_action,
            StaleAction::AnswerDefault {
                label: "Green".into()
            }
        );
        assert!(super::question_form("prompt", &[], false, true, None, None).is_err());
        assert!(super::question_form("question", &[], false, true, Some(1), Some("drop")).is_err());
        assert!(
            super::question_form("question", &[], false, true, None, None)
                .unwrap()
                .is_plain()
        );
    }

    /// Each seed is one line: the directory, what became of it, and why
    /// when there is a reason.
    #[test]
    fn a_seed_line_names_the_directory_its_outcome_and_any_reason() {
        use agentdocker_core::seed::{Outcome, Seeded};
        let line = |dir: &str, outcome, note: Option<&str>| {
            super::seeded(&Seeded {
                dir: dir.into(),
                outcome,
                note: note.map(str::to_owned),
            })
        };
        assert_eq!(line("target", Outcome::Cloned, None), "target: cloned");
        assert_eq!(
            line("node_modules", Outcome::Skipped, Some("not there")),
            "node_modules: skipped (not there)"
        );
    }

    /// A delivery attempt reads as one row: the status code when the
    /// receiver answered, the word for why when it did not, a dash for a
    /// retry that is not due, and the delivery's short id.
    #[test]
    fn a_webhook_attempt_is_one_row() {
        use agentdocker_core::{AttemptResult, WebhookAttempt};
        let at = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let mut attempt = WebhookAttempt {
            webhook: "team".into(),
            delivery: "0123456789abcdef0123456789abcdef".into(),
            seq: 41,
            event: "question_opened".into(),
            attempt: 2,
            at,
            duration_ms: 87,
            result: AttemptResult::Retrying,
            status: Some(503),
            error: None,
            next_retry: Some(at + chrono::Duration::seconds(5)),
        };
        let row = super::webhook_attempt_row(&attempt);
        assert_eq!(row.len(), super::WEBHOOK_ATTEMPT_HEADERS.len());
        assert_eq!(
            row[1..],
            [
                "41",
                "question_opened",
                "2",
                "retrying",
                "503",
                "87ms",
                super::clock(at + chrono::Duration::seconds(5)).as_str(),
                "0123456789ab"
            ]
        );
        attempt.status = None;
        attempt.error = Some("timeout".into());
        attempt.result = AttemptResult::GaveUp;
        attempt.next_retry = None;
        let row = super::webhook_attempt_row(&attempt);
        assert_eq!(
            (row[4].as_str(), row[5].as_str(), row[7].as_str()),
            ("gave up", "timeout", "-")
        );
    }

    /// A count shows as the report knows it: whole, marked partial, or
    /// a dash — a dash and not a zero when no sample said. Overhead that
    /// was not measured is said so, never shown as nothing.
    #[test]
    fn usage_counts_show_their_coverage_and_never_invent_a_zero() {
        use agentdocker_core::usage::{CounterReport, Coverage};
        let report = |sum: Option<u64>, coverage| CounterReport {
            sum,
            known_samples: sum.map_or(0, |_| 1),
            coverage,
        };
        assert_eq!(
            super::counter(&report(Some(1_234_567), Coverage::Complete)),
            "1,234,567"
        );
        assert_eq!(
            super::counter(&report(Some(900), Coverage::Partial)),
            "900~"
        );
        assert_eq!(super::counter(&report(None, Coverage::Unknown)), "—");
        assert_eq!(super::counter(&report(Some(0), Coverage::Unknown)), "—");
        assert_eq!(super::thousands(0), "0");
        assert_eq!(super::thousands(999), "999");
        assert_eq!(super::thousands(1_000), "1,000");
        assert_eq!(super::thousands(10_000_000), "10,000,000");
        use agentdocker_core::usage::price::CostReport;
        assert_eq!(
            super::estimate(None),
            "—",
            "no price matched: no estimate, not zero"
        );
        assert_eq!(
            super::estimate(Some(&CostReport {
                micro_usd: Some(2_145_000),
                coverage: Coverage::Complete
            })),
            "$2.15"
        );
        assert_eq!(
            super::estimate(Some(&CostReport {
                micro_usd: Some(2_145_000),
                coverage: Coverage::Partial
            })),
            "$2.15~"
        );
        assert_eq!(
            super::estimate(Some(&CostReport {
                micro_usd: None,
                coverage: Coverage::Unknown
            })),
            "—"
        );
    }

    /// A price shows as dollars with the counters' coverage marks, the
    /// cache share as a percentage or nothing, and a card's line says its
    /// cost, tokens, responses and cache share without inventing any.
    #[test]
    fn usage_prices_and_cache_shares_show_their_coverage() {
        use agentdocker_core::usage::report::{CounterReports, Row};
        use agentdocker_core::usage::{CounterReport, Coverage};
        let report = |sum: Option<u64>, coverage| CounterReport {
            sum,
            known_samples: sum.map_or(0, |_| 1),
            coverage,
        };
        assert_eq!(
            super::cost(&report(Some(12_345), Coverage::Complete)),
            "$0.0123"
        );
        assert_eq!(
            super::cost(&report(Some(2_345_678), Coverage::Partial)),
            "$2.35~"
        );
        assert_eq!(super::cost(&report(None, Coverage::Unknown)), "—");
        assert_eq!(super::cache_share(Some(87)), "87%");
        assert_eq!(super::cache_share(None), "—");
        let row = Row {
            key: Some("card-1".into()),
            samples: 3,
            usage_source: None,
            counters: CounterReports {
                input_tokens: report(Some(40_000), Coverage::Partial),
                cache_read_input_tokens: report(Some(30_000), Coverage::Partial),
                cache_write_input_tokens: report(None, Coverage::Unknown),
                output_tokens: report(Some(2_000), Coverage::Partial),
                reasoning_output_tokens: report(None, Coverage::Unknown),
            },
            cost_usd_micros: report(Some(250_000), Coverage::Partial),
            cache_read_share_percent: Some(75),
            estimated_cost: None,
        };
        assert_eq!(
            super::card_usage(&row),
            "cost to date $0.2500~ (40,000~ in, 2,000~ out; 3 response(s); 75% of input from cache)"
        );
        let unpriced = Row {
            cost_usd_micros: CounterReport::default(),
            cache_read_share_percent: None,
            ..row
        };
        assert_eq!(
            super::card_usage(&unpriced),
            "cost to date — (40,000~ in, 2,000~ out; 3 response(s))"
        );
        use agentdocker_core::usage::report::Collection;
        let mut collection = Collection::default();
        assert_eq!(
            super::telemetry_line(&collection),
            None,
            "no receiver configured"
        );
        collection.otlp_error = Some("cannot listen on 127.0.0.1:4318: address in use".into());
        assert_eq!(
            super::telemetry_line(&collection).as_deref(),
            Some("Telemetry: not listening: cannot listen on 127.0.0.1:4318: address in use")
        );
        collection.otlp_error = None;
        collection.otlp_listen = Some("127.0.0.1:4318".into());
        assert_eq!(
            super::telemetry_line(&collection).as_deref(),
            Some("Telemetry: taking Claude Code's events on 127.0.0.1:4318")
        );
    }

    /// The collection's line says its phase in core's word, in every
    /// phase. A collection walking its roots was `unknown` here, as was
    /// one whose walk had stopped early.
    #[test]
    fn the_collection_line_says_each_phase_in_its_word() {
        use agentdocker_core::usage::report::{Collection, CollectionState, Scope};
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let line = |collection: &Collection| super::collection_line(collection, now);
        let on = Collection {
            enabled: Some(true),
            ..Collection::default()
        };
        let walking = Collection {
            discovery_generation: Some(2),
            scope: Scope {
                roots: vec!["/logs/a".into(), "/logs/b".into()],
                formats: Vec::new(),
            },
            ..on.clone()
        };
        let reading = Collection {
            state: CollectionState::Scanning,
            discovery_ended: true,
            discovery_complete: true,
            ..walking.clone()
        };
        for (collection, said) in [
            (
                Collection {
                    enabled: Some(false),
                    ..Collection::default()
                },
                "Collection: off",
            ),
            (on.clone(), "Collection: starting"),
            (walking.clone(), "Collection: discovering (2 root(s))"),
            (
                Collection {
                    discovery_ended: true,
                    ..walking.clone()
                },
                "Collection: discovery incomplete (2 root(s))",
            ),
            (reading.clone(), "Collection: reading (2 root(s))"),
            (
                Collection {
                    pending_files: Some(7),
                    ..reading.clone()
                },
                "Collection: reading, 7 file(s) to read (2 root(s))",
            ),
            (
                Collection {
                    state: CollectionState::CaughtUp,
                    ..reading.clone()
                },
                "Collection: caught up (2 root(s))",
            ),
            (
                Collection {
                    state: CollectionState::CaughtUp,
                    completed_at: Some(now - chrono::Duration::minutes(3)),
                    ..reading.clone()
                },
                "Collection: caught up 3m ago (2 root(s))",
            ),
            (Collection::default(), "Collection: unknown"),
        ] {
            assert_eq!(line(&collection), said);
        }
    }

    /// Rows name the agent or project when it is known and keep the ID
    /// when it is not.
    #[test]
    fn usage_rows_name_what_they_can() {
        use agentdocker_core::usage::UsageSource;
        let names = [("abc123".to_owned(), "codex-4242".to_owned())].into();
        assert_eq!(super::usage_key(Some("abc123"), &names), "codex-4242");
        assert_eq!(super::usage_key(Some("gone"), &names), "gone");
        assert_eq!(super::usage_key(None, &names), "(unattributed)");
        assert_eq!(super::usage_source(Some(UsageSource::Exact)), "exact");
        assert_eq!(
            super::usage_source(Some(UsageSource::Estimated)),
            "estimated"
        );
        assert_eq!(super::usage_source(None), "—");
    }

    #[test]
    fn a_learned_thread_names_its_role_and_parent_without_their_text_injected() {
        use agentdocker_core::{AgentId, Event, EventKind, ThreadRef};
        let child = AgentId::from("child-agent-id".to_owned());
        let parent = AgentId::from("parent-agent-id".to_owned());
        let line = |role: Option<&str>, parent: Option<ThreadRef>| {
            super::event_line(&Event::new(
                EventKind::AgentThreadLearned {
                    agent: child.clone(),
                    role: role.map(str::to_owned),
                    parent,
                },
                chrono::Utc::now(),
            ))
        };
        let known = line(
            Some("reviewer"),
            Some(ThreadRef {
                thread: "0199a6f1-0000-7000-8000-0000000000d1".into(),
                agent: Some(parent.clone()),
            }),
        );
        assert!(known.contains("as reviewer"), "{known}");
        assert!(
            known.contains(&format!("spawned by {}", parent.short())),
            "{known}"
        );
        let unresolved = line(
            None,
            Some(ThreadRef {
                thread: "0199a6f1-0000-7000-8000-0000000000d1".into(),
                agent: None,
            }),
        );
        assert!(unresolved.contains("spawned by thread"), "{unresolved}");
        assert!(!unresolved.contains(" as "), "{unresolved}");
        let root = line(None, None);
        assert!(root.contains("a root thread"), "{root}");
        let injected = line(Some("x\n\u{1b}[2Jy"), None);
        assert!(
            !injected.contains('\n') && !injected.contains('\u{1b}'),
            "{injected}"
        );
    }

    #[test]
    fn transfer_event_ids_can_contain_multibyte_text() {
        use agentdocker_core::{Event, EventKind};
        let transfer = "abcdefgé🙂𐍈more".to_owned();
        for kind in [
            EventKind::DaemonTransferOffered {
                transfer: transfer.clone(),
                successor_pid: 1,
            },
            EventKind::DaemonTransferReaddressed {
                transfer: transfer.clone(),
                successor_pid: 1,
            },
            EventKind::DaemonTransferAccepted {
                transfer: transfer.clone(),
            },
            EventKind::DaemonTransferAborted {
                transfer: transfer.clone(),
                reason: "fixture".into(),
            },
        ] {
            let rendered = super::event_line(&Event::new(kind, chrono::Utc::now()));
            assert!(rendered.contains(super::short(&transfer)));
        }
    }

    #[test]
    fn control_characters_cannot_inject_event_rows() {
        let event = agentdocker_core::Event::new(
            agentdocker_core::EventKind::AgentVcsChanged {
                agent: "test".into(),
                vcs: agentdocker_core::VcsState {
                    branch: Some("x\n\u{1b}[2J".into()),
                    head: None,
                    dirty: None,
                    updated_at: chrono::Utc::now(),
                },
            },
            chrono::Utc::now(),
        );
        let text = super::event_line(&event);
        assert!(!text.chars().any(char::is_control));
        assert!(text.contains("\\n"));
    }

    /// A judged wait says what for, how sure, and that it was read from
    /// the screen; its clearing and the judge's failures say why.
    #[test]
    fn judge_events_say_what_was_judged_and_how_sure() {
        use agentdocker_core::{Event, EventKind, WaitReason, judgment::ScreenJudgment};
        let now = chrono::Utc::now();
        let line = |kind| super::event_line(&Event::new(kind, now));
        let judged = line(EventKind::AgentJudgedNeedsYou {
            agent: "abcdef123456".into(),
            judgment: ScreenJudgment {
                reason: WaitReason::Draft,
                permille: 874,
                since: now,
                judged_at: now,
                process_started_at: None,
                screen: "0123456789abcdef".into(),
                model: "jev-1.13.0".into(),
            },
        });
        assert!(
            judged.ends_with("with an unsent draft (87%, from its screen)"),
            "{judged}"
        );
        assert!(
            line(EventKind::AgentJudgmentCleared {
                agent: "abcdef123456".into(),
                reason: "screen_changed".into(),
            })
            .ends_with("screen_changed")
        );
        assert!(
            line(EventKind::JudgeFailed {
                reason: "timeout".into(),
                failures: 3,
            })
            .ends_with("judge failed   timeout, 3 calls")
        );
        assert!(
            line(EventKind::JudgeStatusChanged {
                status: agentdocker_core::judgment::JudgeState::On,
                reason: None,
            })
            .ends_with("judge status   on")
        );
        assert!(
            line(EventKind::JudgeStatusChanged {
                status: agentdocker_core::judgment::JudgeState::Unusable,
                reason: Some("judge: key_file must be mode 0600".into()),
            })
            .ends_with("judge status   unusable: judge: key_file must be mode 0600")
        );
    }

    /// A deadlock line names the ring and whose wait was ended to break
    /// it; one stored before the victim was recorded names the ring alone.
    #[test]
    fn a_deadlock_line_says_whose_wait_was_ended() {
        use agentdocker_core::{Blocked, Event, EventKind, ResourceKey};
        let step = |agent: &str, resource: &str, held_by: &str| Blocked {
            agent: agent.into(),
            resource: ResourceKey::new(resource),
            held_by: held_by.into(),
        };
        let cycle = vec![
            step("bbbbbbbbbbbb", "task:x", "aaaaaaaaaaaa"),
            step("aaaaaaaaaaaa", "task:y", "bbbbbbbbbbbb"),
        ];
        let line = |victim| {
            super::event_line(&Event::new(
                EventKind::LeaseDeadlock {
                    cycle: cycle.clone(),
                    victim,
                },
                chrono::Utc::now(),
            ))
        };
        let ended = line(Some(cycle[1].clone()));
        assert!(
            ended.ends_with("(ended aaaaaaaaaaaa's wait for task:y)"),
            "{ended}"
        );
        let older = line(None);
        assert!(older.ends_with("held by bbbbbbbbbbbb"), "{older}");
    }

    /// What herdr or Codex's shared server said of an agent is shown as
    /// theirs, not as the agent's own report.
    #[test]
    fn an_activity_herdr_observed_says_so() {
        let line = |source| {
            super::event_line(&agentdocker_core::Event::new(
                agentdocker_core::EventKind::AgentActivityReported {
                    agent: "a1b2c3d4e5f6".into(),
                    observation: agentdocker_core::ActivityObservation {
                        activity: agentdocker_core::ReportedActivity::Waiting,
                        observed_at: chrono::Utc::now(),
                        reason: Some(agentdocker_core::WaitReason::Other),
                        detail: None,
                        source,
                        evidence: None,
                        tool: None,
                        turn_end: None,
                    },
                },
                chrono::Utc::now(),
            ))
        };
        assert!(line(None).ends_with(" Waiting"));
        assert!(line(Some(agentdocker_core::ActivitySource::Herdr)).ends_with(" Waiting (herdr)"));
        assert!(
            line(Some(agentdocker_core::ActivitySource::CodexServer))
                .ends_with(" Waiting (Codex server)")
        );
    }

    #[test]
    fn a_role_change_says_the_tools_it_set() {
        let line = |tools: Option<Vec<String>>| {
            super::event_line(&agentdocker_core::Event::new(
                agentdocker_core::EventKind::RoleChanged {
                    project: agentdocker_core::ProjectId::from("p"),
                    role: "reviewer".into(),
                    by: "user".into(),
                    deleted: false,
                    tools,
                },
                chrono::Utc::now(),
            ))
        };
        assert!(line(None).ends_with("role set         reviewer by user"));
        assert!(
            line(Some(vec!["get_task".into(), "review_gate".into()]))
                .ends_with("reviewer by user, tools get_task, review_gate")
        );
        assert!(line(Some(Vec::new())).ends_with("reviewer by user, every tool"));
    }
    #[test]
    fn extensions_read_as_apps_of_the_browser() {
        use agentdocker_core::runtime::InstalledExtension;
        let mut claude = InstalledExtension {
            label: "Claude".into(),
            browser: "Chrome".into(),
            profile: None,
            version: Some("1.0.93".into()),
            bridge: None,
        };
        assert_eq!(super::extension(&claude), "Claude in Chrome 1.0.93");
        claude.profile = Some("Work".into());
        claude.version = None;
        assert_eq!(super::extension(&claude), "Claude in Chrome (Work)");
        let note = super::in_browser_note(&["Claude (browser extension)"]);
        assert!(
            note.starts_with("Claude (browser extension) is installed in the browser. Sessions")
        );
        let note =
            super::in_browser_note(&["Claude (browser extension)", "ChatGPT (browser extension)"]);
        assert!(note.contains("and ChatGPT (browser extension) are installed in the browser."));
        assert!(note.ends_with("adopting it is refused."));
    }
}
