//! A board of work beside the sessions: cards with what done means, in
//! lanes, pulled by agents one at a time. The person files work here
//! without opening a terminal; an agent pulls a card and nobody else can
//! take it; the board says where everything is. The daemon's single
//! mutex is what makes a pull atomic; this module is the rules, and
//! `board` the lanes they are drawn in.
use crate::board::{Board, Lane};
use crate::hold::{Claim, Evidence, Hold, Step};
use crate::{AgentId, ProjectId};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

/// What a card's words may be, so a card is a card and not a document.
pub const TITLE_CHARS: usize = 200;
pub const ACCEPTANCE_CHARS: usize = 4000;
pub const DESCRIPTION_CHARS: usize = 16_000;
pub const BLOCKER_CHARS: usize = 500;
/// What whoever takes a waiting card says happened, at most.
pub const UNBLOCK_REASON_CHARS: usize = 500;
pub const COMMENT_CHARS: usize = 4000;
/// At most this many tags on a card, each at most this long.
pub const TAGS_MAX: usize = 8;
pub const TAG_CHARS: usize = 32;
/// At most this many cards a card waits on.
pub const BLOCKERS_MAX: usize = 16;
/// At most this many cards filed in one batch.
pub const BATCH_MAX: usize = 50;

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TaskId(String);

impl TaskId {
    pub fn generate() -> Self {
        let raw = uuid::Uuid::new_v4().simple().to_string();
        Self(raw[..12].to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for TaskId {
    fn from(raw: String) -> Self {
        Self(raw)
    }
}

impl std::fmt::Display for TaskId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What kind of place a card is in. Backlog is the person's to fill;
/// Ready is what an agent may pull; In progress and Review are the work
/// moving; Done ends it, Cancelled too, without it being done; Blocked
/// waits on something off the board. A board's lanes each stand for one
/// of these (`board::Lane`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Column {
    Backlog,
    Ready,
    InProgress,
    Review,
    Done,
    Blocked,
    Cancelled,
}

impl Column {
    /// The five lanes every project's board had, in order.
    pub const ALL: [Column; 5] = [
        Column::Backlog,
        Column::Ready,
        Column::InProgress,
        Column::Review,
        Column::Done,
    ];

    /// Every category, in board order.
    pub const CATEGORIES: [Column; 7] = [
        Column::Backlog,
        Column::Ready,
        Column::InProgress,
        Column::Review,
        Column::Done,
        Column::Blocked,
        Column::Cancelled,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Column::Backlog => "backlog",
            Column::Ready => "ready",
            Column::InProgress => "in_progress",
            Column::Review => "review",
            Column::Done => "done",
            Column::Blocked => "blocked",
            Column::Cancelled => "cancelled",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Column::Backlog => "Backlog",
            Column::Ready => "Ready",
            Column::InProgress => "In progress",
            Column::Review => "Review",
            Column::Done => "Done",
            Column::Blocked => "Blocked",
            Column::Cancelled => "Cancelled",
        }
    }

    /// `backlog`, `ready`, `in-progress`/`in_progress`/`doing`, `review`,
    /// `done`, `blocked`, `cancelled`, whatever the case.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_lowercase().replace(['-', ' '], "_").as_str() {
            "backlog" => Some(Column::Backlog),
            "ready" | "todo" | "to_do" | "approved" => Some(Column::Ready),
            "in_progress" | "doing" | "progress" => Some(Column::InProgress),
            "review" | "in_review" => Some(Column::Review),
            "done" => Some(Column::Done),
            "blocked" => Some(Column::Blocked),
            "cancelled" | "canceled" => Some(Column::Cancelled),
            _ => None,
        }
    }

    /// Where the work is under way: a card here is held by its lease.
    pub fn working(&self) -> bool {
        matches!(self, Column::InProgress | Column::Review)
    }

    /// Where a card ends: done, or given up.
    pub fn terminal(&self) -> bool {
        matches!(self, Column::Done | Column::Cancelled)
    }

    /// Where the person puts a card back for the next taker.
    pub fn waiting(&self) -> bool {
        matches!(self, Column::Backlog | Column::Ready)
    }
}

impl std::fmt::Display for Column {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// How much a card matters next to the others.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    High,
    #[default]
    Normal,
    Low,
}

impl Priority {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_lowercase().as_str() {
            "high" | "h" | "urgent" => Some(Priority::High),
            "normal" | "n" | "norm" | "medium" => Some(Priority::Normal),
            "low" | "l" => Some(Priority::Low),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Priority::High => "high",
            Priority::Normal => "normal",
            Priority::Low => "low",
        }
    }

    fn is_normal(&self) -> bool {
        *self == Priority::Normal
    }
}

/// Roughly how much work a card is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Size {
    S,
    M,
    L,
}

impl Size {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_lowercase().as_str() {
            "s" | "small" => Some(Size::S),
            "m" | "medium" => Some(Size::M),
            "l" | "large" => Some(Size::L),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Size::S => "s",
            Size::M => "m",
            Size::L => "l",
        }
    }
}

/// One card.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: TaskId,
    pub project: ProjectId,
    /// Its display key, `AD-12`; empty for a card filed before keys.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    /// The board it is on; the project's main board when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<String>,
    pub title: String,
    /// What done means. An agent reads this before moving the card.
    #[serde(default)]
    pub acceptance: String,
    /// What the work is, at length, in Markdown.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Its category.
    pub column: Column,
    /// The board lane it is in, by slug; the first of its category when
    /// absent or gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    /// Where it sits in its lane: `board::order`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rank: String,
    /// Who holds it: set by a pull, or by the person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<AgentId>,
    #[serde(default, skip_serializing_if = "Priority::is_normal")]
    pub priority: Priority,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<Size>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<NaiveDate>,
    /// Something off the board it waits on, in words (a vendor, a DNS
    /// change). A pull with no card named passes it by.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub external_blocker: String,
    /// The card it is part of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<TaskId>,
    /// Cards that must be done first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_by: Vec<TaskId>,
    /// Lowercase words the person sorts cards by.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Who filed it, as an agent id or `user`.
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Off the board, kept for the record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<DateTime<Utc>>,
    /// What the card points at: a path, a pull request, a commit, a
    /// message, a memory for whoever takes it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<crate::Link>,
    /// The plan (a spec document) it carries out, by id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// When it came into the lane it is in: what an idle rule counts
    /// from. Its last change, for a card from before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane_since: Option<DateTime<Utc>>,
    /// The rules that have acted on it in this lane, by id, so an idle
    /// rule acts once a stay. Cleared when it changes lane.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fired: Vec<String>,
    /// The pull requests that carry it out, in the order attached: the
    /// record a receipt names its card by. Within a project each is on
    /// one card at most, archived cards included (the daemon's to hold).
    /// A [`Link`](crate::Link) of kind `pr` is a pointer for readers and
    /// never this.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pull_requests: Vec<CardPullRequest>,
}

/// How many pull requests one card carries at most.
pub const PULL_REQUESTS: usize = 32;

/// A pull request that carries a card out, by its URL as given, which
/// [`PullRequestUrl`] reads: a number names another change in each
/// repository, and clones and forks share a project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardPullRequest {
    pub url: String,
    pub number: u64,
    /// An agent id, or `user`.
    pub added_by: String,
    pub added_at: DateTime<Utc>,
}

/// A pull request's URL, read: what names it whatever its spelling. Only
/// the bare form is one, `https://<host>/<owner>/<repo>/pull/<number>`
/// with nothing after (no slash, path, query or fragment), as `gh pr view
/// --json url` gives it. Host, owner and repository compare without case
/// and with a leading `www.` off the host, as GitHub takes them; the
/// number compares as a number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequestUrl {
    host: String,
    owner: String,
    repo: String,
    pub number: u64,
}

