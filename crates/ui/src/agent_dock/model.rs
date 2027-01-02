//! Pure view model, layout rules and accessibility structure for AgentDocker's dock.
//!
//! Every platform renderer draws strictly from [`DockViewModel`] and nothing else.
//! The model carries no timestamps, durations or ticking text so [`PartialEq`]
//! diffing skips every redraw while nothing visible changes.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use agentdocker_core::model_maker::AvatarSpec;
use agentdocker_core::standing::{Need, Standing};
use agentdocker_core::{MessageId, RoleColor};
use chrono::{DateTime, Local, Utc};

use crate::app::logos::Logo;
use crate::app::style::{Colors, role_tone};
use crate::theme::{DockScreen, DockSettings};

/// First mention where macOS's own Dock could be confused with it.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const FIRST_MENTION: &str = "AgentDocker's dock";
/// The pause reason agents read when paused from the dock.
pub const PAUSE_REASON: &str = "Paused by the person, from the dock";
/// Maximum avatars drawn in the pill before the `+N` overflow chip.
pub const MAX_PILL_AVATARS: usize = 8;
/// Maximum age for an ended session with an outstanding notice (held messages,
/// failure, or unseen finish) to appear in AgentDocker's dock and in the
/// project rail's `Needs you` count. Older ended sessions stay in Earlier only.
pub const ENDED_DOCK_WINDOW: chrono::Duration = chrono::Duration::hours(24);

/// What AgentDocker's dock shows for one non-human, non-folded session record
/// at a given point in time (`now`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockPresence {
    /// Not shown in the dock at all (no avatar, badge, count, or card).
    Hidden,
    /// Shown in the dock with this standing. `expires_at` is
    /// `Some(finished_at + 24h)` for ended records so the app can arm a single
    /// expiry timer with zero polling.
    Shown {
        standing: Standing,
        expires_at: Option<DateTime<Utc>>,
    },
}

/// Pure rule deciding what the dock (and the project rail's `Needs you` count)
/// shows for one session record at `now`:
///
/// - `Standing::Ended` (including dismissed notices) is always `Hidden`.
/// - Live present sessions (`is_live == true`) with non-`Ended` standing are
///   `Shown` with no expiry.
/// - Ended sessions (`is_live == false`) with non-`Ended` standing are `Shown`
///   only when `finished_at` is present and at most 24 hours before `now`
///   (`now - finished_at <= 24h`). Missing `finished_at` counts as old.
pub fn dock_presence(
    standing: Standing,
    is_live: bool,
    finished_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> DockPresence {
    if standing == Standing::Ended {
        return DockPresence::Hidden;
    }
    if is_live {
        return DockPresence::Shown {
            standing,
            expires_at: None,
        };
    }
    let Some(ended_at) = finished_at else {
        return DockPresence::Hidden;
    };
    if now.signed_duration_since(ended_at) <= ENDED_DOCK_WINDOW {
        DockPresence::Shown {
            standing,
            expires_at: Some(ended_at + ENDED_DOCK_WINDOW),
        }
    } else {
        DockPresence::Hidden
    }
}

/// Non-ticking local timestamp label for an ended session card/row (for example
/// `"Ended Jan 1, 22:15"`). Stable across minutes so resting redraws stay zero.
pub fn format_ended_at(finished_at: DateTime<Utc>) -> String {
    finished_at
        .with_timezone(&Local)
        .format("Ended %b %-d, %H:%M")
        .to_string()
}

/// Platform-neutral RGBA colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub fn from_iced(color: iced::Color) -> Self {
        Self {
            r: (color.r.clamp(0.0, 1.0) * 255.0).round() as u8,
            g: (color.g.clamp(0.0, 1.0) * 255.0).round() as u8,
            b: (color.b.clamp(0.0, 1.0) * 255.0).round() as u8,
            a: (color.a.clamp(0.0, 1.0) * 255.0).round() as u8,
        }
    }
}

/// Appearance tokens derived from the app's active theme.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DockTheme {
    pub dark: bool,
    pub pill_bg: Rgba,
    pub card_bg: Rgba,
    pub raised_bg: Rgba,
    pub border: Rgba,
    pub text: Rgba,
    pub muted: Rgba,
    pub amber: Rgba,
    pub red: Rgba,
    pub green: Rgba,
    pub accent: Rgba,
    pub primary_bg: Rgba,
    pub primary_fg: Rgba,
    pub neutral_ring: Rgba,
}

impl DockTheme {
    pub fn from_dark(dark: bool) -> Self {
        let c = Colors::new(dark);
        Self {
            dark,
            pill_bg: if dark {
                Rgba::new(0x1b, 0x1c, 0x20, 0xf2)
            } else {
                Rgba::new(0xf9, 0xf9, 0xf7, 0xf5)
            },
            card_bg: Rgba::from_iced(c.overlay),
            raised_bg: Rgba::from_iced(c.raised),
            border: Rgba::from_iced(if dark { c.line_strong } else { c.line }),
            text: Rgba::from_iced(c.text),
            muted: Rgba::from_iced(c.muted),
            amber: Rgba::from_iced(c.amber),
            red: Rgba::from_iced(c.red),
            green: Rgba::from_iced(c.green),
            accent: Rgba::from_iced(c.accent),
            primary_bg: Rgba::from_iced(c.primary),
            primary_fg: Rgba::from_iced(c.on_primary),
            neutral_ring: Rgba::from_iced(c.line_strong),
        }
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn ring_rgba(self, ring: RingColor) -> Rgba {
        match ring {
            RingColor::Amber => self.amber,
            RingColor::Role(color) => {
                let (_, ink) = role_tone(color, self.dark);
                Rgba::from_iced(ink)
            }
            RingColor::Neutral => self.neutral_ring,
        }
    }
}

/// The geometric badge drawn on each avatar in the open dock and list.
///
/// Mapped one-to-one from core's [`Standing`] with project pause drawn as an
/// overlay on `Working`, `Running` and `Idle`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BadgeShape {
    /// Needs you (`Question`, `Prompt`, `Delivery`): amber diamond.
    DiamondAmber,
    /// Failed and unseen: cross.
    Cross,
    /// Working: triangle.
    Triangle,
    /// Parked on another agent's lease: square.
    Square,
    /// Starting: three dots.
    ThreeDots,
    /// Finished, not yet looked at: tick.
    Tick,
    /// Live with no fresh activity report: filled dot (never drawn as idle).
    FilledDot,
    /// Live and explicitly reported quiet (`Activity::Idle`): hollow ring.
    Ring,
    /// Project pause overlay on `Working`, `Running` or `Idle`: pause bars.
    PauseBars,
}

impl BadgeShape {
    /// Map core's [`Standing`] and project-pause overlay to a badge shape.
    /// Returns `None` for [`Standing::Ended`], which is excluded from the dock.
    pub fn for_standing(standing: Standing, project_paused: bool) -> Option<Self> {
        match standing {
            Standing::NeedsYou(_) => Some(Self::DiamondAmber),
            Standing::Failed => Some(Self::Cross),
            Standing::FinishedUnseen => Some(Self::Tick),
            Standing::Working => Some(if project_paused {
                Self::PauseBars
            } else {
                Self::Triangle
            }),
            Standing::Running => Some(if project_paused {
                Self::PauseBars
            } else {
                Self::FilledDot
            }),
            Standing::Idle => Some(if project_paused {
                Self::PauseBars
            } else {
                Self::Ring
            }),
            Standing::Starting => Some(Self::ThreeDots),
            Standing::Parked => Some(Self::Square),
            Standing::Ended => None,
        }
    }
}

/// The ring colour around an avatar disc.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RingColor {
    /// Always amber while the agent needs the person.
    Amber,
    /// The agent's primary role colour.
    Role(RoleColor),
    /// Neutral border when the agent holds no role.
    Neutral,
}

/// Question waiting on the person, answerable in place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionCard {
    pub question_id: MessageId,
    pub prompt: String,
    pub options: Vec<String>,
    pub allow_free_text: bool,
    pub multi_select: bool,
    pub sending: bool,
    pub error: Option<String>,
}

/// Permission prompt or terminal dialog waiting in the tool's own terminal.
/// Uniform shape across every supported runtime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptCard {
    pub summary: String,
    pub detail: Option<String>,
}

/// Held delivery or provider block carrying the one fix command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryCard {
    pub reason: String,
    pub hint: String,
    pub copy_command: Option<String>,
    /// True for ended sessions whose notice can be dismissed for good
    /// (persisted via the same dismissal the app's row uses).
    pub can_dismiss: bool,
}

/// What waits on the person for a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WaitCard {
    Question(QuestionCard),
    Prompt(PromptCard),
    Delivery(DeliveryCard),
}

/// Raw snapshot of one non-ended agent fed from `App` into the pure dock builder.
#[derive(Clone, Debug)]
pub struct AgentInput {
    pub id: String,
    pub name: String,
    pub project_root: Option<String>,
    pub project_name: Option<String>,
    pub project_paused: bool,
    pub runtime: String,
    pub tool_label: String,
    pub effective_model: Option<String>,
    pub role_names: Vec<String>,
    pub role_color: Option<RoleColor>,
    pub standing: Standing,
    pub reading: String,
    pub limit_reading: Option<String>,
    pub wait: Option<WaitCard>,
    pub wait_key: Option<String>,
    pub wait_since_order: i64,
    pub created_order: i64,
    pub is_live: bool,
    /// Non-ticking ended timestamp label (for example `"Ended Jan 1, 22:15"`)
    /// when `!is_live`, `None` for live sessions.
    pub ended_at_label: Option<String>,
}

