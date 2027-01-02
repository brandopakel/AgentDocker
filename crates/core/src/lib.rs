//! Core types and coordination primitives shared by `agentd` and its clients.
//!
//! Everything in this crate is pure data and pure logic: no I/O, no async, no
//! clocks. Callers pass `now` explicitly so the state machines are trivially
//! testable and deterministic.

pub mod access;
pub mod agent;
pub mod agentfile;
pub mod board;
pub mod brief;
pub mod card_state;
pub mod change;
pub mod config;
pub mod conversation;
pub mod crew;
pub mod desktop_report;
pub use conversation::{
    ArchivedMessage, ConversationId, ConversationKind, ConversationSummary, ReadCursor,
};
pub mod elicitation;
pub mod event;
pub mod evidence;
pub mod hold;
pub use elicitation::{FormField, FormKind, McpForm};
pub mod idempotency;
pub mod identity;
pub mod input;
pub use input::{
    AdapterContact, AdapterKind, CONTROLLER_BIND_GRACE, CONTROLLER_KILL_AFTER, CONTROLLER_RESTARTS,
    CONTROLLER_STABLE, ControllerLaunch, ControllerRestart, ControllerStep, InputBinding,
    InputDelivery, InputReadiness, InputReceipt, InputReport, ProcessIdentity, ProviderGeneration,
    ReceivedInput, controller_backoff,
};
pub mod journal;
pub mod judgment;
pub mod lease;
pub mod link;
pub mod memory;
pub mod message;
pub mod model_choice;
pub mod model_maker;
pub mod notification;
pub mod paths;
pub mod permissions;
pub mod project;
pub mod protocol;
pub mod provider;
pub mod pty_channel;
pub mod task;
pub mod team;
pub mod timing;
pub mod tone;
pub use provider::{
    ClearedBy, ProviderAvailability, ProviderIssue, ProviderIssueKind, ProviderReport,
    ProviderStanding, provider_block,
};
pub use pty_channel::{
    PtyChannelPause, PtyChannelRecord, PtyChannelReport, PtyChannelSurface, PtyPauseKind,
    PtyScreenObservation,
};
pub use team::{Team, TeamMembership, TeamRole, Teammate};
pub use tone::Tone;
pub mod registry;
pub mod repo;
pub mod restart;
pub mod secret;
pub mod seed;
pub mod setup;

pub use agent::{
    AgentId, AgentRecord, AgentSpec, AgentStatus, DiscoveredProcess, ProviderThread, RestartPolicy,
    RunEnd, SessionContact, SessionKey, StopIntent, ThreadRef, ThreadSource, VcsState, short,
};
pub mod codex_thread;
pub use board::{Board, Lane};
pub mod plan;
pub use plan::{Plan, PlanStatus, ProjectFile};
pub mod rule;
pub use rule::{Rule, RuleAction, Trigger};
pub mod role;
pub mod search;
pub mod tag;
pub use change::{Attribution, Change, ChangeKind, Overlap, OverlapParty, overlaps};
pub use event::{Event, EventCursor, EventKind, LaunchGrantExpiry, WaitOutcome};
pub use journal::{Digest, DigestBudget, JournalEntry, JournalFilter, JournalKind, SummarySource};
pub use lease::{
    ClaimRequest, Claimed, Lease, LeaseError, LeaseId, LeaseMode, LeaseTable, ReleaseAnswer,
    ReleaseRequest, ResourceKey,
};
pub use link::{Link, LinkKind};
pub use message::{
    ALLOW_FOR_SESSION, AnswerKind, AnswerRoute, CloseReason, Destination, Envelope, HUMAN,
    HUMAN_RUNTIME, HeldDecision, HeldMessage, MessageId, Question, QuestionAnswer, QuestionEnding,
    QuestionFileChange, QuestionFileChangeKind, QuestionForm, QuestionKind, QuestionOption,
    QuestionPresentation, RELEASE_REQUEST_KIND, RELEASE_RESPONSE_KIND, StaleAction,
    mcp_url_authority, topic_matches,
};
pub use notification::NotificationTarget;
pub use permissions::{
    QuestionFileSystemPermissions, QuestionNetworkPermissions, QuestionPermissionAccess,
    QuestionPermissionEntry, QuestionPermissionPath, QuestionPermissions,
};
pub use project::{Pause, ProjectId, ProjectRef, ProjectSource};
pub use protocol::DigestRequest;
pub use protocol::{ErrorCode, LaunchRole, Request, Response};
pub use registry::{Registry, RegistryError};
pub use role::{RoleColor, RoleDef};
pub use tag::{Tag, TagColor};
pub use task::{
    Column, Comment, CommentId, NewTask, Priority, Size, Task, TaskAction, TaskEntry, TaskId,
};
pub use timing::{CardTimes, LaneTime, Stay};
pub use topic::{TopicCursor, TopicPost};

pub mod policy;
pub use policy::{InboundRuling, Policy, Ruling, Trust};

pub mod editor;
pub mod multiplexer;
pub mod terminal;
pub mod topic;
pub mod typing;

pub mod contest;
pub use contest::{Contest, ContestId, Entry, Measure, Metric, Standing};

pub mod wait;
pub use wait::{
    Activity, ActivityObservation, ActivitySource, AgentActivity, Blocked, Judged,
    ReportedActivity, TurnEndKind, WaitQueue, WaitReason, Waiter,
};

pub mod standing;
pub mod status;
pub use status::IdentityStatus;
pub mod working_set;
pub use working_set::{ReadMark, StalePath};

pub mod delivery;
pub mod docker_agent;
pub mod gate;
pub mod readiness;
pub mod recovery;
pub mod review;
pub mod send_readiness;
pub mod session;
pub mod verification;
pub use recovery::{Checkpoint, Recovery, Validation};
pub use send_readiness::{RecipientReadiness, SendIssue, SendReadiness};

pub mod handoff;
pub use handoff::{HandoffBundle, HandoffDiff};

pub mod runtime;
pub mod target;
pub mod usage;
pub use runtime::{Capability, RuntimeInfo, SupportTier, Wiring};
pub mod webhook;
pub use webhook::{AttemptResult, WebhookAttempt};

pub mod channel;
pub use channel::{Channel, ChannelId, ChannelSubject, Decision, Review, Verdict};
pub mod container;
pub use container::{ContainerEngine, ImageBuild, ImageBuildSpec};