impl PullRequestUrl {
    pub fn parse(url: &str) -> Result<Self, &'static str> {
        const SHAPE: &str = "a pull request is named by its URL alone, https://<host>/<owner>/<repo>/pull/<number>, with nothing after it";
        if url.len() > crate::link::TARGET_CHARS {
            return Err("a pull request's URL is at most 2048 characters");
        }
        let rest = url.strip_prefix("https://").ok_or(SHAPE)?;
        let [host, owner, repo, pull, number] = rest.split('/').collect::<Vec<_>>()[..] else {
            return Err(SHAPE);
        };
        let (name, port) = match host.split_once(':') {
            Some((name, port)) => (name, Some(port)),
            None => (host, None),
        };
        let host_ok = !name.is_empty()
            && !name.starts_with(['.', '-'])
            && !name.ends_with(['.', '-'])
            && !name.contains("..")
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'));
        let port_ok = port.is_none_or(|port| {
            (1..=5).contains(&port.len()) && port.chars().all(|c| c.is_ascii_digit())
        });
        let segment = |words: &str| {
            !words.is_empty()
                && words != "."
                && words != ".."
                && words
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        };
        let number_ok = !number.is_empty()
            && !number.starts_with('0')
            && number.chars().all(|c| c.is_ascii_digit());
        if !(host_ok && port_ok && segment(owner) && segment(repo) && pull == "pull" && number_ok) {
            return Err(SHAPE);
        }
        let number = number
            .parse()
            .map_err(|_| "a pull request's number is out of range")?;
        let name = name.to_ascii_lowercase();
        let name = name.strip_prefix("www.").unwrap_or(&name);
        Ok(Self {
            host: match port {
                Some(port) => format!("{name}:{port}"),
                None => name.to_owned(),
            },
            owner: owner.to_ascii_lowercase(),
            repo: repo.to_ascii_lowercase(),
            number,
        })
    }
}

/// A card being filed: everything but who, when and where on the board,
/// which the filing decides.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NewTask {
    pub title: String,
    pub acceptance: String,
    pub description: String,
    /// Backlog when absent.
    pub column: Option<Column>,
    pub lane: Option<String>,
    pub priority: Priority,
    pub size: Option<Size>,
    pub due: Option<NaiveDate>,
    pub external_blocker: String,
    pub parent: Option<TaskId>,
    pub blocked_by: Vec<TaskId>,
    pub tags: Vec<String>,
    pub links: Vec<crate::Link>,
    pub plan: Option<String>,
}

/// What an update changes: each field left `None` stays as it was; an
/// inner `None` clears it (`assignee: Some(None)` takes the card away
/// from whoever holds it).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskEdit<'a> {
    pub title: Option<&'a str>,
    pub acceptance: Option<&'a str>,
    pub description: Option<&'a str>,
    pub assignee: Option<Option<AgentId>>,
    pub links: Option<Vec<crate::Link>>,
    pub priority: Option<Priority>,
    pub size: Option<Option<Size>>,
    pub due: Option<Option<NaiveDate>>,
    pub external_blocker: Option<&'a str>,
    pub parent: Option<Option<TaskId>>,
    pub blocked_by: Option<Vec<TaskId>>,
    pub tags: Option<Vec<String>>,
    pub plan: Option<Option<String>>,
}

/// Why a change to a card is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskError {
    /// Words out of bounds, or a reference that cannot be.
    Invalid(&'static str),
    /// A pull of a card somebody already holds, or that is not in the
    /// pull source: with the claim the refusing operation found and the
    /// hold-related step past it, as that operation sees it.
    Taken {
        assignee: Option<AgentId>,
        column: Column,
        claim: crate::hold::Claim,
        step: crate::hold::Step,
    },
    /// A change to what the card says, or to its place on or off the
    /// board's record, by somebody who is neither its assignee nor the
    /// person. Never a move: anybody moves a card.
    NotYours,
    /// A card that is archived.
    Archived,
    /// A parent or blocker that would make a card wait on itself.
    Cycle,
    /// A pull request taken off a card that does not carry it.
    NotCarried,
}

impl std::fmt::Display for TaskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TaskError::Invalid(reason) => f.write_str(reason),
            // Said from the claim the refusing operation found: a card
            // that only names somebody is not said to be held.
            TaskError::Taken { claim, column, .. } => match claim {
                Claim::Held { holder, .. } | Claim::Lapsed { holder, .. } => {
                    write!(f, "the card is held by {holder}")
                }
                Claim::Named { holder, presence } if presence.gone() => {
                    write!(f, "the card names {holder}, whose session has ended")
                }
                Claim::Named { holder, .. } => write!(f, "the card names {holder}"),
                Claim::Free | Claim::Ended { .. } | Claim::Archived { .. } => {
                    write!(f, "the card is not ready to pull; it is in {column}")
                }
            },
            TaskError::NotYours => f.write_str(
                "only the card's assignee or the person changes what it says; an agent takes a card nobody holds by pulling it by name",
            ),
            TaskError::Archived => f.write_str("the card is archived"),
            TaskError::Cycle => f.write_str("that would make the card wait on itself"),
            TaskError::NotCarried => f.write_str("the card does not carry that pull request"),
        }
    }
}

/// A tag as cards keep it: trimmed, lowercase, inner spaces as `-`.
pub fn tag_of(text: &str) -> String {
    text.trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
}

impl Task {
    /// A new card filed by `created_by`, in the category and lane asked
    /// (Backlog when none), with its words checked.
    pub fn file(
        project: ProjectId,
        new: NewTask,
        created_by: &str,
        now: DateTime<Utc>,
    ) -> Result<Self, TaskError> {
        let mut tags: Vec<String> = new.tags.iter().map(|t| tag_of(t)).collect();
        tags.sort();
        tags.dedup();
        let task = Self {
            id: TaskId::generate(),
            project,
            key: String::new(),
            board: None,
            title: new.title.trim().to_owned(),
            acceptance: new.acceptance.trim().to_owned(),
            description: new.description.trim().to_owned(),
            column: new.column.unwrap_or(Column::Backlog),
            lane: new.lane,
            rank: String::new(),
            assignee: None,
            priority: new.priority,
            size: new.size,
            due: new.due,
            external_blocker: new.external_blocker.trim().to_owned(),
            parent: new.parent,
            blocked_by: new.blocked_by,
            tags,
            created_by: created_by.to_owned(),
            created_at: now,
            updated_at: now,
            archived_at: None,
            links: new.links,
            plan: new.plan,
            lane_since: Some(now),
            fired: Vec::new(),
            pull_requests: Vec::new(),
        };
        task.check()?;
        Ok(task)
    }

    /// A new card with a title and what done means, in a category of the
    /// person's choosing: `file` with nothing else said.
    pub fn new(
        project: ProjectId,
        title: &str,
        acceptance: &str,
        column: Option<Column>,
        created_by: &str,
        links: Vec<crate::Link>,
        now: DateTime<Utc>,
    ) -> Result<Self, TaskError> {
        Self::file(
            project,
            NewTask {
                title: title.to_owned(),
                acceptance: acceptance.to_owned(),
                column,
                links,
                ..NewTask::default()
            },
            created_by,
            now,
        )
    }

    /// Its words and references within bounds.
    pub fn check(&self) -> Result<(), TaskError> {
        let title = self.title.trim();
        if title.is_empty() {
            return Err(TaskError::Invalid("a card needs a title"));
        }
        if title.chars().count() > TITLE_CHARS {
            return Err(TaskError::Invalid(
                "a card's title is at most 200 characters",
            ));
        }
        if self.acceptance.chars().count() > ACCEPTANCE_CHARS {
            return Err(TaskError::Invalid(
                "a card's acceptance text is at most 4000 characters",
            ));
        }
        if self.description.chars().count() > DESCRIPTION_CHARS {
            return Err(TaskError::Invalid(
                "a card's description is at most 16000 characters",
            ));
        }
        if self.external_blocker.chars().count() > BLOCKER_CHARS {
            return Err(TaskError::Invalid(
                "a card's outside blocker is at most 500 characters",
            ));
        }
        if self.tags.len() > TAGS_MAX {
            return Err(TaskError::Invalid("a card has at most eight tags"));
        }
        if self.tags.iter().any(|t| {
            t.is_empty()
                || t.chars().count() > TAG_CHARS
                || !t
                    .chars()
                    .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.')
        }) {
            return Err(TaskError::Invalid(
                "a tag is one to thirty-two letters, digits, -, _ or .",
            ));
        }
        if self.blocked_by.len() > BLOCKERS_MAX {
            return Err(TaskError::Invalid("a card waits on at most sixteen cards"));
        }
        if self.parent.as_ref() == Some(&self.id) || self.blocked_by.contains(&self.id) {
            return Err(TaskError::Cycle);
        }
        crate::link::check(&self.links).map_err(TaskError::Invalid)?;
        Ok(())
    }