/// One non-ended agent rendered in the dock pill, list and cards.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DockAgent {
    pub id: String,
    pub name: String,
    /// Includes ` · <project>` when another shown agent in a different project
    /// carries the same name, and ` (ended)` when an ended session shares a
    /// name with a live session so the two cannot be mistaken for each other.
    pub disambiguated_name: String,
    pub project_root: Option<String>,
    pub project_name: Option<String>,
    pub project_paused: bool,
    pub runtime: String,
    pub tool_label: String,
    pub effective_model: Option<String>,
    pub avatar: AvatarSpec,
    pub primary_logo: Option<Logo>,
    pub corner_logo: Option<Logo>,
    pub role_names: Vec<String>,
    pub role_color: Option<RoleColor>,
    pub ring_color: RingColor,
    pub standing: Standing,
    pub badge: BadgeShape,
    pub reading: String,
    pub limit_reading: Option<String>,
    pub spoken_name: String,
    pub tooltip: String,
    pub wait: Option<WaitCard>,
    pub wait_key: Option<String>,
    pub is_live: bool,
    pub ended_at_label: Option<String>,
}

/// One project listed in the Pause everything confirmation card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PauseProjectItem {
    pub root: String,
    pub name: String,
    pub already_paused: bool,
    pub pending: bool,
    pub error: Option<String>,
}

/// Data for the Pause everything confirmation card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PauseAllModel {
    pub reason: String,
    pub projects: Vec<PauseProjectItem>,
    pub any_unpaused: bool,
}

/// Which card is open under the dock (carries a top-edge pointer aimed at its source).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CardTarget {
    Agent(String),
    PauseAll,
}

/// Visual state of AgentDocker's dock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DockSurface {
    /// Quiet pill at rest: avatars only, no badges, no corner marks, no text.
    Resting,
    /// Expanded pill: mark, avatars with badges and corner marks, header phrase, pause control.
    Open,
    /// Expanded pill + scrollable list of every non-ended session (no top-edge pointer).
    List,
    /// Expanded pill + anchored card with a top-edge pointer aimed at its avatar or pause control.
    Card(CardTarget),
}

/// Fixture-only test mode for distinguishing a benchmark or automated test dock
/// from the person's live dock. Always `Off` in normal runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DockTestMode {
    #[default]
    Off,
    /// Real panel rendered beneath normal windows, labeled as test data.
    Beneath,
    /// Floating panel for explicit layer/geometry checks, labeled as test data.
    Floating,
}

/// One connected display exposed by the platform for Settings -> Which screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayChoice {
    pub id: u32,
    pub name: String,
    pub is_primary: bool,
}

/// Complete, pure, diffable view model consumed by platform renderers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DockViewModel {
    pub theme: DockTheme,
    pub surface: DockSurface,
    pub header_word: String,
    pub all_paused: bool,
    pub needs_you_count: usize,
    /// Every non-ended agent in display order; the pill draws up to
    /// [`MAX_PILL_AVATARS`], the list draws all of them.
    pub agents: Vec<DockAgent>,
    pub overflow_count: usize,
    pub overflow_needs_you: bool,
    pub pause_all: PauseAllModel,
    pub hide_in_fullscreen: bool,
    pub screen: DockScreen,
    /// One-shot assistive announcement when a list or card opens.
    pub announcement: Option<String>,
    /// True only for explicit fixture/benchmark runs (`--test-dock*`), never in
    /// normal user sessions.
    pub test_data: bool,
    /// When `true`, render beneath normal windows instead of floating above them.
    pub test_beneath: bool,
}

/// Interaction actions sent back from a native dock renderer to `App::update`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DockAction {
    HoverChanged(bool),
    ToggleList,
    OpenAgentCard(String),
    CloseOverlay,
    AnswerChoice {
        question_id: MessageId,
        value: String,
    },
    AnswerText {
        question_id: MessageId,
        text: String,
    },
    CopyCommand(String),
    DismissDelivery(String),
    OpenSession(String),
    OpenPauseAll,
    ConfirmPauseAll,
    FocusMainWindow,
    KeyboardFocusChanged(bool),
    MainWindowFrontmostChanged(bool),
}

/// Role in the dock's accessibility tree (mirrored directly to macOS `NSAccessibility`
/// and Linux AccessKit, and unit-tested directly from [`DockViewModel`]).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessibleRole {
    Toolbar,
    Button,
    List,
    Group,
    TextField,
}

/// One accessible control derived from [`DockViewModel`].
/// Decorative geometry (including the card's top-edge pointer) is omitted.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessibleNode {
    pub id: String,
    pub role: AccessibleRole,
    pub label: String,
    pub value: Option<String>,
}

/// Transient UI state owned by `App` for AgentDocker's dock.
#[derive(Clone, Debug)]
pub struct DockUiState {
    pub hovered: bool,
    pub keyboard_focused: bool,
    pub list_open: bool,
    pub open_card: Option<CardTarget>,
    /// The single authoritative surface last returned by [`Self::build`],
    /// covering both manually opened and auto-opened overlays so close,
    /// avatar toggle, and `Open session` always act on what is actually shown.
    pub last_surface: DockSurface,
    /// Wait key active when the person manually opened an agent card, so
    /// answering that wait anywhere closes the card cleanly.
    open_card_wait_key: Option<String>,
    open_card_wait_bound: bool,
    /// `(agent_id, wait_key)` pairs the person explicitly closed (or already
    /// saw while the main window was in front) so the same unchanged waits do
    /// not pop open by themselves; any new wait key still opens normally.
    pub dismissed_waits: HashSet<(String, String)>,
    /// Slot order frozen while the pointer hovers the dock or a card is open,
    /// so avatars never move under the pointer or detach from a card's arrow.
    pub frozen_order: Vec<String>,
    /// Tracks the last surface announced to assistive technology so each list
    /// or card open announces once.
    last_announced_surface: Option<DockSurface>,
    /// Per-project refusal errors from the latest Pause everything attempt.
    pub pause_errors: BTreeMap<String, String>,
    /// Projects whose pause was submitted from the dock and awaits reply.
    pub pause_pending: BTreeSet<String>,
    /// Explicit fixture/benchmark mode (`Off` in normal runs).
    pub test_mode: DockTestMode,
}

impl Default for DockUiState {
    fn default() -> Self {
        Self {
            hovered: false,
            keyboard_focused: false,
            list_open: false,
            open_card: None,
            last_surface: DockSurface::Resting,
            open_card_wait_key: None,
            open_card_wait_bound: false,
            dismissed_waits: HashSet::new(),
            frozen_order: Vec::new(),
            last_announced_surface: None,
            pause_errors: BTreeMap::new(),
            pause_pending: BTreeSet::new(),
            test_mode: DockTestMode::Off,
        }
    }
}

impl DockUiState {
    /// Whether avatar positions must stay frozen right now.
    pub fn order_locked(&self) -> bool {
        self.hovered
            || self.keyboard_focused
            || self.open_card.is_some()
            || matches!(self.last_surface, DockSurface::Card(_))
    }

    pub fn open_list(&mut self) {
        self.list_open = true;
        self.open_card = None;
        self.open_card_wait_key = None;
        self.open_card_wait_bound = false;
    }

    pub fn toggle_list(&mut self, agents: &[DockAgent]) {
        if self.list_open || matches!(self.last_surface, DockSurface::List) {
            self.close_overlay(agents);
        } else {
            self.open_list();
        }
    }

    pub fn open_agent_card(&mut self, agent_id: String, agents: &[DockAgent]) {
        if self.last_surface == DockSurface::Card(CardTarget::Agent(agent_id.clone())) {
            self.close_overlay(agents);
            return;
        }
        self.list_open = false;
        self.open_card = Some(CardTarget::Agent(agent_id));
        self.open_card_wait_key = None;
        self.open_card_wait_bound = false;
    }

    pub fn open_pause_all(&mut self, agents: &[DockAgent]) {
        if self.last_surface == DockSurface::Card(CardTarget::PauseAll) {
            self.close_overlay(agents);
            return;
        }
        self.list_open = false;
        self.open_card = Some(CardTarget::PauseAll);
        self.open_card_wait_key = None;
        self.open_card_wait_bound = false;
    }

    /// Close the open list or card (whether opened manually or by auto-open),
    /// quieting auto-open for every active `(agent_id, wait_key)` present at
    /// this moment so nothing pops back open until a new need arrives.
    pub fn close_overlay(&mut self, agents: &[DockAgent]) {
        let active_waits: HashSet<(String, String)> = agents
            .iter()
            .filter_map(|agent| {
                agent
                    .wait_key
                    .as_ref()
                    .map(|wait_key| (agent.id.clone(), wait_key.clone()))
            })
            .collect();
        self.dismissed_waits
            .retain(|pair| active_waits.contains(pair));
        for pair in active_waits {
            self.dismissed_waits.insert(pair);
        }
        self.list_open = false;
        self.open_card = None;
        self.open_card_wait_key = None;
        self.open_card_wait_bound = false;
        self.last_surface = if self.hovered || self.keyboard_focused {
            DockSurface::Open
        } else {
            DockSurface::Resting
        };
    }

    /// Suppress waits that arrive while the app's own main window is frontmost
    /// so switching away later does not auto-open a card for something the
    /// person already saw in the main window.
    pub fn suppress_waits(&mut self, active_waits: &[(String, String)]) {
        let active_set: HashSet<(String, String)> = active_waits.iter().cloned().collect();
        self.dismissed_waits
            .retain(|pair| active_set.contains(pair));
        for pair in active_waits {
            self.dismissed_waits.insert(pair.clone());
        }
        self.list_open = false;
        self.open_card = None;
        self.open_card_wait_key = None;
        self.open_card_wait_bound = false;
        self.last_surface = DockSurface::Resting;
        self.last_announced_surface = None;
    }

    /// Build the complete [`DockViewModel`] from current daemon/app snapshots.
    pub fn build(
        &mut self,
        inputs: Vec<AgentInput>,
        pause_projects: Vec<PauseProjectItem>,
        settings: &DockSettings,
        dark: bool,
    ) -> DockViewModel {
        // Detect duplicate names across distinct projects, and names held by a
        // live session so an ended session of the same name cannot be mistaken
        // for the live one.
        let mut projects_per_name: HashMap<String, HashSet<Option<String>>> = HashMap::new();
        let mut live_names: HashSet<String> = HashSet::new();
        for input in &inputs {
            if BadgeShape::for_standing(input.standing, input.project_paused).is_none() {
                continue;
            }
            projects_per_name
                .entry(input.name.clone())
                .or_default()
                .insert(input.project_root.clone());
            if input.is_live {
                live_names.insert(input.name.clone());
            }
        }

        // Convert to DockAgent, dropping Standing::Ended.
        let mut built: Vec<(DockAgent, i64, i64)> = Vec::new();
        for input in inputs {
            let Some(badge) = BadgeShape::for_standing(input.standing, input.project_paused) else {
                continue;
            };
            let needs_project_disambiguation = projects_per_name
                .get(&input.name)
                .is_some_and(|projects| projects.len() > 1);
            let mut disambiguated_name = if needs_project_disambiguation {
                match &input.project_name {
                    Some(project) if !project.is_empty() => format!("{} · {project}", input.name),
                    _ => input.name.clone(),
                }
            } else {
                input.name.clone()
            };
            if !input.is_live && live_names.contains(&input.name) {
                disambiguated_name.push_str(" (ended)");
            }

            let avatar = AvatarSpec::for_agent(&input.runtime, input.effective_model.as_deref());
            let primary_logo = match &avatar.primary {
                agentdocker_core::model_maker::AvatarMark::Maker(maker) => {
                    Some(Logo::for_maker(*maker))
                }
                agentdocker_core::model_maker::AvatarMark::Runtime(rt) => Logo::for_runtime(rt),
            };
            let corner_logo = avatar.corner_runtime.as_deref().and_then(Logo::for_runtime);

            let ring_color = if input.standing.needs_you() {
                RingColor::Amber
            } else if let Some(color) = input.role_color {
                RingColor::Role(color)
            } else {
                RingColor::Neutral
            };

            let reading = if input.project_paused
                && matches!(input.standing, Standing::Starting | Standing::Parked)
            {
                format!("{} · Paused", input.reading)
            } else {
                input.reading
            };

            let mut spoken_name = avatar.spoken_avatar_name(
                &disambiguated_name,
                input.standing.word(),
                &input.runtime,
                &input.tool_label,
                &input.role_names,
            );
            if let Some(ended) = &input.ended_at_label {
                spoken_name.push_str(&format!(", {ended}"));
            }
            let role_part = if input.role_names.is_empty() {
                String::new()
            } else {
                format!("{} · ", input.role_names.join(", "))
            };
            let ended_part = match &input.ended_at_label {
                Some(ended) => format!("{ended} · "),
                None => String::new(),
            };
            let tooltip = format!(
                "{disambiguated_name} · {role_part}{} · {ended_part}{reading}",
                input.tool_label
            );

            built.push((
                DockAgent {
                    id: input.id,
                    name: input.name,
                    disambiguated_name,
                    project_root: input.project_root,
                    project_name: input.project_name,
                    project_paused: input.project_paused,
                    runtime: input.runtime,
                    tool_label: input.tool_label,
                    effective_model: input.effective_model,
                    avatar,
                    primary_logo,
                    corner_logo,
                    role_names: input.role_names,
                    role_color: input.role_color,
                    ring_color,
                    standing: input.standing,
                    badge,
                    reading,
                    limit_reading: input.limit_reading,
                    spoken_name,
                    tooltip,
                    wait: input.wait,
                    wait_key: input.wait_key,
                    is_live: input.is_live,
                    ended_at_label: input.ended_at_label,
                },
                input.wait_since_order,
                input.created_order,
            ));
        }

        // Canonical attention order: loudest standing first, oldest wait first, then created/id.
        built.sort_by(|a, b| {
            a.0.standing
                .cmp(&b.0.standing)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.0.id.cmp(&b.0.id))
        });

        // Clean out stale wait dismissals for waits that are no longer active.
        let active_waits: HashSet<(String, String)> = built
            .iter()
            .filter_map(|(agent, _, _)| {
                agent
                    .wait_key
                    .as_ref()
                    .map(|key| (agent.id.clone(), key.clone()))
            })
            .collect();
        self.dismissed_waits
            .retain(|pair| active_waits.contains(pair));

        // If an open agent card's agent vanished (ended) or its bound wait
        // was answered/cleared anywhere, close it cleanly.
        if let Some(CardTarget::Agent(open_id)) = self.open_card.clone() {
            match built.iter().find(|(a, _, _)| a.id == open_id) {
                None => {
                    self.open_card = None;
                    self.open_card_wait_key = None;
                    self.open_card_wait_bound = false;
                }
                Some((agent, _, _)) => {
                    if !self.open_card_wait_bound {
                        self.open_card_wait_key = agent.wait_key.clone();
                        self.open_card_wait_bound = true;
                    } else if let Some(bound_key) = &self.open_card_wait_key
                        && agent.wait_key.as_deref() != Some(bound_key.as_str())
                    {
                        self.open_card = None;
                        self.open_card_wait_key = None;
                        self.open_card_wait_bound = false;
                    }
                }
            }
        }

        // Auto-open check: oldest non-dismissed agent with an enabled Need switch
        // and a concrete wait_key (so closing can always quiet that exact wait).
        // Held-delivery cards auto-open only for live sessions (ended sessions
        // within 24h show their badge and list row, never opening a card by themselves).
        let auto_open_agent: Option<String> = built
            .iter()
            .filter_map(|(agent, wait_order, _)| {
                let need = match agent.standing {
                    Standing::NeedsYou(need) => need,
                    _ => return None,
                };
                if !need_auto_opens(need, agent.is_live, settings) {
                    return None;
                }
                let key = agent.wait_key.as_ref()?;
                if self
                    .dismissed_waits
                    .contains(&(agent.id.clone(), key.clone()))
                {
                    return None;
                }
                Some((wait_order, agent.id.clone()))
            })
            .min_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)))
            .map(|(_, id)| id);

        // Apply order lock while hovered / focused / card open so avatars never shift
        // under the pointer or detach an open card's pointer from its avatar.
        let agents: Vec<DockAgent> = if self.order_locked() && !self.frozen_order.is_empty() {
            let mut by_id: HashMap<String, DockAgent> = built
                .into_iter()
                .map(|(a, _, _)| (a.id.clone(), a))
                .collect();
            let mut ordered = Vec::with_capacity(by_id.len());
            for id in &self.frozen_order {
                if let Some(agent) = by_id.remove(id) {
                    ordered.push(agent);
                }
            }
            // Append newly arrived agents in canonical attention order.
            let mut newcomers: Vec<DockAgent> = by_id.into_values().collect();
            newcomers.sort_by(|a, b| a.standing.cmp(&b.standing).then_with(|| a.id.cmp(&b.id)));
            ordered.extend(newcomers);
            ordered
        } else {
            built.into_iter().map(|(a, _, _)| a).collect()
        };
        self.frozen_order = agents.iter().map(|a| a.id.clone()).collect();

        let needs_you_count = agents.iter().filter(|a| a.standing.needs_you()).count();
        let live_count = agents.iter().filter(|a| a.is_live).count();
        let failed_count = agents
            .iter()
            .filter(|a| a.standing == Standing::Failed)
            .count();

        let pause_projects: Vec<PauseProjectItem> = pause_projects
            .into_iter()
            .map(|mut item| {
                if item.already_paused {
                    self.pause_errors.remove(&item.root);
                    self.pause_pending.remove(&item.root);
                }
                item.pending = item.pending || self.pause_pending.contains(&item.root);
                if item.error.is_none() {
                    item.error = self.pause_errors.get(&item.root).cloned();
                }
                item
            })
            .collect();
        let any_unpaused = pause_projects.iter().any(|p| !p.already_paused);
        let all_paused = !pause_projects.is_empty() && !any_unpaused;

        // Header word: Needs you beats Paused when both apply.
        let mut header_word = if needs_you_count > 0 {
            format!("Needs you · {needs_you_count}")
        } else if all_paused {
            "Paused".to_owned()
        } else if live_count > 0 {
            format!("{live_count} running")
        } else if failed_count > 0 {
            format!("{failed_count} failed")
        } else if !agents.is_empty() {
            format!("{} finished", agents.len())
        } else {
            "No sessions".to_owned()
        };
        let test_data = self.test_mode != DockTestMode::Off;
        if test_data {
            header_word.push_str(" · test data");
        }

        let surface = if let Some(target) = &self.open_card {
            DockSurface::Card(target.clone())
        } else if self.list_open {
            DockSurface::List
        } else if let Some(agent_id) = auto_open_agent {
            DockSurface::Card(CardTarget::Agent(agent_id))
        } else if self.hovered || self.keyboard_focused || !settings.step_back_at_rest {
            DockSurface::Open
        } else {
            DockSurface::Resting
        };
        self.last_surface = surface.clone();

        let announcement = if self.last_announced_surface.as_ref() != Some(&surface) {
            self.last_announced_surface = Some(surface.clone());
            announcement_for(&surface, &agents, &pause_projects)
        } else {
            None
        };

        let overflow_count = agents.len().saturating_sub(MAX_PILL_AVATARS);
        let overflow_needs_you = agents
            .iter()
            .skip(MAX_PILL_AVATARS)
            .any(|a| a.standing.needs_you());

        DockViewModel {
            theme: DockTheme::from_dark(dark),
            surface,
            header_word,
            all_paused,
            needs_you_count,
            agents,
            overflow_count,
            overflow_needs_you,
            pause_all: PauseAllModel {
                reason: PAUSE_REASON.to_owned(),
                projects: pause_projects,
                any_unpaused,
            },
            hide_in_fullscreen: settings.hide_in_fullscreen,
            screen: settings.screen.clone(),
            announcement,
            test_data,
            test_beneath: self.test_mode == DockTestMode::Beneath,
        }
    }
}