    /// The lane it is in on `board`, by slug.
    pub fn lane_on<'b>(&self, board: &'b Board) -> &'b Lane {
        board.lane_of(self)
    }

    /// Put it in a lane: its category comes with it, and its stay there
    /// starts now, with no rule yet acted on it.
    fn place(&mut self, lane: &Lane, now: DateTime<Utc>) {
        self.column = lane.category;
        self.lane = Some(lane.slug.clone());
        self.lane_since = Some(now);
        self.fired.clear();
    }

    /// When its stay in its lane began.
    pub fn in_lane_since(&self) -> DateTime<Utc> {
        self.lane_since.unwrap_or(self.updated_at)
    }

    /// An agent takes a card nobody else holds — free, or already its own
    /// — that waits on nothing off the board, and it becomes theirs. A card
    /// it looks for (`named` false) must be in the board's pull source, so
    /// an agent finding work never helps itself to the person's backlog; a
    /// card it names may sit in any open lane, since taking a card nobody
    /// holds is ordinary work, not the person's say. One in progress or in
    /// review stays where it is; any other (Backlog, Ready, Blocked) goes
    /// to the pull target, where a hold that lapses can be taken over.
    /// Anything else is refused, which is the whole point — a card somebody
    /// holds, or held once and lapsed, is only taken over by name, with
    /// [`Task::take_over`]. Whether its blocking cards are done is the
    /// daemon's to check, from the board, before this.
    pub fn pull(
        &mut self,
        agent: &AgentId,
        board: &Board,
        named: bool,
        evidence: &Evidence,
        now: DateTime<Utc>,
    ) -> Result<(), TaskError> {
        if self.archived_at.is_some() {
            return Err(TaskError::Archived);
        }
        let in_source = self.lane_on(board).slug == board.pull_source;
        let reachable = in_source || (named && self.open());
        // In the source, a card still naming the caller is theirs to pull
        // again. Anywhere else only a card naming nobody is taken by name:
        // one still naming somebody, the caller included, held once and
        // lapsed, and is taken back only with `take_over`.
        let free = match &self.assignee {
            None => true,
            Some(holder) => holder == agent && in_source,
        };
        if !reachable || !free {
            // The hold decides the step where there is one: naming the
            // card would only meet it again.
            let claim = Hold::of(self, evidence).claim;
            let step = if !free {
                match &claim {
                    Claim::Named { holder, .. } if holder == agent => Step::MoveToSource {
                        lane: board.pull_source.clone(),
                    },
                    other => Step::past(other),
                }
            } else if self.open() {
                Step::PullByName
            } else {
                Step::Reopen
            };
            return Err(TaskError::Taken {
                assignee: self.assignee.clone(),
                column: self.column,
                claim,
                step,
            });
        }
        if !self.external_blocker.trim().is_empty() {
            return Err(TaskError::Invalid(
                "the card waits on something off the board",
            ));
        }
        if in_source || !self.column.working() {
            let target = board
                .lane(&board.pull_target)
                .expect("a checked board has its pull target");
            self.place(target, now);
        }
        self.assignee = Some(agent.clone());
        self.updated_at = now;
        Ok(())
    }

    /// Whoever takes a card nobody holds says that what it waited on off
    /// the board has happened. The wait is cleared, and what it was is
    /// returned, to be kept on the card with the reason: a card that was
    /// waiting does not start moving without a word of why. It names no
    /// particular agent, the one that filed the card least of all: that
    /// agent is a session's record, which ends, and a card only it could
    /// free would wait for the person for good. A card that names a
    /// holder is not freed this way; what it says is its holder's to
    /// change, or the person's.
    pub fn unblock(&mut self, reason: &str, evidence: &Evidence) -> Result<String, TaskError> {
        if self.archived_at.is_some() {
            return Err(TaskError::Archived);
        }
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(TaskError::Invalid(
                "say what happened: why a waiting card starts is kept on it",
            ));
        }
        if reason.chars().count() > UNBLOCK_REASON_CHARS {
            return Err(TaskError::Invalid(
                "what happened is said in at most 500 characters",
            ));
        }
        if self.assignee.is_some() {
            let claim = Hold::of(self, evidence).claim;
            return Err(TaskError::Taken {
                assignee: self.assignee.clone(),
                column: self.column,
                step: Step::past(&claim),
                claim,
            });
        }
        let was = self.external_blocker.trim().to_owned();
        if was.is_empty() {
            return Err(TaskError::Invalid(
                "the card waits on nothing off the board",
            ));
        }
        self.external_blocker.clear();
        Ok(was)
    }

    /// Explicit recovery of a card whose holder's lease lapsed: the taker
    /// names whom it expects to take the card from — its holder, or
    /// itself, re-taking its own lapsed hold — and the card passes where
    /// it sits, in progress or review. The hold is derived here, from the
    /// card as it stands and the leases on it, so a stale expectation
    /// never takes a card: one whose hold is live, that names somebody
    /// else, or that sits in another column is refused, and an archived
    /// card whose hold lapsed is refused as archived.
    pub fn take_over(
        &mut self,
        agent: &AgentId,
        from: &AgentId,
        evidence: &Evidence,
        now: DateTime<Utc>,
    ) -> Result<(), TaskError> {
        let hold = Hold::of(self, evidence);
        if hold.lapsed() != Some(from) {
            let step = match &hold.claim {
                // Named by a holder that is gone: a pull by name takes it.
                Claim::Named { presence, .. } if presence.gone() && self.column.waiting() => {
                    Step::PullByName
                }
                other => Step::past(other),
            };
            return Err(TaskError::Taken {
                assignee: self.assignee.clone(),
                column: self.column,
                claim: hold.claim,
                step,
            });
        }
        if self.archived_at.is_some() {
            return Err(TaskError::Archived);
        }
        self.assignee = Some(agent.clone());
        self.updated_at = now;
        Ok(())
    }

    /// A waiting card (Backlog or Ready) still naming an agent that is
    /// gone, as one its holder moved back before leaving does: named, it
    /// is free, and whom it named is answered, for the pull to say whom it
    /// was taken from. Done before anything else a pull does to the card,
    /// so a wait declared over (`unblock`) finds it free. A working card
    /// keeps its holder until a take-over names them, and a Blocked one
    /// keeps it as it always has. Presence counts only as read for the
    /// agent the card names now.
    pub fn free_if_left(&mut self, named: bool, evidence: &Evidence) -> Option<AgentId> {
        let left = self.assignee.clone().filter(|holder| {
            named
                && self.column.waiting()
                && evidence.holder == Some(holder)
                && evidence.presence.gone()
        })?;
        self.assignee = None;
        Some(left)
    }

    /// An agent started on the card by a rule: the card is free, as a rule
    /// start asks ([`crate::rule::startable`]), derived here from the card
    /// as it stands, and becomes the agent's. Where it sits is the
    /// caller's to have moved first.
    pub fn start(
        &mut self,
        agent: &AgentId,
        evidence: &Evidence,
        now: DateTime<Utc>,
    ) -> Result<(), TaskError> {
        let claim = Hold::of(self, evidence).claim;
        if claim != Claim::Free {
            return Err(TaskError::Taken {
                assignee: self.assignee.clone(),
                column: self.column,
                step: Step::past(&claim),
                claim,
            });
        }
        self.assignee = Some(agent.clone());
        self.updated_at = now;
        Ok(())
    }

    /// One agent's record kept for another's, as an identity repair finds
    /// them the same: whom the card names and who filed it. Nothing else
    /// changes; no lease is granted or renewed by it.
    pub fn repair_identity(&mut self, old: &AgentId, kept: &AgentId) {
        if self.assignee.as_ref() == Some(old) {
            self.assignee = Some(kept.clone());
        }
        if self.created_by == old.as_str() {
            self.created_by = kept.to_string();
        }
    }

    /// Move the card to a lane: anybody in its project may, the person
    /// included (whether `by` is in the project is the caller's to
    /// check). A move never hands the card to its mover: who holds it
    /// stays who held it, so one moved to Review or Done is still its
    /// assignee's, for the record. A card moved back to Backlog or Ready
    /// by anybody but its assignee is released for the next taker; moved
    /// there by its assignee it stays theirs, to pull again. Answers
    /// whether anything changed: a move to where it already is changes
    /// nothing.
    pub fn move_to(
        &mut self,
        by: &str,
        by_is_human: bool,
        lane: &Lane,
        now: DateTime<Utc>,
    ) -> Result<bool, TaskError> {
        if self.archived_at.is_some() {
            return Err(TaskError::Archived);
        }
        if lane.category == self.column && self.lane.as_deref().is_none_or(|l| l == lane.slug) {
            if self.lane.is_none() {
                // Its lane is said from now on; nothing moved.
                self.lane = Some(lane.slug.clone());
            }
            return Ok(false);
        }
        let theirs = !by_is_human && self.assignee.as_ref().is_some_and(|a| a.as_str() == by);
        self.place(lane, now);
        if lane.category.waiting() && !theirs {
            self.assignee = None;
        }
        self.updated_at = now;
        Ok(true)
    }

    /// The person edits what the card says, or hands it to somebody
    /// (`assignee: Some(None)` takes it away). An agent may only edit a
    /// card it holds, and cannot reassign it. `links`, `tags` and
    /// `blocked_by` replace the card's whole. Answers the fields that
    /// changed, by name, for the record.
    pub fn update(
        &mut self,
        by: &str,
        by_is_human: bool,
        edit: TaskEdit,
        now: DateTime<Utc>,
    ) -> Result<Vec<&'static str>, TaskError> {
        if self.archived_at.is_some() {
            return Err(TaskError::Archived);
        }
        if !by_is_human
            && (edit.assignee.is_some() || self.assignee.as_ref().is_none_or(|a| a.as_str() != by))
        {
            return Err(TaskError::NotYours);
        }
        let mut next = self.clone();
        let mut changed = Vec::new();
        macro_rules! set {
            ($field:ident, $value:expr, $name:literal) => {
                let value = $value;
                if next.$field != value {
                    next.$field = value;
                    changed.push($name);
                }
            };
        }
        if let Some(title) = edit.title {
            set!(title, title.trim().to_owned(), "title");
        }
        if let Some(acceptance) = edit.acceptance {
            set!(acceptance, acceptance.trim().to_owned(), "acceptance");
        }
        if let Some(description) = edit.description {
            set!(description, description.trim().to_owned(), "description");
        }
        if let Some(assignee) = edit.assignee {
            set!(assignee, assignee, "assignee");
        }
        if let Some(links) = edit.links {
            set!(links, links, "links");
        }
        if let Some(priority) = edit.priority {
            set!(priority, priority, "priority");
        }
        if let Some(size) = edit.size {
            set!(size, size, "size");
        }
        if let Some(due) = edit.due {
            set!(due, due, "due");
        }
        if let Some(blocker) = edit.external_blocker {
            set!(
                external_blocker,
                blocker.trim().to_owned(),
                "external_blocker"
            );
        }
        if let Some(parent) = edit.parent {
            set!(parent, parent, "parent");
        }
        if let Some(blocked_by) = edit.blocked_by {
            let mut blocked_by = blocked_by;
            blocked_by.dedup();
            set!(blocked_by, blocked_by, "blocked_by");
        }
        if let Some(tags) = edit.tags {
            let mut tags: Vec<String> = tags.iter().map(|t| tag_of(t)).collect();
            tags.sort();
            tags.dedup();
            set!(tags, tags, "tags");
        }
        if let Some(plan) = edit.plan {
            set!(plan, plan, "plan");
        }
        next.check()?;
        if !changed.is_empty() {
            next.updated_at = now;
        }
        *self = next;
        Ok(changed)
    }

    /// Whether it carries the pull request `named`, in any spelling.
    pub fn carries(&self, named: &PullRequestUrl) -> bool {
        self.pull_requests
            .iter()
            .any(|carried| PullRequestUrl::parse(&carried.url).is_ok_and(|it| it == *named))
    }

    /// Attach the pull request at `url`, or (`remove`) take it off: the
    /// person's to do, or the assignee's, as for any edit. Answers whether
    /// the card changed: attaching one it carries, in any spelling, does
    /// not. That no other card carries it is the caller's to hold.
    pub fn pull_request(
        &mut self,
        by: &str,
        by_is_human: bool,
        url: &str,
        remove: bool,
        now: DateTime<Utc>,
    ) -> Result<bool, TaskError> {
        if self.archived_at.is_some() {
            return Err(TaskError::Archived);
        }
        if !by_is_human && self.assignee.as_ref().is_none_or(|a| a.as_str() != by) {
            return Err(TaskError::NotYours);
        }
        let named = PullRequestUrl::parse(url).map_err(TaskError::Invalid)?;
        let carried = self
            .pull_requests
            .iter()
            .position(|carried| PullRequestUrl::parse(&carried.url).is_ok_and(|it| it == named));
        match (remove, carried) {
            (false, Some(_)) => return Ok(false),
            (false, None) => {
                if self.pull_requests.len() >= PULL_REQUESTS {
                    return Err(TaskError::Invalid(
                        "a card carries at most 32 pull requests",
                    ));
                }
                self.pull_requests.push(CardPullRequest {
                    url: url.to_owned(),
                    number: named.number,
                    added_by: by.to_owned(),
                    added_at: now,
                });
            }
            (true, Some(at)) => {
                self.pull_requests.remove(at);
            }
            (true, None) => return Err(TaskError::NotCarried),
        }
        self.updated_at = now;
        Ok(true)
    }

    /// Off the board. The person's to do, or the assignee's for a card
    /// that has ended (done or cancelled).
    pub fn archive(
        &mut self,
        by: &str,
        by_is_human: bool,
        now: DateTime<Utc>,
    ) -> Result<(), TaskError> {
        if self.archived_at.is_some() {
            return Ok(());
        }
        let theirs_ended =
            self.column.terminal() && self.assignee.as_ref().is_some_and(|a| a.as_str() == by);
        if !by_is_human && !theirs_ended {
            return Err(TaskError::NotYours);
        }
        self.archived_at = Some(now);
        self.updated_at = now;
        Ok(())
    }

    /// Back on the board where it was: the person's to do.
    pub fn unarchive(&mut self, by_is_human: bool, now: DateTime<Utc>) -> Result<(), TaskError> {
        if !by_is_human {
            return Err(TaskError::NotYours);
        }
        if self.archived_at.take().is_some() {
            self.updated_at = now;
        }
        Ok(())
    }

    /// Whether it is still to be finished: not ended, not archived.
    pub fn open(&self) -> bool {
        self.archived_at.is_none() && !self.column.terminal()
    }

    /// What people call it: its key, or the start of its id.
    pub fn handle(&self) -> String {
        if self.key.is_empty() {
            self.id.as_str().chars().take(7).collect()
        } else {
            self.key.clone()
        }
    }
}