fn need_auto_opens(need: Need, is_live: bool, settings: &DockSettings) -> bool {
    match need {
        Need::Question => settings.auto_open_questions,
        Need::Prompt => settings.auto_open_prompts,
        Need::Delivery => is_live && settings.auto_open_held_messages,
    }
}

fn announcement_for(
    surface: &DockSurface,
    agents: &[DockAgent],
    pause_projects: &[PauseProjectItem],
) -> Option<String> {
    match surface {
        DockSurface::List => Some(format!(
            "Session list opened, {} session{}",
            agents.len(),
            if agents.len() == 1 { "" } else { "s" }
        )),
        DockSurface::Card(CardTarget::Agent(id)) => agents.iter().find(|a| &a.id == id).map(|a| {
            format!(
                "{}, {}, {}",
                a.disambiguated_name,
                a.standing.word(),
                a.tool_label
            )
        }),
        DockSurface::Card(CardTarget::PauseAll) => {
            let count = pause_projects.iter().filter(|p| !p.already_paused).count();
            Some(format!(
                "Pause everything confirmation, {count} project{}",
                if count == 1 { "" } else { "s" }
            ))
        }
        DockSurface::Resting | DockSurface::Open => None,
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl DockViewModel {
    /// Visible avatars in the pill (capped at [`MAX_PILL_AVATARS`]).
    pub fn pill_avatars(&self) -> &[DockAgent] {
        &self.agents[..self.agents.len().min(MAX_PILL_AVATARS)]
    }

    /// The agent currently shown in an open agent card, if any.
    pub fn active_card_agent(&self) -> Option<&DockAgent> {
        match &self.surface {
            DockSurface::Card(CardTarget::Agent(id)) => self.agents.iter().find(|a| &a.id == id),
            _ => None,
        }
    }

    /// Index of the pill anchor for an open agent card: the avatar's slot index
    /// in `0..pill_avatars().len()`, or `None` when it sits inside the `+N`
    /// overflow chip.
    pub fn card_anchor_avatar_index(&self, agent_id: &str) -> Option<usize> {
        self.pill_avatars().iter().position(|a| a.id == agent_id)
    }

    /// Accessible nodes exposed by both platform renderers.
    /// Decorative elements (including the card's top-edge pointer) are excluded.
    pub fn accessible_tree(&self) -> Vec<AccessibleNode> {
        let mut nodes = Vec::new();
        nodes.push(AccessibleNode {
            id: "dock-toolbar".into(),
            role: AccessibleRole::Toolbar,
            label: FIRST_MENTION.into(),
            value: Some(self.header_word.clone()),
        });
        if !matches!(self.surface, DockSurface::Resting) || self.agents.is_empty() {
            nodes.push(AccessibleNode {
                id: "dock-open-app".into(),
                role: AccessibleRole::Button,
                label: "Open AgentDocker window".into(),
                value: None,
            });
        }
        for agent in self.pill_avatars() {
            nodes.push(AccessibleNode {
                id: format!("dock-avatar-{}", agent.id),
                role: AccessibleRole::Button,
                label: agent.spoken_name.clone(),
                value: None,
            });
        }
        if self.overflow_count > 0 {
            nodes.push(AccessibleNode {
                id: "dock-overflow".into(),
                role: AccessibleRole::Button,
                label: format!(
                    "{} more session{}",
                    self.overflow_count,
                    if self.overflow_count == 1 { "" } else { "s" }
                ),
                value: None,
            });
        }
        if !matches!(self.surface, DockSurface::Resting) {
            nodes.push(AccessibleNode {
                id: "dock-list-toggle".into(),
                role: AccessibleRole::Button,
                label: format!("Sessions, {}", self.header_word),
                value: None,
            });
            nodes.push(AccessibleNode {
                id: "dock-pause-all".into(),
                role: AccessibleRole::Button,
                label: if self.all_paused {
                    "Paused".into()
                } else {
                    "Pause everything".into()
                },
                value: None,
            });
        }
        match &self.surface {
            DockSurface::List => {
                nodes.push(AccessibleNode {
                    id: "dock-list".into(),
                    role: AccessibleRole::List,
                    label: "Sessions".into(),
                    value: None,
                });
                for agent in &self.agents {
                    nodes.push(AccessibleNode {
                        id: format!("dock-row-{}", agent.id),
                        role: AccessibleRole::Button,
                        label: agent.spoken_name.clone(),
                        value: agent.limit_reading.clone(),
                    });
                }
            }
            DockSurface::Card(CardTarget::Agent(id)) => {
                if let Some(agent) = self.agents.iter().find(|a| &a.id == id) {
                    nodes.push(AccessibleNode {
                        id: format!("dock-card-{}", agent.id),
                        role: AccessibleRole::Group,
                        label: agent.spoken_name.clone(),
                        value: None,
                    });
                    match &agent.wait {
                        Some(WaitCard::Question(q)) => {
                            for (index, option) in q.options.iter().enumerate() {
                                nodes.push(AccessibleNode {
                                    id: format!("dock-option-{index}"),
                                    role: AccessibleRole::Button,
                                    label: option.clone(),
                                    value: None,
                                });
                            }
                            if q.allow_free_text {
                                nodes.push(AccessibleNode {
                                    id: "dock-answer-input".into(),
                                    role: AccessibleRole::TextField,
                                    label: format!("Answer {}", agent.disambiguated_name),
                                    value: None,
                                });
                                nodes.push(AccessibleNode {
                                    id: "dock-answer-send".into(),
                                    role: AccessibleRole::Button,
                                    label: "Send answer".into(),
                                    value: None,
                                });
                            }
                        }
                        Some(WaitCard::Delivery(d)) => {
                            if d.copy_command.is_some() {
                                nodes.push(AccessibleNode {
                                    id: "dock-copy-fix".into(),
                                    role: AccessibleRole::Button,
                                    label: "Copy".into(),
                                    value: None,
                                });
                            }
                            if d.can_dismiss {
                                nodes.push(AccessibleNode {
                                    id: "dock-dismiss-delivery".into(),
                                    role: AccessibleRole::Button,
                                    label: "Dismiss notice".into(),
                                    value: None,
                                });
                            }
                        }
                        Some(WaitCard::Prompt(_)) | None => {}
                    }
                    nodes.push(AccessibleNode {
                        id: "dock-open-session".into(),
                        role: AccessibleRole::Button,
                        label: format!("Open session {}", agent.disambiguated_name),
                        value: None,
                    });
                    nodes.push(AccessibleNode {
                        id: "dock-close".into(),
                        role: AccessibleRole::Button,
                        label: "Close".into(),
                        value: None,
                    });
                }
            }
            DockSurface::Card(CardTarget::PauseAll) => {
                nodes.push(AccessibleNode {
                    id: "dock-card-pause-all".into(),
                    role: AccessibleRole::Group,
                    label: "Pause everything".into(),
                    value: Some(self.pause_all.reason.clone()),
                });
                nodes.push(AccessibleNode {
                    id: "dock-confirm-pause-all".into(),
                    role: AccessibleRole::Button,
                    label: "Pause everything".into(),
                    value: None,
                });
                nodes.push(AccessibleNode {
                    id: "dock-close".into(),
                    role: AccessibleRole::Button,
                    label: "Close".into(),
                    value: None,
                });
            }
            DockSurface::Resting | DockSurface::Open => {}
        }
        nodes
    }
}

/// Horizontal origin for a card of width `card_width` centred under
/// `source_center_x`, clamped inside `[screen_left + margin, screen_left + screen_width - margin]`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn clamped_card_x(
    source_center_x: f32,
    card_width: f32,
    screen_left: f32,
    screen_width: f32,
    margin: f32,
) -> f32 {
    let min_x = screen_left + margin;
    let max_x = (screen_left + screen_width - margin - card_width).max(min_x);
    (source_center_x - card_width * 0.5).clamp(min_x, max_x)
}

/// X coordinate of the card's top-edge pointer tip relative to the card's own
/// left edge. Aims directly at `source_center_x` even when the card itself was
/// shifted away from a screen edge or notch, staying clear of the rounded corners.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn pointer_offset_x(
    source_center_x: f32,
    card_left_x: f32,
    card_width: f32,
    corner_radius: f32,
) -> f32 {
    let inset = corner_radius + 12.0;
    let max_offset = (card_width - inset).max(inset);
    (source_center_x - card_left_x).clamp(inset, max_offset)
}

/// Platform-neutral rectangle in dock-local flipped coordinates (origin at the
/// panel's top-left corner).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DockRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl DockRect {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn right(self) -> f64 {
        self.x + self.width
    }

    pub fn bottom(self) -> f64 {
        self.y + self.height
    }

    pub fn contains(self, x: f64, y: f64) -> bool {
        x >= self.x && x <= self.right() && y >= self.y && y <= self.bottom()
    }

    /// Inclusive containment inside a rounded rectangle with corner radius
    /// `radius`. Every point on or inside the visible rounded boundary returns
    /// `true`; transparent corners outside the circular arcs return `false`.
    pub fn contains_rounded(self, x: f64, y: f64, radius: f64) -> bool {
        if !self.contains(x, y) {
            return false;
        }
        let r = radius.clamp(0.0, (self.width * 0.5).min(self.height * 0.5));
        if r <= 0.0 {
            return true;
        }
        let inner_left = self.x + r;
        let inner_right = self.right() - r;
        let inner_top = self.y + r;
        let inner_bottom = self.bottom() - r;
        let dx = if x < inner_left {
            inner_left - x
        } else if x > inner_right {
            x - inner_right
        } else {
            0.0
        };
        let dy = if y < inner_top {
            inner_top - y
        } else if y > inner_bottom {
            y - inner_bottom
        } else {
            0.0
        };
        dx * dx + dy * dy <= r * r + 1e-6
    }
}

/// Platform-neutral visible regions of AgentDocker's dock that count as hovered.
///
/// The transparent shadow margin around the pill and overlay is excluded so it
/// neither opens the bar nor holds it open. When a card or list is open below
/// the pill, the gap bridging the pill and the overlay is included so moving or
/// resting between them never withdraws hover across a re-layout.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DockHoverRegion {
    pub pill: DockRect,
    pub overlay: Option<DockRect>,
    pub overlay_radius: f64,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl DockHoverRegion {
    pub const fn new(pill: DockRect, overlay: Option<DockRect>, overlay_radius: f64) -> Self {
        Self {
            pill,
            overlay,
            overlay_radius,
        }
    }

    /// True when `(x, y)` lies over the visible pill shape, an open card or
    /// list, or the bridge gap between the pill and an open card or list.
    pub fn contains(&self, x: f64, y: f64) -> bool {
        if self.pill.contains_rounded(x, y, self.pill.height * 0.5) {
            return true;
        }
        let Some(ov) = self.overlay else {
            return false;
        };
        if ov.contains_rounded(x, y, self.overlay_radius) {
            return true;
        }
        // Bridge directly under the pill's lower rounded shoulders so moving
        // straight down from either end of the pill toward the overlay never
        // dips out at the semicircular corner.
        let pill_mid_y = self.pill.y + self.pill.height * 0.5;
        if y >= pill_mid_y && y <= self.pill.bottom() && x >= self.pill.x && x <= self.pill.right()
        {
            return true;
        }
        // Gap between the pill's bottom edge and the overlay's top edge
        // (covers both the list gap and the card's top-edge pointer).
        let gap_top = self.pill.bottom();
        let gap_bottom = ov.y;
        if gap_bottom > gap_top && y >= gap_top && y <= gap_bottom {
            let left = self.pill.x.min(ov.x);
            let right = self.pill.right().max(ov.right());
            if x >= left && x <= right {
                return true;
            }
        }
        false
    }
}