/// Whether making `task` wait on (or be part of) `edges` closes a loop:
/// following `next` (each card's parent and blockers) from those cards
/// leads back to `task`. `next` answers the edges of a card by id; the
/// walk visits at most a few thousand cards.
pub fn closes_cycle(
    task: &TaskId,
    edges: &[TaskId],
    mut next: impl FnMut(&TaskId) -> Vec<TaskId>,
) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    let mut stack: Vec<TaskId> = edges.to_vec();
    while let Some(id) = stack.pop() {
        if &id == task {
            return true;
        }
        if seen.len() > 4096 || !seen.insert(id.clone()) {
            continue;
        }
        stack.extend(next(&id));
    }
    false
}

/// A comment's id.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CommentId(String);

impl CommentId {
    pub fn generate() -> Self {
        let raw = uuid::Uuid::new_v4().simple().to_string();
        Self(raw[..12].to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for CommentId {
    fn from(raw: String) -> Self {
        Self(raw)
    }
}

impl std::fmt::Display for CommentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Words on a card, in its thread, one reply deep.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    pub id: CommentId,
    pub task: TaskId,
    pub project: ProjectId,
    /// An agent id, or `user`.
    pub author: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<CommentId>,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<DateTime<Utc>>,
    /// Deleted: the body is gone, the place in the thread kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<DateTime<Utc>>,
}

impl Comment {
    pub fn new(
        task: &Task,
        author: &str,
        body: &str,
        reply_to: Option<CommentId>,
        now: DateTime<Utc>,
    ) -> Result<Self, TaskError> {
        check_body(body)?;
        Ok(Self {
            id: CommentId::generate(),
            task: task.id.clone(),
            project: task.project.clone(),
            author: author.to_owned(),
            body: body.trim().to_owned(),
            reply_to,
            created_at: now,
            edited_at: None,
            deleted_at: None,
        })
    }

    /// Its author edits it.
    pub fn edit(&mut self, by: &str, body: &str, now: DateTime<Utc>) -> Result<(), TaskError> {
        if self.author != by {
            return Err(TaskError::NotYours);
        }
        if self.deleted_at.is_some() {
            return Err(TaskError::Invalid("the comment was deleted"));
        }
        check_body(body)?;
        self.body = body.trim().to_owned();
        self.edited_at = Some(now);
        Ok(())
    }

    /// Its author or the person deletes it.
    pub fn delete(
        &mut self,
        by: &str,
        by_is_human: bool,
        now: DateTime<Utc>,
    ) -> Result<(), TaskError> {
        if self.author != by && !by_is_human {
            return Err(TaskError::NotYours);
        }
        if self.deleted_at.is_none() {
            self.body.clear();
            self.deleted_at = Some(now);
        }
        Ok(())
    }
}

fn check_body(body: &str) -> Result<(), TaskError> {
    let body = body.trim();
    if body.is_empty() {
        return Err(TaskError::Invalid("a comment needs words"));
    }
    if body.chars().count() > COMMENT_CHARS {
        return Err(TaskError::Invalid("a comment is at most 4000 characters"));
    }
    Ok(())
}

/// One line of a card's history: who did what to it, when.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskEntry {
    pub id: String,
    pub task: TaskId,
    pub project: ProjectId,
    pub at: DateTime<Utc>,
    /// An agent id, `user`, or `agentd`.
    pub by: String,
    pub action: TaskAction,
}

/// What happened to a card.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskAction {
    Created {
        lane: String,
    },
    Pulled {
        lane: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    Moved {
        from: String,
        to: String,
    },
    Updated {
        fields: Vec<String>,
    },
    Assigned {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<String>,
    },
    Commented {
        comment: CommentId,
    },
    Archived,
    Unarchived,
}

impl TaskEntry {
    pub fn new(task: &Task, by: &str, action: TaskAction, at: DateTime<Utc>) -> Self {
        Self {
            id: format!("{}-{}", task.id, uuid::Uuid::new_v4().simple()),
            task: task.id.clone(),
            project: task.project.clone(),
            at,
            by: by.to_owned(),
            action,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hold::Presence;

    /// No leases and no word of anybody's presence: a card's claim from
    /// the card alone.
    fn no_evidence() -> Evidence<'static> {
        Evidence::none(Utc::now())
    }

    fn board() -> Board {
        Board::main(ProjectId::from("p"), "p", Utc::now())
    }

    fn lane(slug: &str) -> Lane {
        board().lane(slug).unwrap().clone()
    }

    #[test]
    fn a_pull_request_is_named_by_its_bare_url_in_any_case() {
        let url = PullRequestUrl::parse;
        let named = url("https://github.com/Owner/Repo/pull/608").unwrap();
        assert_eq!(named.number, 608);
        for same in [
            "https://github.com/owner/repo/pull/608",
            "https://www.GitHub.com/OWNER/repo/pull/608",
        ] {
            assert_eq!(url(same).unwrap(), named, "{same}");
        }
        assert_ne!(
            url("https://github.com/owner/repo/pull/609").unwrap(),
            named
        );
        assert_ne!(
            url("https://github.com/owner/fork/pull/608").unwrap(),
            named
        );
        assert_ne!(
            url("https://ghe.example.com/owner/repo/pull/608").unwrap(),
            named
        );
        assert!(url("https://ghe.example.com:8443/team/app.rs/pull/7").is_ok());
        for bad in [
            "http://github.com/o/r/pull/1",
            "https://github.com/o/r/pull/1/",
            "https://github.com/o/r/pull/1/files",
            "https://github.com/o/r/pull/1?w=1",
            "https://github.com/o/r/pull/1#discussion_r9",
            "https://github.com/o/r/pull/01",
            "https://github.com/o/r/pull/0",
            "https://github.com/o/r/pulls/1",
            "https://github.com/o/r/issues/1",
            "https://github.com/o/pull/1",
            "https://github.com/o/../pull/1",
            "https://-github.com/o/r/pull/1",
            "https://github.com:x/o/r/pull/1",
            "https:///o/r/pull/1",
            "#608",
            "608",
            "https://github.com/o/r/pull/99999999999999999999999",
        ] {
            assert!(url(bad).is_err(), "{bad}");
        }
        let long = format!("https://github.com/o/{}/pull/1", "r".repeat(2100));
        assert!(url(&long).unwrap_err().contains("2048"));
    }

    #[test]
    fn a_card_carries_each_pull_request_once_in_any_spelling() {
        let mut card = ready_card();
        let now = Utc::now();
        let url = "https://github.com/Owner/Repo/pull/608";
        assert_eq!(card.pull_request("user", true, url, false, now), Ok(true));
        let [carried] = &card.pull_requests[..] else {
            panic!("{:?}", card.pull_requests)
        };
        assert_eq!(
            (
                carried.url.as_str(),
                carried.number,
                carried.added_by.as_str()
            ),
            (url, 608, "user"),
            "kept as given"
        );
        assert_eq!((carried.added_at, card.updated_at), (now, now));
        let later = now + chrono::Duration::seconds(5);
        assert_eq!(
            card.pull_request(
                "user",
                true,
                "https://github.com/owner/repo/pull/608",
                false,
                later
            ),
            Ok(false),
            "another spelling of one it carries"
        );
        assert_eq!(card.updated_at, now, "nothing changed");
        assert!(card.carries(
            &PullRequestUrl::parse("https://www.github.com/owner/REPO/pull/608").unwrap()
        ));
        assert_eq!(
            card.pull_request(
                "user",
                true,
                "https://github.com/owner/repo/pull/7",
                true,
                later
            ),
            Err(TaskError::NotCarried)
        );
        assert!(matches!(
            card.pull_request(
                "user",
                true,
                "https://github.com/owner/repo/pull/608/",
                true,
                later
            ),
            Err(TaskError::Invalid(_))
        ));
        assert_eq!(
            card.pull_request(
                "user",
                true,
                "https://github.com/OWNER/repo/pull/608",
                true,
                later
            ),
            Ok(true)
        );
        assert!(card.pull_requests.is_empty());
        assert_eq!(card.updated_at, later);
        for n in 1..=PULL_REQUESTS {
            let url = format!("https://github.com/o/r/pull/{n}");
            assert_eq!(
                card.pull_request("user", true, &url, false, later),
                Ok(true)
            );
        }
        assert!(matches!(
            card.pull_request(
                "user",
                true,
                "https://github.com/o/r/pull/999",
                false,
                later
            ),
            Err(TaskError::Invalid(_))
        ));
    }

    #[test]
    fn only_the_holder_or_the_person_changes_a_live_cards_pull_requests() {
        let mut card = ready_card();
        card.assignee = Some(AgentId::from("agent-1".to_owned()));
        let url = "https://github.com/o/r/pull/1";
        let now = Utc::now();
        assert_eq!(
            card.pull_request("agent-2", false, url, false, now),
            Err(TaskError::NotYours)
        );
        assert_eq!(
            card.pull_request("agent-1", false, url, false, now),
            Ok(true)
        );
        assert_eq!(card.pull_request("user", true, url, false, now), Ok(false));
        card.archived_at = Some(now);
        assert_eq!(
            card.pull_request("user", true, url, true, now),
            Err(TaskError::Archived)
        );
    }

    fn ready_card() -> Task {
        Task::new(
            ProjectId::from("p"),
            "Fix login",
            "Login works with SSO",
            Some(Column::Ready),
            "user",
            Vec::new(),
            Utc::now(),
        )
        .unwrap()
    }

    fn edit<'a>() -> TaskEdit<'a> {
        TaskEdit::default()
    }

    /// A card is a title and what done means, within bounds.
    #[test]
    fn a_card_is_a_bounded_title_and_acceptance() {
        assert_eq!(
            Task::new(
                ProjectId::from("p"),
                "  ",
                "",
                None,
                "user",
                Vec::new(),
                Utc::now()
            )
            .unwrap_err(),
            TaskError::Invalid("a card needs a title")
        );
        assert!(
            Task::new(
                ProjectId::from("p"),
                &"x".repeat(201),
                "",
                None,
                "user",
                Vec::new(),
                Utc::now()
            )
            .is_err()
        );
        assert!(
            Task::new(
                ProjectId::from("p"),
                "t",
                &"x".repeat(4001),
                None,
                "user",
                Vec::new(),
                Utc::now()
            )
            .is_err()
        );
        let card = Task::new(
            ProjectId::from("p"),
            " Fix login ",
            " when ",
            None,
            "user",
            Vec::new(),
            Utc::now(),
        )
        .unwrap();
        assert_eq!(
            (card.title.as_str(), card.acceptance.as_str(), card.column),
            ("Fix login", "when", Column::Backlog)
        );
        assert_eq!(Column::parse("In-Progress"), Some(Column::InProgress));
        assert_eq!(Column::parse("todo"), Some(Column::Ready));
        assert_eq!(Column::parse("canceled"), Some(Column::Cancelled));
        assert_eq!(Column::parse("elsewhere"), None);
    }

    /// The fields beside the words: a priority, a size, a due day, an
    /// outside blocker, a parent, blockers and tags, each within bounds;
    /// tags come out lowercase, sorted, once.
    #[test]
    fn a_card_carries_its_fields_within_bounds() {
        let card = Task::file(
            ProjectId::from("p"),
            NewTask {
                title: "Ship it".into(),
                priority: Priority::High,
                size: Some(Size::L),
                due: NaiveDate::from_ymd_opt(2026, 11, 1),
                tags: vec!["Bug".into(), "ui  polish".into(), "bug".into()],
                ..NewTask::default()
            },
            "user",
            Utc::now(),
        )
        .unwrap();
        assert_eq!(card.tags, ["bug", "ui-polish"]);
        assert_eq!((card.priority, card.size), (Priority::High, Some(Size::L)));
        let too_many = NewTask {
            title: "t".into(),
            tags: (0..9).map(|i| format!("t{i}")).collect(),
            ..NewTask::default()
        };
        assert!(Task::file(ProjectId::from("p"), too_many, "user", Utc::now()).is_err());
        let bad_tag = NewTask {
            title: "t".into(),
            tags: vec!["no/slash".into()],
            ..NewTask::default()
        };
        assert!(Task::file(ProjectId::from("p"), bad_tag, "user", Utc::now()).is_err());
        // Serialized, a plain card says no more than it did before fields.
        let plain = ready_card();
        let json = serde_json::to_value(&plain).unwrap();
        for absent in [
            "priority",
            "size",
            "due",
            "tags",
            "blocked_by",
            "lane",
            "rank",
            "key",
        ] {
            assert!(json.get(absent).is_none(), "{absent} on a plain card");
        }
        let back: Task = serde_json::from_value(json).unwrap();
        assert_eq!(back, plain);
    }

    /// A card named by the agent that takes it may sit in any open lane
    /// when nobody holds it: from Backlog it goes to the pull target, from
    /// Review it stays there, and either is then the taker's to move on. A
    /// held card, an ended one or an archived one is not taken that way.
    #[test]
    fn a_named_card_nobody_holds_is_taken_from_any_open_lane() {
        let board = board();
        let a = AgentId::from("a".to_owned());
        let b = AgentId::from("b".to_owned());
        let in_lane = |slug: &str| {
            let mut card = ready_card();
            card.place(&lane(slug), Utc::now());
            card
        };
        let mut backlog = in_lane("backlog");
        backlog
            .pull(&a, &board, true, &no_evidence(), Utc::now())
            .unwrap();
        assert_eq!(
            (backlog.assignee.as_ref(), backlog.column),
            (Some(&a), Column::InProgress)
        );
        assert!(
            backlog
                .move_to(a.as_str(), false, &lane("done"), Utc::now())
                .unwrap()
        );
        let mut review = in_lane("review");
        review
            .pull(&b, &board, true, &no_evidence(), Utc::now())
            .unwrap();
        assert_eq!(
            (review.assignee.as_ref(), review.column),
            (Some(&b), Column::Review)
        );
        // Held by another, ended, or archived: not taken by name either.
        let mut held = in_lane("backlog");
        held.assignee = Some(a.clone());
        assert!(
            held.pull(&b, &board, true, &no_evidence(), Utc::now())
                .is_err()
        );
        // Nor by its own holder once that hold lapsed: that is a take-over.
        let mut lapsed = in_lane("in_progress");
        lapsed.assignee = Some(a.clone());
        assert!(
            lapsed
                .pull(&a, &board, true, &no_evidence(), Utc::now())
                .is_err()
        );
        let mut done = in_lane("done");
        assert!(
            done.pull(&b, &board, true, &no_evidence(), Utc::now())
                .is_err()
        );
        let mut archived = in_lane("backlog");
        archived.archived_at = Some(Utc::now());
        assert_eq!(
            archived
                .pull(&b, &board, true, &no_evidence(), Utc::now())
                .unwrap_err(),
            TaskError::Archived
        );
        // Looking for work, the agent still takes only from the source.
        let mut skipped = in_lane("backlog");
        assert!(
            skipped
                .pull(&b, &board, false, &no_evidence(), Utc::now())
                .is_err()
        );
    }

    /// A refused pull says the hold-related step from where the card sits,
    /// whom it names and whether it was named: the same holder and
    /// presence give different steps in the pull source, a second Ready
    /// lane, Backlog and Blocked. A gone holder frees a named Backlog or
    /// Ready card first, never a Blocked one; blockers still apply.
    #[test]
    fn a_refused_pull_says_the_step_from_where_the_card_sits() {
        let now = Utc::now();
        let mut board = board();
        board.lanes.push(Lane::new(
            "later",
            "Later",
            Column::Ready,
            crate::board::Owner::Any,
        ));
        board.lanes.push(Lane::new(
            "blocked",
            "Blocked",
            Column::Blocked,
            crate::board::Owner::Any,
        ));
        let a = AgentId::from("a".to_owned());
        let b = AgentId::from("b".to_owned());
        let at = |slug: &str, assignee: Option<&AgentId>| {
            let mut card = ready_card();
            card.place(board.lane(slug).unwrap(), now);
            card.assignee = assignee.cloned();
            card
        };
        let of = |presence: Presence| Evidence {
            leases: &[],
            holder: Some(&a),
            presence,
            now,
        };
        // (lane, names a?, caller, named, presence) -> the pull's outcome
        let pull = |slug: &str, named_a: bool, caller: &AgentId, named: bool, presence| {
            let mut card = at(slug, named_a.then_some(&a));
            let freed = card.free_if_left(named, &of(presence));
            let evidence = of(presence);
            let outcome = card
                .pull(caller, &board, named, &evidence, now)
                .map(|()| freed.clone());
            (outcome, card)
        };
        let step = |outcome: Result<Option<AgentId>, TaskError>| match outcome {
            Err(TaskError::Taken { step, .. }) => Some(step),
            Ok(_) => None,
            Err(other) => panic!("{other:?}"),
        };
        let source = Step::MoveToSource {
            lane: "ready".to_owned(),
        };
        // The caller's own card: pulled again in the source, moved there
        // first from anywhere else.
        assert_eq!(step(pull("ready", true, &a, false, Presence::Live).0), None);
        assert_eq!(
            step(pull("later", true, &a, true, Presence::Live).0),
            Some(source.clone())
        );
        assert_eq!(
            step(pull("backlog", true, &a, true, Presence::Live).0),
            Some(source.clone())
        );
        assert_eq!(
            step(pull("blocked", true, &a, true, Presence::Live).0),
            Some(source)
        );
        // Another's live holder: released, wherever it waits.
        for slug in ["ready", "later", "backlog", "blocked"] {
            assert_eq!(
                step(pull(slug, true, &b, true, Presence::Live).0),
                Some(Step::Release),
                "{slug}"
            );
        }
        // A gone holder: a named Backlog or Ready card is free, and says
        // whom it was taken from; a Blocked one is not; an unnamed pull
        // takes nothing outside the source.
        for slug in ["ready", "later", "backlog"] {
            let (outcome, card) = pull(slug, true, &b, true, Presence::Ended);
            assert_eq!(outcome.unwrap(), Some(a.clone()), "{slug}");
            assert_eq!(card.assignee.as_ref(), Some(&b));
        }
        assert_eq!(
            step(pull("blocked", true, &b, true, Presence::Forgotten).0),
            Some(Step::Release)
        );
        assert_eq!(
            step(pull("backlog", false, &b, false, Presence::Unknown).0),
            Some(Step::PullByName)
        );
        // Being worked without the holder's lease: taken over by name.
        assert_eq!(
            step(pull("in_progress", true, &b, true, Presence::Live).0),
            Some(Step::TakeOverFrom { holder: a.clone() })
        );
        // Ended: reopened first.
        assert_eq!(
            step(pull("done", true, &b, true, Presence::Live).0),
            Some(Step::Reopen)
        );
        assert_eq!(
            step(pull("done", false, &b, true, Presence::Unknown).0),
            Some(Step::Reopen)
        );
        // A live lease: wait.
        let mut held = at("in_progress", Some(&a));
        let lease = crate::lease::Lease {
            id: crate::lease::LeaseId::generate(),
            resource: crate::lease::ResourceKey::new(format!("task:{}", held.id)),
            holder: a.clone(),
            mode: crate::lease::LeaseMode::Exclusive,
            acquired_at: now,
            held_since: None,
            change_seq: None,
            expires_at: now + chrono::Duration::hours(1),
            note: None,
            amount: 0,
            automatic: false,
            actor: None,
        };
        let leases = [lease.clone()];
        let evidence = Evidence {
            leases: &leases,
            holder: Some(&a),
            presence: Presence::Live,
            now,
        };
        assert_eq!(
            step(held.pull(&b, &board, true, &evidence, now).map(|()| None)),
            Some(Step::Wait {
                until: Some(lease.expires_at)
            })
        );
        // Blockers still apply to a free card: not a hold, no step.
        let mut waiting = at("ready", None);
        waiting.external_blocker = "vendor".into();
        assert!(matches!(
            waiting.pull(&b, &board, true, &of(Presence::Unknown), now),
            Err(TaskError::Invalid(_))
        ));
    }

    /// A take-over and a start derive the hold from the card as it stands:
    /// an expectation formed before the card changed takes nothing.
    #[test]
    fn a_take_over_or_start_reads_the_card_as_it_stands() {
        let now = Utc::now();
        let a = AgentId::from("a".to_owned());
        let b = AgentId::from("b".to_owned());
        let c = AgentId::from("c".to_owned());
        let mut card = ready_card();
        card.place(&lane("in_progress"), now);
        card.assignee = Some(a.clone());
        // It changed hands to c since a was seen lapsed: naming a takes nothing.
        card.assignee = Some(c.clone());
        let stale = Evidence {
            leases: &[],
            holder: Some(&a),
            presence: Presence::Ended,
            now,
        };
        assert!(matches!(
            card.take_over(&b, &a, &stale, now),
            Err(TaskError::Taken { claim: Claim::Lapsed { ref holder, presence: Presence::Unknown }, .. }) if holder == &c
        ));
        assert_eq!(card.assignee.as_ref(), Some(&c));
        // A start takes only a free card.
        assert!(matches!(
            card.start(&b, &no_evidence(), now),
            Err(TaskError::Taken { .. })
        ));
        let mut free = ready_card();
        free.start(&b, &no_evidence(), now).unwrap();
        assert_eq!(free.assignee.as_ref(), Some(&b));
        // An archived card whose hold lapsed is refused as archived, once
        // the name is right; the wrong name is refused as taken first.
        let mut archived = ready_card();
        archived.place(&lane("in_progress"), now);
        archived.assignee = Some(a.clone());
        archived.archived_at = Some(now);
        assert_eq!(
            archived.take_over(&b, &a, &no_evidence(), now).unwrap_err(),
            TaskError::Archived
        );
        assert!(matches!(
            archived.take_over(&b, &c, &no_evidence(), now),
            Err(TaskError::Taken { .. })
        ));
    }

    /// An identity repair rewrites whom the card names and who filed it,
    /// and nothing else.
    #[test]
    fn an_identity_repair_rewrites_only_the_names() {
        let old = AgentId::from("old".to_owned());
        let kept = AgentId::from("kept".to_owned());
        let mut card = ready_card();
        card.assignee = Some(old.clone());
        card.created_by = old.to_string();
        let before = card.clone();
        card.repair_identity(&old, &kept);
        assert_eq!(card.assignee.as_ref(), Some(&kept));
        assert_eq!(card.created_by, "kept");
        let mut expected = before;
        expected.assignee = Some(kept.clone());
        expected.created_by = "kept".into();
        assert_eq!(card, expected);
        let mut other = ready_card();
        other.assignee = Some(AgentId::from("third".to_owned()));
        let untouched = other.clone();
        other.repair_identity(&old, &kept);
        assert_eq!(other, untouched);
    }

    /// One pull, from the pull source, by the first taker; the second is
    /// told who holds it. A Backlog card is not ready to pull. A card the
    /// caller already holds in the pull source is theirs to pull again.
    #[test]
    fn a_pull_takes_a_ready_card_once() {
        let board = board();
        let mut card = ready_card();
        let a = AgentId::from("a".to_owned());
        let b = AgentId::from("b".to_owned());
        card.pull(&a, &board, false, &no_evidence(), Utc::now())
            .unwrap();
        assert_eq!(
            (card.assignee.as_ref(), card.column, card.lane.as_deref()),
            (Some(&a), Column::InProgress, Some("in_progress"))
        );
        assert_eq!(
            card.pull(&b, &board, false, &no_evidence(), Utc::now())
                .unwrap_err(),
            TaskError::Taken {
                assignee: Some(a.clone()),
                column: Column::InProgress,
                claim: Claim::Lapsed {
                    holder: a.clone(),
                    presence: Presence::Unknown
                },
                step: Step::TakeOverFrom { holder: a.clone() },
            }
        );
        let mut backlog = ready_card();
        backlog.column = Column::Backlog;
        assert_eq!(
            backlog
                .pull(&b, &board, false, &no_evidence(), Utc::now())
                .unwrap_err(),
            TaskError::Taken {
                assignee: None,
                column: Column::Backlog,
                claim: Claim::Free,
                step: Step::PullByName,
            }
        );
        // Back in Ready by its holder, still named theirs: theirs to pull.
        let mut stranded = ready_card();
        stranded.assignee = Some(a.clone());
        stranded
            .pull(&a, &board, false, &no_evidence(), Utc::now())
            .unwrap();
        assert_eq!(stranded.column, Column::InProgress);
        // Waiting on something off the board: not pulled.
        let mut waiting = ready_card();
        waiting.external_blocker = "vendor".into();
        assert!(
            waiting
                .pull(&a, &board, false, &no_evidence(), Utc::now())
                .is_err()
        );
        // Whoever takes it may say the wait is over, and only with a
        // reason: the wait is cleared, what it was comes back to be kept,
        // and the card is then pulled like any other.
        for no_reason in ["", "   "] {
            assert!(matches!(
                waiting.unblock(no_reason, &no_evidence()),
                Err(TaskError::Invalid(_))
            ));
        }
        assert!(matches!(
            waiting.unblock(&"x".repeat(UNBLOCK_REASON_CHARS + 1), &no_evidence()),
            Err(TaskError::Invalid(_))
        ));
        assert_eq!(
            waiting.external_blocker, "vendor",
            "refusals change nothing"
        );
        assert_eq!(
            waiting
                .unblock(" the vendor shipped ", &no_evidence())
                .unwrap(),
            "vendor"
        );
        assert!(waiting.external_blocker.is_empty());
        waiting
            .pull(&a, &board, false, &no_evidence(), Utc::now())
            .unwrap();
        assert_eq!(waiting.assignee.as_ref(), Some(&a));
        // Nothing to clear; and a card that names a holder is its holder's.
        assert!(matches!(
            ready_card().unblock("nothing was in the way", &no_evidence()),
            Err(TaskError::Invalid(_))
        ));
        let mut held = ready_card();
        held.external_blocker = "vendor".into();
        held.assignee = Some(b.clone());
        assert_eq!(
            held.unblock("the vendor shipped", &no_evidence())
                .unwrap_err(),
            TaskError::Taken {
                assignee: Some(b.clone()),
                column: Column::Ready,
                claim: Claim::Named {
                    holder: b.clone(),
                    presence: Presence::Unknown
                },
                step: Step::Release,
            }
        );
        assert_eq!(held.external_blocker, "vendor");
        // A take-over names whom the card is taken from: the wrong name,
        // or a card outside In progress/Review, takes nothing. The right
        // name passes the card where it sits — including to its own
        // holder, re-taking a lapsed hold.
        assert_eq!(
            backlog
                .take_over(&b, &a, &no_evidence(), Utc::now())
                .unwrap_err(),
            TaskError::Taken {
                assignee: None,
                column: Column::Backlog,
                claim: Claim::Free,
                step: Step::PullByName,
            }
        );
        card.move_to("a", false, &lane("review"), Utc::now())
            .unwrap();
        assert_eq!(
            card.take_over(&b, &b, &no_evidence(), Utc::now())
                .unwrap_err(),
            TaskError::Taken {
                assignee: Some(a.clone()),
                column: Column::Review,
                claim: Claim::Lapsed {
                    holder: a.clone(),
                    presence: Presence::Unknown
                },
                step: Step::TakeOverFrom { holder: a.clone() },
            }
        );
        card.take_over(&a, &a, &no_evidence(), Utc::now()).unwrap();
        assert_eq!(card.assignee.as_ref(), Some(&a), "re-taken by its holder");
        card.take_over(&b, &a, &no_evidence(), Utc::now()).unwrap();
        assert_eq!(
            (card.assignee.as_ref(), card.column),
            (Some(&b), Column::Review),
            "taken over where it sat"
        );
    }

    /// A pull on a board with its own lanes takes the card from the pull
    /// source into the pull target, by slug.
    #[test]
    fn a_pull_follows_the_boards_lanes() {
        let board = Board::from_template(ProjectId::from("p"), "w", "W", "agents", "P", Utc::now())
            .unwrap();
        let mut card = ready_card();
        card.lane = Some("approved".into());
        let a = AgentId::from("a".to_owned());
        card.pull(&a, &board, false, &no_evidence(), Utc::now())
            .unwrap();
        assert_eq!(
            (card.column, card.lane.as_deref()),
            (Column::InProgress, Some("analyst"))
        );
        // Into UAT, a second Review lane, by name.
        let uat = board.resolve("UAT").unwrap();
        assert!(card.move_to("a", false, uat, Utc::now()).unwrap());
        assert_eq!(
            (card.column, card.lane.as_deref()),
            (Column::Review, Some("uat"))
        );
        assert!(
            !card.move_to("a", false, uat, Utc::now()).unwrap(),
            "a move to where it is changes nothing"
        );
    }

    /// Anybody moves a card, and a move never hands it over: it stays its
    /// assignee's through Review and Done whoever moved it. Moved back to
    /// Ready or Backlog it is released, unless its own assignee put it
    /// there.
    #[test]
    fn anybody_moves_a_card_and_it_stays_its_assignees() {
        let board = board();
        let mut card = ready_card();
        let a = AgentId::from("a".to_owned());
        card.pull(&a, &board, false, &no_evidence(), Utc::now())
            .unwrap();
        assert!(
            card.move_to("b", false, &lane("review"), Utc::now())
                .unwrap(),
            "another agent moves it"
        );
        assert_eq!(
            (card.assignee.as_ref(), card.column),
            (Some(&a), Column::Review),
            "and it is still its assignee's"
        );
        card.move_to("a", false, &lane("in_progress"), Utc::now())
            .unwrap();
        card.move_to("a", false, &lane("ready"), Utc::now())
            .unwrap();
        assert_eq!(
            (card.assignee.as_ref(), card.column),
            (Some(&a), Column::Ready),
            "put back by its assignee, it stays theirs"
        );
        card.pull(&a, &board, false, &no_evidence(), Utc::now())
            .unwrap();
        card.move_to("b", false, &lane("ready"), Utc::now())
            .unwrap();
        assert_eq!(
            (card.assignee.as_ref(), card.column),
            (None, Column::Ready),
            "put back by another agent, it is released"
        );
        card.pull(&a, &board, false, &no_evidence(), Utc::now())
            .unwrap();
        card.move_to("b", false, &lane("done"), Utc::now()).unwrap();
        assert_eq!(
            card.assignee.as_ref(),
            Some(&a),
            "done stays theirs, for the record"
        );
        card.move_to("user", true, &lane("ready"), Utc::now())
            .unwrap();
        assert_eq!(
            (card.assignee.as_ref(), card.column),
            (None, Column::Ready),
            "released for the next taker"
        );
        let b = AgentId::from("b".to_owned());
        card.pull(&b, &board, false, &no_evidence(), Utc::now())
            .unwrap();
        // Edits: the holder edits words, the person reassigns; an archived
        // card is done with.
        assert_eq!(
            card.update(
                "a",
                false,
                TaskEdit {
                    title: Some("x"),
                    ..edit()
                },
                Utc::now()
            )
            .unwrap_err(),
            TaskError::NotYours
        );
        let changed = card
            .update(
                "b",
                false,
                TaskEdit {
                    title: Some("Fix login properly"),
                    priority: Some(Priority::High),
                    ..edit()
                },
                Utc::now(),
            )
            .unwrap();
        assert_eq!(changed, ["title", "priority"]);
        assert_eq!(
            card.update(
                "b",
                false,
                TaskEdit {
                    assignee: Some(None),
                    ..edit()
                },
                Utc::now()
            )
            .unwrap_err(),
            TaskError::NotYours
        );
        card.update(
            "user",
            true,
            TaskEdit {
                acceptance: Some("SSO and password"),
                assignee: Some(Some(a.clone())),
                ..edit()
            },
            Utc::now(),
        )
        .unwrap();
        assert_eq!(
            (card.title.as_str(), card.assignee.as_ref()),
            ("Fix login properly", Some(&a))
        );
        assert!(
            card.update("user", true, edit(), Utc::now())
                .unwrap()
                .is_empty(),
            "nothing said, nothing changed"
        );
        assert_eq!(
            card.archive("b", false, Utc::now()).unwrap_err(),
            TaskError::NotYours
        );
        card.move_to("a", false, &lane("done"), Utc::now()).unwrap();
        card.archive("a", false, Utc::now()).unwrap();
        assert!(card.archived_at.is_some());
        assert_eq!(
            card.move_to("user", true, &lane("ready"), Utc::now())
                .unwrap_err(),
            TaskError::Archived
        );
        assert_eq!(
            card.pull(&b, &board, false, &no_evidence(), Utc::now())
                .unwrap_err(),
            TaskError::Archived
        );
        assert_eq!(
            card.unarchive(false, Utc::now()).unwrap_err(),
            TaskError::NotYours
        );
        card.unarchive(true, Utc::now()).unwrap();
        assert!(card.archived_at.is_none() && card.column == Column::Done);
    }

    /// A card cannot wait on itself, directly or around a loop.
    #[test]
    fn blockers_and_parents_never_close_a_loop() {
        let mut card = ready_card();
        let own = card.id.clone();
        assert_eq!(
            card.update(
                "user",
                true,
                TaskEdit {
                    blocked_by: Some(vec![own.clone()]),
                    ..edit()
                },
                Utc::now()
            )
            .unwrap_err(),
            TaskError::Cycle
        );
        // a waits on b, b on c: c waiting on a closes the loop.
        let (a, b, c) = (
            TaskId::from("a".to_owned()),
            TaskId::from("b".to_owned()),
            TaskId::from("c".to_owned()),
        );
        let edges = |id: &TaskId| match id.as_str() {
            "a" => vec![b.clone()],
            "b" => vec![c.clone()],
            _ => Vec::new(),
        };
        assert!(closes_cycle(&c, std::slice::from_ref(&a), edges));
        assert!(!closes_cycle(&a, std::slice::from_ref(&c), edges));
    }

    /// Comments are their author's to edit, theirs or the person's to
    /// delete, and keep their place once deleted.
    #[test]
    fn comments_are_bounded_and_owned() {
        let card = ready_card();
        assert!(Comment::new(&card, "a", "  ", None, Utc::now()).is_err());
        let mut comment = Comment::new(&card, "a", "Tests pass", None, Utc::now()).unwrap();
        assert_eq!(
            comment.edit("b", "x", Utc::now()).unwrap_err(),
            TaskError::NotYours
        );
        comment.edit("a", "Tests pass on CI", Utc::now()).unwrap();
        assert!(comment.edited_at.is_some());
        assert_eq!(
            comment.delete("b", false, Utc::now()).unwrap_err(),
            TaskError::NotYours
        );
        comment.delete("user", true, Utc::now()).unwrap();
        assert!(comment.body.is_empty() && comment.deleted_at.is_some());
        assert!(comment.edit("a", "again", Utc::now()).is_err());
    }
}