/// Pure, event-driven hover controller shared across platform dock renderers.
///
/// Decides hover strictly from the pointer's real coordinates against
/// [`DockHoverRegion`] on pointer entry, movement inside the panel, exit, and
/// post-layout geometry reconciliation — never from timers or polling, and
/// never from panel-edge enter/exit alone.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DockHoverTracker {
    hovered: bool,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl DockHoverTracker {
    pub const fn new() -> Self {
        Self { hovered: false }
    }

    #[cfg(test)]
    pub const fn is_hovered(&self) -> bool {
        self.hovered
    }

    /// Reconcile hover against the pointer's dock-local coordinates `(x, y)`.
    /// Returns `Some(next)` only when the hover state actually changes.
    pub fn update_pointer(&mut self, x: f64, y: f64, region: &DockHoverRegion) -> Option<bool> {
        let inside = region.contains(x, y);
        if inside != self.hovered {
            self.hovered = inside;
            Some(inside)
        } else {
            None
        }
    }

    /// Pointer left the dock panel's tracking area altogether.
    /// Returns `Some(false)` only when hover was currently active.
    pub fn pointer_exited(&mut self) -> Option<bool> {
        if self.hovered {
            self.hovered = false;
            Some(false)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_agent(id: &str, name: &str, runtime: &str, standing: Standing) -> AgentInput {
        let tool_label = agentdocker_core::runtime::spec(runtime)
            .map_or_else(|| runtime.to_owned(), |s| s.label.to_owned());
        AgentInput {
            id: id.into(),
            name: name.into(),
            project_root: Some("/work/app".into()),
            project_name: Some("app".into()),
            project_paused: false,
            runtime: runtime.into(),
            tool_label,
            effective_model: None,
            role_names: Vec::new(),
            role_color: None,
            standing,
            reading: standing.word().into(),
            limit_reading: None,
            wait: None,
            wait_key: None,
            wait_since_order: 100,
            created_order: 100,
            is_live: !matches!(standing, Standing::Failed | Standing::Ended),
            ended_at_label: None,
        }
    }

    #[test]
    fn every_standing_maps_to_its_exact_badge_and_pause_overlay() {
        assert_eq!(
            BadgeShape::for_standing(Standing::NeedsYou(Need::Question), false),
            Some(BadgeShape::DiamondAmber)
        );
        assert_eq!(
            BadgeShape::for_standing(Standing::NeedsYou(Need::Question), true),
            Some(BadgeShape::DiamondAmber),
            "needs-you keeps its amber diamond under a pause"
        );
        assert_eq!(
            BadgeShape::for_standing(Standing::NeedsYou(Need::Prompt), true),
            Some(BadgeShape::DiamondAmber)
        );
        assert_eq!(
            BadgeShape::for_standing(Standing::NeedsYou(Need::Delivery), true),
            Some(BadgeShape::DiamondAmber)
        );
        assert_eq!(
            BadgeShape::for_standing(Standing::Failed, false),
            Some(BadgeShape::Cross)
        );
        assert_eq!(
            BadgeShape::for_standing(Standing::Failed, true),
            Some(BadgeShape::Cross),
            "failed keeps its cross under a pause"
        );
        assert_eq!(
            BadgeShape::for_standing(Standing::FinishedUnseen, false),
            Some(BadgeShape::Tick)
        );
        assert_eq!(
            BadgeShape::for_standing(Standing::FinishedUnseen, true),
            Some(BadgeShape::Tick),
            "finished-unseen keeps its tick under a pause"
        );
        assert_eq!(
            BadgeShape::for_standing(Standing::Working, false),
            Some(BadgeShape::Triangle)
        );
        assert_eq!(
            BadgeShape::for_standing(Standing::Working, true),
            Some(BadgeShape::PauseBars)
        );
        assert_eq!(
            BadgeShape::for_standing(Standing::Running, false),
            Some(BadgeShape::FilledDot),
            "running is a filled dot, never an idle ring"
        );
        assert_eq!(
            BadgeShape::for_standing(Standing::Running, true),
            Some(BadgeShape::PauseBars)
        );
        assert_eq!(
            BadgeShape::for_standing(Standing::Idle, false),
            Some(BadgeShape::Ring)
        );
        assert_eq!(
            BadgeShape::for_standing(Standing::Idle, true),
            Some(BadgeShape::PauseBars)
        );
        assert_eq!(
            BadgeShape::for_standing(Standing::Starting, false),
            Some(BadgeShape::ThreeDots)
        );
        assert_eq!(
            BadgeShape::for_standing(Standing::Starting, true),
            Some(BadgeShape::ThreeDots)
        );
        assert_eq!(
            BadgeShape::for_standing(Standing::Parked, false),
            Some(BadgeShape::Square)
        );
        assert_eq!(
            BadgeShape::for_standing(Standing::Parked, true),
            Some(BadgeShape::Square)
        );
        assert_eq!(BadgeShape::for_standing(Standing::Ended, false), None);
        assert_eq!(BadgeShape::for_standing(Standing::Ended, true), None);
    }

    #[test]
    fn loudest_first_order_overflow_cap_and_disambiguation_work_together() {
        let mut ui = DockUiState::default();
        let settings = DockSettings::default();
        let mut inputs = Vec::new();
        for i in 0..9 {
            let mut a = sample_agent(
                &format!("idle-{i}"),
                &format!("agent-{i}"),
                "codex",
                Standing::Idle,
            );
            a.created_order = i as i64;
            inputs.push(a);
        }
        // Two agents with the same name in different projects.
        let mut dupe_a = sample_agent("dupe-a", "worker", "claude-code", Standing::Working);
        dupe_a.project_root = Some("/work/alpha".into());
        dupe_a.project_name = Some("alpha".into());
        let mut dupe_b = sample_agent(
            "dupe-b",
            "worker",
            "opencode",
            Standing::NeedsYou(Need::Delivery),
        );
        dupe_b.project_root = Some("/work/beta".into());
        dupe_b.project_name = Some("beta".into());
        dupe_b.effective_model = Some("claude-sonnet-4-6".into());
        inputs.push(dupe_a);
        inputs.push(dupe_b);
        // Ended agent must be excluded.
        inputs.push(sample_agent("gone", "ended", "codex", Standing::Ended));

        let model = ui.build(inputs, Vec::new(), &settings, true);
        assert_eq!(model.agents.len(), 11, "ended agent excluded");
        assert_eq!(model.pill_avatars().len(), MAX_PILL_AVATARS);
        assert_eq!(model.overflow_count, 3);
        assert!(
            !model.overflow_needs_you,
            "the needs-you agent sorted first"
        );
        assert_eq!(model.agents[0].id, "dupe-b");
        assert_eq!(model.agents[0].disambiguated_name, "worker · beta");
        assert_eq!(model.agents[0].primary_logo, Some(Logo::Claude));
        assert_eq!(model.agents[0].corner_logo, Some(Logo::OpenCode));
        assert_eq!(model.agents[1].id, "dupe-a");
        assert_eq!(model.agents[1].disambiguated_name, "worker · alpha");
        assert_eq!(model.header_word, "Needs you · 1");
    }

    #[test]
    fn open_card_locks_avatar_order_and_pointer_slides_along_edge() {
        let mut ui = DockUiState::default();
        let settings = DockSettings::default();
        let mut a1 = sample_agent("a1", "first", "codex", Standing::Working);
        a1.created_order = 1;
        let mut a2 = sample_agent("a2", "second", "claude-code", Standing::Idle);
        a2.created_order = 2;

        let initial = ui.build(vec![a1.clone(), a2.clone()], Vec::new(), &settings, true);
        assert_eq!(initial.agents[0].id, "a1");
        assert_eq!(initial.agents[1].id, "a2");

        // Open card on a1: now a2 becomes NeedsYou, yet slot order stays frozen while card is open.
        ui.open_agent_card("a1".into(), &initial.agents);
        a2.standing = Standing::NeedsYou(Need::Prompt);
        let locked = ui.build(vec![a1.clone(), a2.clone()], Vec::new(), &settings, true);
        assert_eq!(
            locked.agents[0].id, "a1",
            "avatar stays put while its card is open"
        );
        assert_eq!(locked.agents[1].id, "a2");

        // Closing the card unlocks the order so loudest rises first.
        ui.close_overlay(&locked.agents);
        let unlocked = ui.build(vec![a1, a2], Vec::new(), &settings, true);
        assert_eq!(unlocked.agents[0].id, "a2");

        // Pointer offset tracks source centre even when the card is clamped to a screen edge.
        let card_x = clamped_card_x(40.0, 320.0, 0.0, 1440.0, 12.0);
        assert_eq!(card_x, 12.0, "clamped to left margin");
        let tip = pointer_offset_x(40.0, card_x, 320.0, 12.0);
        assert!(
            (tip - 28.0).abs() < 0.01,
            "pointer aims at source centre x=40, got {tip}"
        );
    }

    #[test]
    fn pause_overlay_header_and_starting_parked_suffixes_match_rules() {
        let mut ui = DockUiState::default();
        let settings = DockSettings::default();
        let mut starting = sample_agent("s1", "boot", "antigravity", Standing::Starting);
        starting.project_paused = true;
        let mut working = sample_agent("w1", "work", "codex", Standing::Working);
        working.project_paused = true;
        let projects = vec![PauseProjectItem {
            root: "/work/app".into(),
            name: "app".into(),
            already_paused: true,
            pending: false,
            error: None,
        }];

        let model = ui.build(vec![starting, working], projects.clone(), &settings, true);
        assert!(model.all_paused);
        assert_eq!(model.header_word, "Paused");
        assert_eq!(model.pause_all.reason, PAUSE_REASON);
        let work_agent = model.agents.iter().find(|a| a.id == "w1").unwrap();
        assert_eq!(work_agent.badge, BadgeShape::PauseBars);
        let boot_agent = model.agents.iter().find(|a| a.id == "s1").unwrap();
        assert_eq!(boot_agent.badge, BadgeShape::ThreeDots);
        assert!(boot_agent.reading.ends_with(" · Paused"));

        // Needs you beats Paused in the header.
        let mut need = sample_agent(
            "q1",
            "asker",
            "claude-code",
            Standing::NeedsYou(Need::Question),
        );
        need.project_paused = true;
        let with_need = ui.build(vec![need], projects, &settings, true);
        assert_eq!(with_need.header_word, "Needs you · 1");
    }

    #[test]
    fn accessible_tree_exposes_toolbar_avatars_controls_and_omits_card_pointer() {
        let mut ui = DockUiState::default();
        let settings = DockSettings::default();
        let mut a = sample_agent(
            "a1",
            "helper",
            "opencode",
            Standing::NeedsYou(Need::Question),
        );
        a.effective_model = Some("claude-sonnet-4-6".into());
        a.role_names = vec!["Implementer".into()];
        a.wait_key = Some("q-1".into());
        a.wait = Some(WaitCard::Question(QuestionCard {
            question_id: MessageId::from("q-1".to_owned()),
            prompt: "Run migration?".into(),
            options: vec!["Yes".into(), "No".into()],
            allow_free_text: true,
            multi_select: false,
            sending: false,
            error: None,
        }));

        let model = ui.build(vec![a], Vec::new(), &settings, false);
        assert_eq!(
            model.surface,
            DockSurface::Card(CardTarget::Agent("a1".into()))
        );
        let tree = model.accessible_tree();
        assert_eq!(tree[0].role, AccessibleRole::Toolbar);
        assert_eq!(tree[0].label, FIRST_MENTION);
        let avatar = tree.iter().find(|n| n.id == "dock-avatar-a1").unwrap();
        assert_eq!(avatar.role, AccessibleRole::Button);
        assert_eq!(
            avatar.label,
            "helper, needs input, Anthropic in OpenCode, Implementer"
        );
        assert!(
            tree.iter()
                .any(|n| n.id == "dock-option-0" && n.label == "Yes")
        );
        assert!(
            tree.iter()
                .any(|n| n.id == "dock-answer-input" && n.role == AccessibleRole::TextField)
        );
        assert!(
            !tree
                .iter()
                .any(|n| n.id.contains("pointer") || n.label.contains("pointer")),
            "decorative card pointer stays out of the accessibility tree"
        );
    }

    #[test]
    fn auto_open_switches_gate_each_need_independently() {
        let mut ui = DockUiState::default();
        let settings = DockSettings {
            auto_open_questions: false,
            auto_open_prompts: true,
            auto_open_held_messages: false,
            ..DockSettings::default()
        };
        let mut q = sample_agent(
            "q1",
            "asker",
            "claude-code",
            Standing::NeedsYou(Need::Question),
        );
        q.wait_key = Some("q-1".into());
        let model = ui.build(vec![q], Vec::new(), &settings, true);
        assert_eq!(
            model.surface,
            DockSurface::Resting,
            "Questions auto-open off leaves dock at rest"
        );

        let mut p = sample_agent(
            "p1",
            "prompter",
            "claude-code",
            Standing::NeedsYou(Need::Prompt),
        );
        p.wait_key = Some("p-1".into());
        let model = ui.build(vec![p], Vec::new(), &settings, true);
        assert_eq!(
            model.surface,
            DockSurface::Card(CardTarget::Agent("p1".into())),
            "Prompts in a terminal auto-open on opens its card"
        );
    }

    #[test]
    fn identical_inputs_produce_equal_models_for_zero_resting_redraws() {
        let mut ui = DockUiState::default();
        let settings = DockSettings::default();
        let a = sample_agent("w1", "worker", "codex", Standing::Working);
        let first = ui.build(vec![a.clone()], Vec::new(), &settings, true);
        let second = ui.build(vec![a], Vec::new(), &settings, true);
        assert_eq!(first, second, "unchanged state skips all platform redraws");
    }

    #[test]
    fn manually_opened_wait_card_closes_when_answered_anywhere() {
        let mut ui = DockUiState::default();
        let settings = DockSettings {
            auto_open_questions: false,
            ..DockSettings::default()
        };
        let mut q = sample_agent(
            "q1",
            "asker",
            "claude-code",
            Standing::NeedsYou(Need::Question),
        );
        q.wait_key = Some("q-99".into());
        let resting = ui.build(vec![q.clone()], Vec::new(), &settings, true);
        assert_eq!(resting.surface, DockSurface::Resting);

        // User clicks avatar to open the wait card manually.
        ui.open_agent_card("q1".into(), &resting.agents);
        let opened = ui.build(vec![q], Vec::new(), &settings, true);
        assert_eq!(
            opened.surface,
            DockSurface::Card(CardTarget::Agent("q1".into()))
        );

        // Question answered from CLI or main window: wait clears -> card closes.
        let cleared = sample_agent("q1", "asker", "claude-code", Standing::Working);
        let after = ui.build(vec![cleared], Vec::new(), &settings, true);
        assert_eq!(after.surface, DockSurface::Resting);
    }

    #[test]
    fn test_dock_mode_labels_header_and_marks_beneath_flag() {
        let mut ui = DockUiState::default();
        let settings = DockSettings::default();
        let a = sample_agent("w1", "worker", "codex", Standing::Working);

        let prod = ui.build(vec![a.clone()], Vec::new(), &settings, true);
        assert_eq!(prod.header_word, "1 running");
        assert!(!prod.test_data);
        assert!(!prod.test_beneath);

        ui.test_mode = DockTestMode::Beneath;
        let test = ui.build(vec![a], Vec::new(), &settings, true);
        assert_eq!(test.header_word, "1 running · test data");
        assert!(test.test_data);
        assert!(test.test_beneath);
    }

    #[test]
    fn dock_presence_enforces_exact_24h_bound_and_missing_ended_time_counts_as_old() {
        let now = Utc::now();
        let held = Standing::NeedsYou(Need::Delivery);

        assert_eq!(
            dock_presence(held, true, None, now),
            DockPresence::Shown {
                standing: held,
                expires_at: None,
            },
            "live and held is shown with no expiry"
        );

        let one_sec_under = now - ENDED_DOCK_WINDOW + chrono::Duration::seconds(1);
        assert_eq!(
            dock_presence(held, false, Some(one_sec_under), now),
            DockPresence::Shown {
                standing: held,
                expires_at: Some(one_sec_under + ENDED_DOCK_WINDOW),
            },
            "one second under 24h is shown"
        );

        let exact_24h = now - ENDED_DOCK_WINDOW;
        assert_eq!(
            dock_presence(held, false, Some(exact_24h), now),
            DockPresence::Shown {
                standing: held,
                expires_at: Some(exact_24h + ENDED_DOCK_WINDOW),
            },
            "exactly 24h is shown"
        );

        let one_sec_over = now - ENDED_DOCK_WINDOW - chrono::Duration::seconds(1);
        assert_eq!(
            dock_presence(held, false, Some(one_sec_over), now),
            DockPresence::Hidden,
            "one second over 24h is hidden"
        );

        assert_eq!(
            dock_presence(held, false, None, now),
            DockPresence::Hidden,
            "ended record with no ended time counts as old"
        );

        assert_eq!(
            dock_presence(Standing::Ended, false, Some(now), now),
            DockPresence::Hidden,
            "dismissed / ended record is always hidden"
        );
    }

    #[test]
    fn closing_one_of_eighteen_auto_opened_cards_leaves_nothing_open_until_new_need_arrives() {
        let mut ui = DockUiState::default();
        let settings = DockSettings::default();
        let mut inputs = Vec::new();
        for i in 0..18 {
            let mut a = sample_agent(
                &format!("held-{i:02}"),
                &format!("worker-{i:02}"),
                "codex",
                Standing::NeedsYou(Need::Delivery),
            );
            a.is_live = true;
            a.wait_since_order = i as i64;
            a.wait_key = Some(format!("d:held-{i:02}"));
            a.wait = Some(WaitCard::Delivery(DeliveryCard {
                reason: "not receiving messages".into(),
                hint: "Run this in a terminal.".into(),
                copy_command: Some(format!("agentdocker reconnect worker-{i:02}")),
                can_dismiss: false,
            }));
            inputs.push(a);
        }

        let first = ui.build(inputs.clone(), Vec::new(), &settings, true);
        assert_eq!(
            first.surface,
            DockSurface::Card(CardTarget::Agent("held-00".into())),
            "oldest live held session auto-opens"
        );
        assert!(ui.open_card.is_none(), "auto-open did not set open_card");

        // Closing the auto-opened card quiets all 18 waits so nothing pops back open.
        ui.close_overlay(&first.agents);
        let after_close = ui.build(inputs.clone(), Vec::new(), &settings, true);
        assert!(
            !matches!(after_close.surface, DockSurface::Card(_)),
            "nothing opens by itself after closing the first of 18 held cards, got {:?}",
            after_close.surface
        );

        // A genuinely new need arriving later still opens by itself.
        let mut fresh = sample_agent(
            "fresh-19",
            "newcomer",
            "claude-code",
            Standing::NeedsYou(Need::Question),
        );
        fresh.wait_since_order = 99;
        fresh.wait_key = Some("q:fresh-19".into());
        inputs.push(fresh);
        let after_new = ui.build(inputs, Vec::new(), &settings, true);
        assert_eq!(
            after_new.surface,
            DockSurface::Card(CardTarget::Agent("fresh-19".into())),
            "a new need arriving after close still auto-opens"
        );
    }

    #[test]
    fn ended_held_session_never_auto_opens_and_disambiguates_against_live_namesake() {
        let mut ui = DockUiState::default();
        let settings = DockSettings::default();
        let live = sample_agent("live-rev", "reviewer", "claude-code", Standing::Working);
        let mut ended = sample_agent(
            "ended-rev",
            "reviewer",
            "codex",
            Standing::NeedsYou(Need::Delivery),
        );
        ended.is_live = false;
        ended.ended_at_label = Some("Ended Jan 1, 22:15".into());
        ended.wait_key = Some("d:ended".into());
        ended.wait = Some(WaitCard::Delivery(DeliveryCard {
            reason: "not receiving messages".into(),
            hint: "Run this in a terminal.".into(),
            copy_command: Some("agentdocker reconnect ended-rev".into()),
            can_dismiss: true,
        }));

        let model = ui.build(vec![live, ended], Vec::new(), &settings, true);
        assert_eq!(
            model.surface,
            DockSurface::Resting,
            "ended session with held messages never opens a card by itself"
        );
        assert_eq!(model.needs_you_count, 1);
        let ended_row = model.agents.iter().find(|a| a.id == "ended-rev").unwrap();
        let live_row = model.agents.iter().find(|a| a.id == "live-rev").unwrap();
        assert_eq!(live_row.disambiguated_name, "reviewer");
        assert_eq!(ended_row.disambiguated_name, "reviewer (ended)");
        assert_eq!(
            ended_row.ended_at_label.as_deref(),
            Some("Ended Jan 1, 22:15")
        );
        assert!(ended_row.tooltip.contains("Ended Jan 1, 22:15"));
        assert!(ended_row.spoken_name.contains("Ended Jan 1, 22:15"));

        // Opening the ended card exposes both Copy and Dismiss notice controls.
        ui.open_agent_card("ended-rev".into(), &model.agents);
        let opened = ui.build(
            vec![
                sample_agent("live-rev", "reviewer", "claude-code", Standing::Working),
                {
                    let mut e = sample_agent(
                        "ended-rev",
                        "reviewer",
                        "codex",
                        Standing::NeedsYou(Need::Delivery),
                    );
                    e.is_live = false;
                    e.ended_at_label = Some("Ended Jan 1, 22:15".into());
                    e.wait_key = Some("d:ended".into());
                    e.wait = Some(WaitCard::Delivery(DeliveryCard {
                        reason: "not receiving messages".into(),
                        hint: "Run this in a terminal.".into(),
                        copy_command: Some("agentdocker reconnect ended-rev".into()),
                        can_dismiss: true,
                    }));
                    e
                },
            ],
            Vec::new(),
            &settings,
            true,
        );
        let tree = opened.accessible_tree();
        assert!(
            tree.iter()
                .any(|n| n.id == "dock-open-app" && n.label == "Open AgentDocker window")
        );
        assert!(
            tree.iter()
                .any(|n| n.id == "dock-copy-fix" && n.label == "Copy")
        );
        assert!(
            tree.iter()
                .any(|n| n.id == "dock-dismiss-delivery" && n.label == "Dismiss notice")
        );
        assert!(
            tree.iter()
                .any(|n| n.id == "dock-close" && n.label == "Close")
        );
    }

    #[test]
    fn auto_opened_card_controls_all_act_on_first_click() {
        let mut ui = DockUiState::default();
        let settings = DockSettings::default();
        let mk_inputs = || {
            let mut a1 = sample_agent("a1", "first", "codex", Standing::NeedsYou(Need::Delivery));
            a1.is_live = true;
            a1.wait_key = Some("d:a1".into());
            a1.wait = Some(WaitCard::Delivery(DeliveryCard {
                reason: "not receiving messages".into(),
                hint: "Run this in a terminal.".into(),
                copy_command: Some("agentdocker reconnect first".into()),
                can_dismiss: false,
            }));
            let a2 = sample_agent("a2", "second", "claude-code", Standing::Working);
            vec![a1, a2]
        };

        // 1. Auto-open -> clicking same avatar toggles card closed.
        let opened = ui.build(mk_inputs(), Vec::new(), &settings, true);
        assert_eq!(
            opened.surface,
            DockSurface::Card(CardTarget::Agent("a1".into()))
        );
        ui.open_agent_card("a1".into(), &opened.agents);
        let after_same_avatar = ui.build(mk_inputs(), Vec::new(), &settings, true);
        assert_eq!(after_same_avatar.surface, DockSurface::Resting);

        // 2. Auto-open -> clicking sibling avatar opens sibling on first click.
        let mut ui = DockUiState::default();
        let opened = ui.build(mk_inputs(), Vec::new(), &settings, true);
        ui.open_agent_card("a2".into(), &opened.agents);
        let after_sibling = ui.build(mk_inputs(), Vec::new(), &settings, true);
        assert_eq!(
            after_sibling.surface,
            DockSurface::Card(CardTarget::Agent("a2".into()))
        );

        // 3. Auto-open -> list toggle opens list on first click.
        let mut ui = DockUiState::default();
        let opened = ui.build(mk_inputs(), Vec::new(), &settings, true);
        ui.toggle_list(&opened.agents);
        let after_list = ui.build(mk_inputs(), Vec::new(), &settings, true);
        assert_eq!(after_list.surface, DockSurface::List);

        // 4. Auto-open -> pause button opens pause confirmation on first click.
        let mut ui = DockUiState::default();
        let opened = ui.build(mk_inputs(), Vec::new(), &settings, true);
        ui.open_pause_all(&opened.agents);
        let after_pause = ui.build(mk_inputs(), Vec::new(), &settings, true);
        assert_eq!(after_pause.surface, DockSurface::Card(CardTarget::PauseAll));
    }

    #[test]
    fn needs_you_without_wait_key_never_auto_opens_or_gets_stuck_after_close() {
        let mut ui = DockUiState::default();
        let settings = DockSettings::default();
        // Mirrors dock_wait_for returning `(None, None, ...)` when standing is
        // NeedsYou(Question) but no unexpired question record is loaded.
        let mut missing = sample_agent(
            "q-missing",
            "asker",
            "claude-code",
            Standing::NeedsYou(Need::Question),
        );
        missing.wait = None;
        missing.wait_key = None;

        let initial = ui.build(vec![missing.clone()], Vec::new(), &settings, true);
        assert_eq!(
            initial.surface,
            DockSurface::Resting,
            "an agent without a wait_key must never auto-open"
        );

        // Manually opening it and closing it leaves nothing open on the next build.
        ui.open_agent_card("q-missing".into(), &initial.agents);
        let opened = ui.build(vec![missing.clone()], Vec::new(), &settings, true);
        assert_eq!(
            opened.surface,
            DockSurface::Card(CardTarget::Agent("q-missing".into()))
        );
        ui.close_overlay(&opened.agents);
        let after_close = ui.build(vec![missing], Vec::new(), &settings, true);
        assert_eq!(
            after_close.surface,
            DockSurface::Resting,
            "closing a card without a wait_key leaves nothing open"
        );
    }

    #[test]
    fn hover_opens_after_entering_shadow_margin_and_stopping_at_bar_edge_from_every_side() {
        let pill = DockRect::new(16.0, 16.0, 160.0, 40.0);
        let region = DockHoverRegion::new(pill, None, 12.0);
        let cx = pill.x + pill.width * 0.5;
        let cy = pill.y + pill.height * 0.5;

        // Approach slowly from below, above, left and right through the 16pt
        // transparent shadow margin and stop right on the visible bar's edge.
        let approaches = [
            (
                "below",
                [(cx, pill.bottom() + 14.0), (cx, pill.bottom() + 1.0)],
                (cx, pill.bottom()),
            ),
            (
                "above",
                [(cx, pill.y - 14.0), (cx, pill.y - 1.0)],
                (cx, pill.y),
            ),
            (
                "left",
                [(pill.x - 14.0, cy), (pill.x - 1.0, cy)],
                (pill.x, cy),
            ),
            (
                "right",
                [(pill.right() + 14.0, cy), (pill.right() + 1.0, cy)],
                (pill.right(), cy),
            ),
        ];

        for (side, margin_steps, edge_pt) in approaches {
            let mut tracker = DockHoverTracker::new();
            for (x, y) in margin_steps {
                assert_eq!(
                    tracker.update_pointer(x, y, &region),
                    None,
                    "{side}: transparent margin ({x}, {y}) must not open the bar"
                );
                assert!(!tracker.is_hovered(), "{side}: still closed in margin");
            }
            assert_eq!(
                tracker.update_pointer(edge_pt.0, edge_pt.1, &region),
                Some(true),
                "{side}: stopping at the visible bar edge ({}, {}) must open the bar",
                edge_pt.0,
                edge_pt.1
            );
            assert!(tracker.is_hovered());
        }
    }

    #[test]
    fn layout_in_shadow_margin_does_not_block_later_open_on_bar() {
        let resting_pill = DockRect::new(16.0, 16.0, 160.0, 40.0);
        let resting = DockHoverRegion::new(resting_pill, None, 12.0);
        let mut tracker = DockHoverTracker::new();

        // 1. Pointer enters in the shadow margin -> stays closed.
        let margin_pt = (80.0, resting_pill.bottom() + 8.0);
        assert_eq!(
            tracker.update_pointer(margin_pt.0, margin_pt.1, &resting),
            None
        );

        // 2. A layout runs while the pointer rests in the margin (for example a
        //    session state changed and widened the pill slightly).
        let updated_pill = DockRect::new(16.0, 16.0, 194.0, 40.0);
        let updated = DockHoverRegion::new(updated_pill, None, 12.0);
        assert_eq!(
            tracker.update_pointer(margin_pt.0, margin_pt.1, &updated),
            None
        );
        assert!(!tracker.is_hovered());

        // 3. Pointer moves slowly from the margin onto the bar -> opens cleanly.
        assert_eq!(
            tracker.update_pointer(80.0, updated_pill.bottom() - 2.0, &updated),
            Some(true)
        );
        assert!(tracker.is_hovered());

        // 4. Even if hover had been active and a layout shrank the bar away
        //    leaving the pointer in the margin (withdrawing hover), moving onto
        //    the bar afterward restores hover without needing to exit the panel.
        let shrunk = DockHoverRegion::new(DockRect::new(16.0, 16.0, 120.0, 40.0), None, 12.0);
        assert_eq!(
            tracker.update_pointer(150.0, 36.0, &shrunk),
            Some(false),
            "shrinking away from pointer withdraws hover"
        );
        assert_eq!(
            tracker.update_pointer(120.0, 36.0, &shrunk),
            Some(true),
            "moving back onto the bar re-opens immediately"
        );
    }

    #[test]
    fn layout_while_pointer_rests_in_bar_to_card_gap_preserves_hover() {
        let open_pill = DockRect::new(98.0, 16.0, 220.0, 46.0);
        let card = DockRect::new(16.0, 72.0, 356.0, 180.0);
        let region = DockHoverRegion::new(open_pill, Some(card), 12.0);
        let mut tracker = DockHoverTracker::new();

        // Enter over pill.
        assert_eq!(tracker.update_pointer(200.0, 40.0, &region), Some(true));

        // Move into the gap between pill bottom (62) and card top (72).
        let gap_pt = (200.0, 67.0);
        assert_eq!(tracker.update_pointer(gap_pt.0, gap_pt.1, &region), None);
        assert!(tracker.is_hovered());

        // A layout runs (card grows/shrinks, pill width shifts) while the
        // pointer rests in the gap: hover is never withdrawn.
        let updated_pill = DockRect::new(84.0, 16.0, 248.0, 46.0);
        let updated_card = DockRect::new(16.0, 72.0, 356.0, 210.0);
        let updated_region = DockHoverRegion::new(updated_pill, Some(updated_card), 12.0);
        assert_eq!(
            tracker.update_pointer(gap_pt.0, gap_pt.1, &updated_region),
            None,
            "layout while pointer rests in bar-to-card gap must preserve hover"
        );
        assert!(tracker.is_hovered());

        // Leaving into the outer shadow margin withdraws hover.
        assert_eq!(
            tracker.update_pointer(6.0, 67.0, &updated_region),
            Some(false)
        );
        assert!(!tracker.is_hovered());
    }

    #[test]
    fn leaving_bar_into_shadow_margin_closes_hover_immediately() {
        let pill = DockRect::new(16.0, 16.0, 180.0, 46.0);
        let region = DockHoverRegion::new(pill, None, 12.0);
        let mut tracker = DockHoverTracker::new();

        assert_eq!(tracker.update_pointer(100.0, 39.0, &region), Some(true));
        assert!(tracker.is_hovered());

        // Stepping 1pt off the pill into the transparent shadow margin closes hover.
        assert_eq!(
            tracker.update_pointer(100.0, pill.bottom() + 1.0, &region),
            Some(false)
        );
        assert!(!tracker.is_hovered());

        // Subsequent panel exit is a no-op once hover already closed.
        assert_eq!(tracker.pointer_exited(), None);

        // Jumping directly out of the panel from the bar closes hover via exit.
        assert_eq!(tracker.update_pointer(100.0, 39.0, &region), Some(true));
        assert_eq!(tracker.pointer_exited(), Some(false));
        assert!(!tracker.is_hovered());
    }
}
