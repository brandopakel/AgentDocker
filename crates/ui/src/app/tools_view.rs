//! Tools, the setup review, Settings, the agent terminal's frame, the
//! command console and Installation: the screens where the person wires
//! their tools to AgentDocker and looks after the app itself.
//!
//! They share one grammar. A card holds rows separated by hairlines; a
//! row is a title over one quiet line on the left and a single control on
//! the right. A state is a chip — an icon and its word — with its fix
//! beside it. A screen has at most one filled action, and a row only gets
//! one when it is the row that needs doing.
use super::chip::{Chip, Tone, chip, sentence};
use super::icons::{Icon, icon};
use super::style::{Colors, RADIUS_LG, RADIUS_MD, RADIUS_SM, UI, alpha, mix};
use super::view::{
    dot, empty, heading, kv_list, note, rule, section, segmented, small, status_word,
};
use super::*;
use crate::controls::{Kind, button as action, custom, ghost, input, primary, segment};
use agentdocker_core::readiness::State;
use agentdocker_core::runtime::{McpWiring, SupportTier, Wiring};
use agentdocker_core::setup::{self, Phase};
use iced::{
    Border, Center, Element, Fill, Length, Padding,
    widget::{Space, column, container, row, scrollable, text},
};

type ButtonStyle = iced::widget::button::Style;
type ButtonStatus = iced::widget::button::Status;

/// A string field of a CLI report, or "unknown".
fn field(json: &serde_json::Value, key: &str) -> String {
    json[key].as_str().unwrap_or("unknown").to_owned()
}

/// What a cleanup plan says of one thing it sweeps, by the kind the CLI
/// gives it; a kind this build does not know is shown as printed.
fn leftover_said(kind: &str) -> &str {
    match kind {
        "retired" => "left by a cleanup that stopped",
        "generation" => "an activation record no longer in use",
        "staging" => "left by an activation that stopped",
        "download" => "an update's download, installed or passed over",
        other => other,
    }
}

/// A saved setup plan's phase as the CLI printed it; none for a word this
/// build does not know, which is shown as printed and offers no move.
fn phase_of(plan: &serde_json::Value) -> Option<Phase> {
    plan["phase"].as_str()?.parse().ok()
}

/// A path with the home folder as `~`.
fn tilde(path: &std::path::Path) -> String {
    match std::env::var_os("HOME").map(std::path::PathBuf::from) {
        Some(home) => match path.strip_prefix(&home) {
            Ok(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => path.display().to_string(),
        },
        None => path.display().to_string(),
    }
}

/// Monospace for paths, commands, ids and versions; wraps anywhere, so a
/// long path breaks rather than running off its card.
fn mono<'a>(value: impl Into<String>, size: u32, color: iced::Color) -> iced::widget::Text<'a> {
    text(value.into())
        .size(size)
        .font(style::MONO)
        .color(color)
        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
}

fn padding(top: f32, right: f32, bottom: f32, left: f32) -> Padding {
    Padding {
        top,
        right,
        bottom,
        left,
    }
}

/// A flat fill with a radius and no border.
fn fill_style(
    background: iced::Color,
    radius: impl Into<iced::border::Radius>,
) -> container::Style {
    container::Style {
        background: Some(background.into()),
        border: Border {
            radius: radius.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// A card that holds its children inside its hairline: padding of one,
/// so a tinted header or footer strip does not paint over the border.
fn frame<'a>(content: impl Into<Element<'a, Message>>, c: Colors) -> Element<'a, Message> {
    container(content)
        .padding(1)
        .width(Fill)
        .style(move |_| c.card_style())
        .into()
}

/// Rows separated by rules inset to the row padding, for a card body.
fn rows_body<'a>(rows: Vec<Element<'a, Message>>, c: Colors) -> Element<'a, Message> {
    let mut list = column![].width(Fill);
    for (index, item) in rows.into_iter().enumerate() {
        if index > 0 {
            list = list.push(container(rule(c)).padding([0, 14]));
        }
        list = list.push(item);
    }
    list.into()
}

/// A group of settings as a macOS form draws one: its name above the box,
/// and the rows inside it. Ice, Stats and System Settings all put the name
/// outside; a strip inside the card cost every group a header row.
fn form_section<'a>(
    title_text: &'a str,
    body: impl Into<Element<'a, Message>>,
    c: Colors,
) -> Element<'a, Message> {
    let head = text(title_text).size(13).font(style::HEADING);
    column![
        container(head).padding([0, 4]),
        container(body).width(Fill).style(move |_| c.card_style()),
    ]
    .spacing(6)
    .width(Fill)
    .into()
}

/// A settings row: what it is on the left, the control on the right.
fn setting<'a>(
    title_text: impl Into<String>,
    control: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    container(
        row![text(title_text.into()).size(13).width(Fill), control.into()]
            .spacing(16)
            .align_y(Center),
    )
    .padding([8, 14])
    .width(Fill)
    .into()
}

/// A field row: its name over the input, for values too long to sit
/// beside it.
fn field_row<'a>(
    title_text: impl Into<String>,
    control: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    container(column![text(title_text.into()).size(13), control.into()].spacing(8))
        .padding([8, 14])
        .width(Fill)
        .into()
}

/// A focusable, labelled control with a style of its own, for the few
/// controls the shared ladder does not draw: a switch, a stepper's halves,
/// a palette swatch. Same keyboard and accessibility behaviour as every
/// other button.
fn bare<'a>(
    id: impl Into<String>,
    label: impl Into<String>,
    content: impl Into<Element<'a, Message>>,
    message: Option<Message>,
    pad: impl Into<Padding>,
    size: iced::Size<Length>,
    style: impl Fn(&iced::Theme, ButtonStatus) -> ButtonStyle + 'a,
) -> Element<'a, Message> {
    let (id, label) = (id.into(), label.into());
    let button = iced::widget::button(content)
        .padding(pad)
        .width(size.width)
        .height(size.height)
        .on_press_maybe(message.clone())
        .style(style);
    crate::controls::Control {
        content: button.into(),
        semantic: crate::accessibility::Semantic::button(id, label, message),
        button: true,
    }
    .into()
}

/// An on/off switch: a 36 × 20 track, accent when on, with a white thumb
/// at the end that is on. The spoken label says the state in words.
fn switch<'a>(
    id: impl Into<String>,
    label: impl Into<String>,
    on: bool,
    message: Option<Message>,
    c: Colors,
) -> Element<'a, Message> {
    let off_track = if c.dark {
        c.line_strong
    } else {
        mix(c.line_strong, c.muted, 0.25)
    };
    let thumb_fill = if on || !c.dark {
        iced::Color::WHITE
    } else {
        mix(c.muted, c.text, 0.25)
    };
    let enabled = message.is_some();
    let thumb = container(Space::new().width(16).height(16)).style(move |_| {
        c.dot(if enabled {
            thumb_fill
        } else {
            alpha(thumb_fill, 0.7)
        })
    });
    let lane: Element<'a, Message> = if on {
        row![Space::new().width(Fill), thumb].into()
    } else {
        row![thumb, Space::new().width(Fill)].into()
    };
    bare(
        id,
        label,
        lane,
        message,
        2,
        iced::Size::new(Length::Fixed(36.0), Length::Fixed(20.0)),
        move |_, status| {
            let base = if on { c.accent } else { off_track };
            let track = match status {
                ButtonStatus::Hovered | ButtonStatus::Pressed if on => c.accent_hover,
                ButtonStatus::Hovered | ButtonStatus::Pressed => mix(off_track, c.text, 0.10),
                ButtonStatus::Disabled => alpha(base, 0.45),
                ButtonStatus::Active => base,
            };
            ButtonStyle {
                background: Some(track.into()),
                text_color: c.text,
                border: Border {
                    radius: 10.0.into(),
                    ..Default::default()
                },
                shadow: Default::default(),
                snap: true,
            }
        },
    )
}

/// A number with a step down and a step up in one bordered control:
/// `−  14 pt  +`. Each half is its own labelled control and goes quiet at
/// its end of the range.
fn stepper<'a>(
    down: (&'static str, &'static str, Option<Message>),
    shown: String,
    up: (&'static str, &'static str, Option<Message>),
    c: Colors,
) -> Element<'a, Message> {
    let half = |(id, label, message): (&'static str, &'static str, Option<Message>),
                glyph: &'static str,
                left: bool| {
        bare(
            id,
            label,
            text(glyph).size(16).font(UI).center().width(Fill),
            message,
            [5, 0],
            iced::Size::new(Length::Fixed(32.0), Length::Fixed(30.0)),
            move |_, status| {
                let radius = RADIUS_SM - 1.0;
                ButtonStyle {
                    background: match status {
                        ButtonStatus::Hovered => Some(alpha(c.text, 0.06).into()),
                        ButtonStatus::Pressed => Some(alpha(c.text, 0.10).into()),
                        _ => None,
                    },
                    text_color: if status == ButtonStatus::Disabled {
                        alpha(c.muted, 0.4)
                    } else {
                        c.text
                    },
                    border: Border {
                        radius: if left {
                            iced::border::left(radius)
                        } else {
                            iced::border::right(radius)
                        },
                        ..Default::default()
                    },
                    shadow: Default::default(),
                    snap: true,
                }
            },
        )
    };
    container(
        row![
            half(down, "−", true),
            text(shown)
                .size(13)
                .font(UI)
                .center()
                .width(Length::Fixed(52.0)),
            half(up, "+", false)
        ]
        .align_y(Center),
    )
    .padding(1)
    .style(move |_| container::Style {
        background: Some(c.card.into()),
        border: Border {
            color: c.line_strong,
            width: 1.0,
            radius: RADIUS_SM.into(),
        },
        ..Default::default()
    })
    .into()
}

/// A disclosure: muted words and a chevron that says which way it opens.
fn disclosure<'a>(
    id: impl Into<String>,
    open: bool,
    message: Option<Message>,
    c: Colors,
) -> Element<'a, Message> {
    let words = if open { "Hide details" } else { "Details" };
    custom(
        id,
        words,
        row![
            text(words)
                .size(13)
                .line_height(iced::Pixels(crate::controls::LABEL_LINE))
                .font(UI),
            icon(
                if open {
                    Icon::ChevronUp
                } else {
                    Icon::ChevronDown
                },
                c.muted,
                13.0
            )
        ]
        .spacing(4)
        .align_y(Center),
        message,
        false,
        Kind::Ghost,
        [7, 8],
    )
}

/// A tool's mark: its own logo where the app has one (`app/logos.rs`),
/// otherwise two letters on the tool's own tint.
fn tool_mark<'a>(label: &str, seed: &str, c: Colors) -> Element<'a, Message> {
    if let Some(logo) = super::logos::Logo::for_runtime(seed) {
        return super::view::logo_tile(logo, 32.0, c);
    }
    let (tint, ink) = super::style::identity(seed, c.dark);
    let letters = mark_letters(label);
    container(text(letters).size(13).font(style::HEADING).color(ink))
        .center(32)
        .style(move |_| fill_style(tint, RADIUS_MD))
        .into()
}

/// The letters on a tool's mark: an acronym it leads with ("VS Code"),
/// the initials of its first two words ("Claude Code"), or the first two
/// letters of a one-word name ("Codex").
fn mark_letters(label: &str) -> String {
    let words: Vec<&str> = label
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    match words.as_slice() {
        [first, ..] if first.len() <= 3 && first.chars().all(char::is_uppercase) => {
            (*first).to_owned()
        }
        [first, second, ..] => first
            .chars()
            .take(1)
            .chain(second.chars().take(1))
            .collect::<String>()
            .to_uppercase(),
        [only] => {
            let mut chars = only.chars();
            let head: String = chars
                .next()
                .into_iter()
                .flat_map(char::to_uppercase)
                .collect();
            let tail: String = chars
                .next()
                .into_iter()
                .flat_map(char::to_lowercase)
                .collect();
            head + &tail
        }
        [] => "·".to_owned(),
    }
}

/// The state of one step in a short sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Done,
    /// The step that is next, or under way.
    Next,
    Waiting,
    /// The step was taken and what came of it is not known, or is not
    /// what was asked: to look at, not to wait for.
    Unsure,
}

/// The last stage of an installation: the running service switching to
/// the release that was installed. A preview has not asked yet. After an
/// apply the report's word decides, and only a service that reloaded and
/// answers is done: one that accepted the reload and went silent, and one
/// whose answer was lost, are said as that, since "done" for them was
/// false and "next launch" may be. A report with no word is read by its
/// `reloaded` key, as before.
///
/// An activation that changed nothing asked the service nothing, and so
/// proves nothing about it: the service may be the one an earlier,
/// refused reload left serving the release before. There the stage is
/// done only on the report's own evidence that the service answering is
/// this release's (`serving`), and otherwise says what is outstanding:
/// another release's service, no service at all, or one whose release
/// the report cannot tell, which is none of the others.
fn switch_over(
    preview: bool,
    handover: Option<agentdocker_core::desktop_report::Handover>,
    reloaded: bool,
    serving: crate::desktop::Serving,
) -> (Step, Option<&'static str>) {
    use crate::desktop::Serving;
    use agentdocker_core::desktop_report::Handover;
    if preview {
        return (Step::Waiting, Some("next launch"));
    }
    match handover {
        Some(Handover::Reloaded) => (Step::Done, None),
        Some(Handover::Unchanged) => match serving {
            Serving::This => (Step::Done, Some("the service already runs this release")),
            Serving::Another => (
                Step::Next,
                Some("the service runs another release until it is restarted"),
            ),
            Serving::Nobody => (Step::Next, Some("next launch")),
            Serving::Unknown => (
                Step::Unsure,
                Some("a service answers; `agentdocker daemon status` says which release"),
            ),
        },
        Some(Handover::NoDaemon) => (Step::Next, Some("next launch")),
        Some(Handover::Refused) => (
            Step::Next,
            Some("the service keeps the earlier release until it is restarted"),
        ),
        Some(Handover::ReloadedSilent) => (
            Step::Unsure,
            Some("the service reloaded and has not answered since"),
        ),
        Some(Handover::Unknown) => (Step::Unsure, Some("what the service did is not known")),
        None if reloaded => (Step::Done, None),
        None => (Step::Next, Some("next launch")),
    }
}

/// The Switch over stage of an install, update or rollback report.
fn switch_stage(report: &serde_json::Value) -> (Step, Option<&'static str>) {
    switch_over(
        report["preview"] == true,
        crate::desktop::handover(report),
        report["daemon"]["reloaded"] == true,
        crate::desktop::serving(report),
    )
}

/// A tool that declares its MCP servers in each agent's own file (Docker
/// Agent's YAML), so that there is no file of its own to read as
/// configured or not, and setup takes the agent file it should edit.
fn per_agent_file(runtime: &RuntimeInfo) -> bool {
    agentdocker_core::runtime::spec(&runtime.name)
        .is_some_and(|spec| spec.mcp == McpWiring::AgentConfig)
}

/// Words for how a tool's integration is wired, and their tone.
fn wiring_word(wiring: Wiring, c: Colors) -> (&'static str, iced::Color) {
    match wiring {
        Wiring::Wired => ("Configured", c.green),
        Wiring::Unverified => ("Configured, unverified", c.amber),
        Wiring::Missing => ("Not configured", c.amber),
        Wiring::Unsupported => ("Not available", c.faint),
    }
}

/// The colour a terminal palette draws its prompt in: its yellow, the
/// bright one on a dark ground.
fn prompt_ink(palette: &crate::theme::Palette) -> iced::Color {
    let ground: iced::Color = palette.ground.into();
    let dark = 0.299 * ground.r + 0.587 * ground.g + 0.114 * ground.b < 0.5;
    palette.ansi[if dark { 11 } else { 3 }].into()
}

/// What one tool's row needs to know, worked out once for the row and its
/// details.
struct ToolState<'a> {
    expanded: bool,
    installed: bool,
    reporting: bool,
    supported: bool,
    unverified: bool,
    missing: bool,
    /// Its hooks were installed by an earlier version and lack events this
    /// one expects: Set up is offered even while its sessions report.
    outdated: bool,
    sessions: Vec<&'a AgentRecord>,
    /// The tool's state as the row's chip: the part of its words that is
    /// the state, the rest (connected, configured, installed, what is
    /// missing) and the version its detail.
    chip: Chip,
}

impl App {
    fn tool_state<'a>(&'a self, runtime: &RuntimeInfo) -> ToolState<'a> {
        let expanded = self.shell.connection_details.as_deref() == Some(runtime.name.as_str());
        let installed = runtime.installed();
        let reporting = self.tool_reports(&runtime.name);
        let supported = runtime.support_tier != SupportTier::InventoryOnly;
        let unverified = runtime.mcp == Wiring::Unverified || runtime.hooks == Wiring::Unverified;
        let sessions: Vec<_> = self
            .agents
            .iter()
            .filter(|agent| agent.spec.runtime == runtime.name && self.live_session(agent))
            .collect();
        // Each session's readiness is the one decision; the tool's word
        // sums them up.
        let states: Vec<_> = sessions
            .iter()
            .map(|agent| self.readiness_decision(agent).state)
            .collect();
        // A receiver holding input for the person's typing is a ready one.
        let ready = self.link.is_up()
            && states
                .iter()
                .any(|state| matches!(state, State::Ready { .. } | State::HeldForTyping));
        let missing =
            installed && (runtime.mcp == Wiring::Missing || runtime.hooks == Wiring::Missing);
        let outdated = installed && runtime.hooks_outdated();
        // A session whose delivery is held — its receiver paused, or its
        // provider blocked, which pauses it — or whose receiver has gone
        // quiet is not one whose input waits for a prompt: it is one whose
        // route needs attention, and it says which.
        let paused = states
            .iter()
            .any(|state| matches!(state, State::Paused | State::ProviderBlocked(_)));
        let stale = !paused && states.contains(&State::Silent);
        // Keep the overview compact; individual sessions and receipts
        // remain in Details. Saved configuration is not contact evidence.
        // "Needs setup" says what: a release can require a hook event
        // a wired machine never had, and the person has to be told
        // which, not sent to look. "Connected" says what is not
        // there either: with no input route at all, nothing reaches
        // the session while it is idle, so messages wait for its next
        // prompt; with a route that is paused or silent, they wait for
        // that to be put right.
        // Hooks an earlier version installed still connect a session, but
        // without the events added since: a connected row says so, unless
        // delivery itself needs attention, which then keeps the chip and
        // carries the outdated hooks in its detail.
        // The chip says the state; what comes before it in the full words
        // (connected, configured, installed) or after it (what is
        // missing, where the browser agent comes from) is its detail.
        let held = reporting && (paused || stale);
        let (glyph, tone, word, lead_is_state) = if reporting && outdated && !held {
            (
                Some(Icon::Alert),
                Tone::Attention,
                super::missing_setup(runtime),
                true,
            )
        } else if ready {
            (
                Some(Icon::Check),
                Tone::Positive,
                "Receiving messages".to_owned(),
                true,
            )
        } else if reporting && paused {
            (
                Some(Icon::Pause),
                Tone::Attention,
                "Connected · messages paused".to_owned(),
                false,
            )
        } else if reporting && stale {
            (
                Some(Icon::Alert),
                Tone::Attention,
                "Connected · not heard from recently".to_owned(),
                false,
            )
        } else if reporting {
            (
                Some(Icon::Clock),
                Tone::Info,
                "Connected · messages wait for its next prompt".to_owned(),
                false,
            )
        } else if !installed {
            (None, Tone::Neutral, "Not installed".to_owned(), true)
        } else if runtime.in_browser() {
            // No session of it appears unless one came in through the
            // connector: say which here, where the person comes to ask
            // why their browser agent is or is not listed.
            (
                None,
                if sessions.is_empty() {
                    Tone::Neutral
                } else {
                    Tone::Positive
                },
                super::in_browser_word(runtime, sessions.len(), self.connector.as_ref()),
                true,
            )
        } else if per_agent_file(runtime) {
            // Not "integration unavailable": setup wires it, one agent file
            // at a time, as its details say.
            (
                None,
                Tone::Neutral,
                "Installed · set up per agent file".to_owned(),
                false,
            )
        } else if !supported {
            (
                None,
                Tone::Neutral,
                "Installed · integration unavailable".to_owned(),
                false,
            )
        } else if unverified {
            (
                Some(Icon::Alert),
                Tone::Attention,
                "Setup needs review".to_owned(),
                true,
            )
        } else if missing {
            (
                Some(Icon::Alert),
                Tone::Attention,
                super::missing_setup(runtime),
                true,
            )
        } else {
            (
                Some(Icon::Clock),
                Tone::Info,
                "Configured · waiting for contact".to_owned(),
                false,
            )
        };
        let (state, rest) = match word.split_once(" · ") {
            Some((head, tail)) if lead_is_state => (head.to_owned(), Some(sentence(tail))),
            Some((head, tail)) => (sentence(tail), Some(head.to_owned())),
            None => (word.clone(), None),
        };
        let version = runtime.version.clone();
        // A held delivery is the chip; outdated hooks are its fix too.
        let hooks =
            (held && outdated).then(|| super::missing_setup(runtime).replacen(" · ", ", ", 1));
        let detail = [rest, hooks, version]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        let chip =
            Chip::new(format!("tool-state-{}", runtime.name), glyph, state, tone).detail(detail);
        ToolState {
            expanded,
            installed,
            reporting,
            supported,
            unverified,
            missing,
            outdated,
            sessions,
            chip,
        }
    }

    /// Tools: the setup under review and the connection check when one is
    /// open, then one card with a row per tool.
    pub(super) fn connections(&self, c: Colors) -> Element<'_, Message> {
        let mut page = column![].spacing(16).width(Fill);
        // Busy is a chip, a failure one line beside the alert mark.
        if self.setup_busy {
            page = page.push(chip(
                "setup-busy",
                Some(Icon::Ring),
                "Checking…",
                Tone::Info,
                c,
            ));
        }
        if let Some(error) = &self.shell.setup_error {
            page = page.push(super::view::error_line("setup-error", error, c));
        }
        if let Some(plan) = &self.setup_plan {
            page = page.push(self.setup_view(plan, c));
        }
        if let Some(health) = &self.setup_health {
            page = page.push(self.health_view(health, c));
        }
        let mut runtimes: Vec<_> = self
            .runtimes
            .iter()
            .filter(|r| self.shell.other_tools || r.installed())
            .collect();
        runtimes.sort_by_key(|r| (!r.installed(), r.support_tier));
        let other_count = self.runtimes.iter().filter(|r| !r.installed()).count();
        if runtimes.is_empty() {
            page = page.push(empty(None, c));
        }
        // One filled action on the screen: the first tool that needs
        // setting up; the others' Set up step down to an outline, and all
        // of them do while a setup is under review (its Connect leads).
        let mut led = self.setup_plan.is_some();
        let mut rows: Vec<Element<'_, Message>> = runtimes
            .into_iter()
            .map(|runtime| {
                let needs = self.tool_needs_action(runtime);
                let lead = needs && !led;
                led |= needs;
                self.tool_row(runtime, lead, c)
            })
            .collect();
        if other_count > 0 {
            let words = format!("Other tools ({other_count})");
            rows.push(
                container(custom(
                    "other-tools",
                    words.clone(),
                    row![
                        text(words)
                            .size(13)
                            .line_height(iced::Pixels(crate::controls::LABEL_LINE))
                            .font(UI)
                            .color(c.muted),
                        icon(
                            if self.shell.other_tools {
                                Icon::ChevronUp
                            } else {
                                Icon::ChevronDown
                            },
                            c.muted,
                            13.0
                        )
                    ]
                    .spacing(6)
                    .align_y(Center),
                    Some(Message::OtherTools),
                    false,
                    Kind::Ghost,
                    [7, 10],
                ))
                .padding([6, 6])
                .into(),
            );
        }
        if !rows.is_empty() {
            let mut list = column![].width(Fill);
            for (index, item) in rows.into_iter().enumerate() {
                if index > 0 {
                    list = list.push(rule(c));
                }
                list = list.push(item);
            }
            page = page.push(frame(list, c));
        }
        if !self.discovered.is_empty() {
            page = page.push(action(
                "register-all-discovered",
                format!("Connect all ({})", self.discovered.len()),
                self.link.is_up().then_some(Message::AdoptAll),
                false,
            ));
        }
        if !self.setup_history.is_empty() {
            let rows: Vec<Element<'_, Message>> = self
                .setup_history
                .iter()
                .map(|plan| -> Element<'_, Message> {
                    let id = field(plan, "id");
                    let word = field(plan, "phase");
                    let phase = phase_of(plan);
                    // A plan says its phase, or which move stopped part-way.
                    let stopped = self.setup_interrupted(phase);
                    let (glyph, tone) = match phase {
                        _ if stopped.is_some() => (Some(Icon::Alert), Tone::Attention),
                        Some(Phase::Applied) => (Some(Icon::Check), Tone::Positive),
                        Some(Phase::Refused) => (Some(Icon::Alert), Tone::Attention),
                        Some(Phase::Prepared) if plan["reason"].as_str().is_some() => {
                            (Some(Icon::Alert), Tone::Attention)
                        }
                        Some(Phase::Prepared | Phase::Applying) => (None, Tone::Info),
                        Some(Phase::Undoing | Phase::Undone) | None => (None, Tone::Neutral),
                    };
                    let label = stopped.map_or_else(|| word.clone(), str::to_lowercase);
                    container(custom(
                        format!("saved-setup-{id}"),
                        format!("{label} · {id}"),
                        row![
                            mono(agentdocker_core::short(&id).to_owned(), 12, c.text).width(Fill),
                            chip(
                                format!("saved-setup-phase-{id}"),
                                glyph,
                                stopped.map_or_else(|| sentence(&word), str::to_owned),
                                tone,
                                c
                            ),
                            icon(Icon::ChevronRight, c.faint, 13.0)
                        ]
                        .spacing(12)
                        .align_y(Center),
                        (!self.setup_busy).then_some(Message::Setup(vec!["--show".into(), id])),
                        false,
                        Kind::Quiet,
                        [9, 10],
                    ))
                    .padding([2, 6])
                    .into()
                })
                .collect();
            page = page.push(section("Setup history", None, column(rows), c));
        }
        page.into()
    }

    /// The words for a saved plan that was interrupted, or none when it was
    /// not: its receipt recorded the start of an apply or an undo and not
    /// the end, and this window is running no setup operation that could be
    /// the one writing it. Such a plan is at rest part-way, so it gets no
    /// progress mark, only what stopped.
    fn setup_interrupted(&self, phase: Option<Phase>) -> Option<&'static str> {
        match phase? {
            _ if self.setup_busy => None,
            Phase::Applying => Some("Apply interrupted"),
            Phase::Undoing => Some("Undo interrupted"),
            Phase::Prepared | Phase::Applied | Phase::Undone | Phase::Refused => None,
        }
    }

    /// Whether a tool's row offers Set up.
    fn tool_needs_action(&self, runtime: &RuntimeInfo) -> bool {
        let state = self.tool_state(runtime);
        state.installed
            && state.supported
            && (state.outdated || ((state.missing || state.unverified) && !state.reporting))
    }

    /// One tool: its mark, its name over its status, and one thing to do
    /// at the right — Set up when it needs it, filled only for the `lead`
    /// tool — then Details.
    fn tool_row<'a>(
        &'a self,
        runtime: &'a RuntimeInfo,
        lead: bool,
        c: Colors,
    ) -> Element<'a, Message> {
        let narrow = self.narrow();
        let state = self.tool_state(runtime);
        let needs_action = self.tool_needs_action(runtime);
        // The state is a chip after the name, with Set up beside it when
        // that is the fix; the rest of its words and the version are the
        // chip's detail.
        let status = state.chip.clone().view(c);
        let mut trailing = row![].spacing(6).align_y(Center);
        if needs_action {
            let id = format!("setup-{}", runtime.name);
            let press = (!self.setup_busy).then_some(Message::Setup(vec![
                runtime.name.clone(),
                "--preview".into(),
            ]));
            trailing = trailing.push(if lead {
                primary(id, "Set up", press)
            } else {
                action(id, "Set up", press, false)
            });
        }
        trailing = trailing.push(disclosure(
            format!("connection-details-{}", runtime.name),
            state.expanded,
            Some(Message::ConnectionDetails(runtime.name.clone())),
            c,
        ));
        let mut head = row![].spacing(12).align_y(Center);
        if !narrow {
            head = head.push(tool_mark(&runtime.label, &runtime.name, c));
        }
        head = head.push(
            column![
                row![text(runtime.label.clone()).size(14).font(UI), status]
                    .spacing(8)
                    .align_y(Center),
                small(runtime.support_label(), c),
            ]
            .spacing(2)
            .width(Fill),
        );
        head = head.push(trailing);
        let mut block = column![container(head).padding([12, 16]).width(Fill)].width(Fill);
        if state.expanded {
            block = block.push(
                container(self.tool_details(runtime, &state, c))
                    .padding(padding(2.0, 16.0, 18.0, if narrow { 16.0 } else { 60.0 }))
                    .width(Fill),
            );
        }
        block.into()
    }

    /// A tool's details: one line per check, the facts as a definition
    /// list, its live sessions, and the three ways to look further.
    fn tool_details<'a>(
        &'a self,
        runtime: &'a RuntimeInfo,
        state: &ToolState<'a>,
        c: Colors,
    ) -> Element<'a, Message> {
        // One definition list: how each piece is wired, as a dot and a
        // word, then the facts about the tool itself.
        let wired = |wiring: Wiring| -> Element<'a, Message> {
            let (word, tone) = wiring_word(wiring, c);
            status_word(word, tone, c)
        };
        let per_agent_file = per_agent_file(runtime);
        let support_tone = match runtime.support_tier {
            SupportTier::Supported => c.green,
            SupportTier::Partial => c.amber,
            SupportTier::InventoryOnly => c.faint,
        };
        let mut facts: Vec<(String, Element<'a, Message>)> = vec![
            (
                "Support".into(),
                status_word(runtime.support_label(), support_tone, c),
            ),
            (
                "MCP".into(),
                if per_agent_file {
                    super::view::tip(
                        status_word("In each agent's YAML", c.faint, c),
                        format!(
                            "{} reads MCP servers from the toolsets of each agent's YAML file. `agentdocker setup {} --agent <file>` adds AgentDocker's to one.",
                            runtime.label, runtime.name
                        ),
                        c,
                    )
                } else {
                    wired(runtime.mcp)
                },
            ),
            (
                "Hooks".into(),
                if state.outdated {
                    status_word("Outdated", c.amber, c)
                } else {
                    wired(runtime.hooks)
                },
            ),
        ];
        if let Some(spec) = agentdocker_core::runtime::spec(&runtime.name)
            && spec.launch_binding.is_some()
        {
            let cli_name = spec.clis.first().copied().unwrap_or(spec.name);
            let (word, tone, why) = match runtime.shell {
                Wiring::Wired => (
                    "Wake on messages",
                    c.green,
                    if runtime.name == "claude-code" {
                        "Your shell startup file wraps `claude` for guided terminal start and keeps the channel flag on plain launches so sessions wake when a message arrives.".to_owned()
                    } else {
                        format!(
                            "Your shell startup file wraps `{cli_name}` so interactive project launches open guided terminal start with live idle wake."
                        )
                    },
                ),
                Wiring::Missing => (
                    "At their next prompt",
                    c.amber,
                    if runtime.name == "claude-code" {
                        "A `claude` started in a terminal sees messages at its next prompt. Wake terminal sessions wraps `claude`, `codex`, and `agy` for guided terminal start and adds the channel flag to `claude`.".to_owned()
                    } else {
                        format!(
                            "A `{cli_name}` started directly in a terminal runs outside AgentDocker's launcher. Wake terminal sessions wraps `claude`, `codex`, and `agy` for guided terminal start and idle wake."
                        )
                    },
                ),
                Wiring::Unverified => (
                    "Older setup",
                    c.amber,
                    "An older or modified AgentDocker block is in your shell startup file. Wake terminal sessions replaces it.".to_owned(),
                ),
                Wiring::Unsupported => (
                    "Shell not supported",
                    c.faint,
                    if runtime.name == "claude-code" {
                        "Setup knows zsh, bash and fish. Use `agentdocker start` in a project, or start claude with --dangerously-load-development-channels server:agentdocker yourself.".to_owned()
                    } else {
                        format!(
                            "Setup knows zsh, bash and fish. Use `agentdocker` or `agentdocker start` in a project folder to launch `{cli_name}` with guided role and idle wake."
                        )
                    },
                ),
            };
            let mut value =
                column![super::view::tip(status_word(word, tone, c), why, c)].spacing(4);
            if state.installed && matches!(runtime.shell, Wiring::Missing | Wiring::Unverified) {
                value = value.push(
                    container(action(
                        format!("setup-shell-{}", runtime.name),
                        "Wake terminal sessions",
                        (!self.setup_busy)
                            .then_some(Message::Setup(vec!["--shell".into(), "--preview".into()])),
                        false,
                    ))
                    .padding(padding(4.0, 0.0, 2.0, 0.0)),
                );
            }
            facts.push(("Shell".into(), value.into()));
        }
        // What is known, and nothing about what is not.
        if let Some(version) = &runtime.version {
            facts.push(("Version".into(), text(version.clone()).size(13).into()));
        }
        if let Some(path) = &runtime.cli {
            facts.push(("Command".into(), mono(tilde(path), 12, c.text).into()));
        }
        for app in &runtime.apps {
            facts.push((
                "Application".into(),
                text(app.label.clone()).size(13).into(),
            ));
        }
        for extension in &runtime.extensions {
            facts.push((
                "Browser".into(),
                text(super::extension_words(extension)).size(13).into(),
            ));
        }
        let mut notes: Vec<Element<'a, Message>> = Vec::new();
        if runtime.in_browser() && state.installed {
            // The connector is what brings a browser agent here: its
            // address and pairing code are what the person needs at the
            // vendor's settings and on the consent page, and this card is
            // where they look for them.
            match &self.connector {
                Some(serving) => {
                    // Where to paste it is the address's tooltip.
                    facts.push((
                        "URL".into(),
                        super::view::tip(
                            mono(serving.mcp_url(), 12, c.text),
                            super::add_connector_words(&runtime.name),
                            c,
                        ),
                    ));
                    facts.push((
                        "Code".into(),
                        mono(serving.pairing_code.clone(), 13, c.text).into(),
                    ));
                }
                None => {
                    facts.push((
                        "Connector".into(),
                        chip(
                            format!("connector-off-{}", runtime.name),
                            None,
                            "Not running",
                            Tone::Neutral,
                            c,
                        ),
                    ));
                    if cfg!(target_os = "macos") || cfg!(target_os = "linux") {
                        let busy = |tunnel| self.connector_busy == Some(tunnel);
                        notes.push(Element::from(
                            row![
                                super::view::tip(
                                    action(
                                        format!("connector-tailscale-{}", runtime.name),
                                        if busy(super::ConnectorTunnel::Tailscale) {
                                            "Starting…"
                                        } else {
                                            "Tailscale"
                                        },
                                        self.connector_busy.is_none().then_some(
                                            Message::ConnectorEnable(
                                                super::ConnectorTunnel::Tailscale
                                            )
                                        ),
                                        false
                                    ),
                                    "Same address; needs Funnel",
                                    c
                                ),
                                super::view::tip(
                                    action(
                                        format!("connector-cloudflare-{}", runtime.name),
                                        if busy(super::ConnectorTunnel::Cloudflared) {
                                            "Starting…"
                                        } else {
                                            "Cloudflare"
                                        },
                                        self.connector_busy.is_none().then_some(
                                            Message::ConnectorEnable(
                                                super::ConnectorTunnel::Cloudflared
                                            )
                                        ),
                                        false
                                    ),
                                    "A new address after each restart",
                                    c
                                ),
                            ]
                            .spacing(8)
                            .wrap(),
                        ));
                    }
                    if let Some(error) = &self.connector_error {
                        notes.push(super::view::error_line("connector-error", error, c));
                    }
                }
            }
        }
        if let Some(unfinished) = &runtime.unfinished_setup {
            notes.push(super::view::alert_mark(
                format!("unfinished-setup-{}", runtime.name),
                unfinished.summary_line(),
                c,
            ));
        }
        for why in &runtime.incomplete {
            notes.push(super::view::alert_mark(
                format!("inventory-incomplete-{}", runtime.name),
                format!("Inventory incomplete: {why}"),
                c,
            ));
        }
        let mut details = column![kv_list(facts, c)].spacing(16).width(Fill);
        if !state.sessions.is_empty() {
            let mut sessions = column![].spacing(10);
            let now = Utc::now();
            for agent in &state.sessions {
                let seen = |kind| {
                    agent.adapter_contacts.get(&kind).is_some_and(|contact| {
                        self.link.is_up() && contact.current_for(agent.process_started_at, now)
                    })
                };
                // Each route's contact as a chip: *MCP · recent*, *Hooks ·
                // none*. The words are all there is to say.
                let contact = |name: &str, seen: bool| {
                    chip(
                        format!("contact-{name}-{}", agent.id),
                        seen.then_some(Icon::Check),
                        format!("{name} · {}", if seen { "recent" } else { "none" }),
                        if seen { Tone::Positive } else { Tone::Neutral },
                        c,
                    )
                };
                let readiness = self.input_readiness(agent);
                let mut entry = column![
                    row![
                        text(self.display_name(agent)).size(13).font(UI).width(Fill),
                        readiness
                            .chip(format!("tool-session-readiness-{}", agent.id))
                            .view(c)
                    ]
                    .spacing(12)
                    .align_y(Center),
                    row![
                        contact("MCP", seen(agentdocker_core::AdapterKind::Mcp)),
                        contact("Hooks", seen(agentdocker_core::AdapterKind::Hooks))
                    ]
                    .spacing(6)
                    .wrap()
                ]
                .spacing(6);
                if let Some(fix) = self.fix_view(agent, "tools", c) {
                    entry = entry.push(fix);
                }
                sessions = sessions.push(container(entry).padding([10, 12]).width(Fill).style(
                    move |_| container::Style {
                        background: Some(mix(c.card, c.raised, 0.45).into()),
                        border: Border {
                            color: c.line,
                            width: 1.0,
                            radius: RADIUS_MD.into(),
                        },
                        ..Default::default()
                    },
                ));
            }
            details = details.push(sessions);
        }
        if !notes.is_empty() {
            details = details.push(column(notes).spacing(8).width(Fill));
        }
        details = details.push(
            row![
                action(
                    format!("setup-review-{}", runtime.name),
                    "Review setup",
                    (!self.setup_busy && state.supported).then_some(Message::Setup(vec![
                        runtime.name.clone(),
                        "--preview".into(),
                    ])),
                    false
                ),
                ghost(
                    "connection-health",
                    "Check connections",
                    (!self.setup_busy).then_some(Message::Setup(vec!["--health".into()])),
                ),
                ghost(
                    "saved-setups",
                    "Setup history",
                    (!self.setup_busy).then_some(Message::Setup(vec!["--list".into()])),
                )
            ]
            .spacing(6)
            .wrap(),
        );
        details.into()
    }

    /// The connection check, in words: one line per installed tool with
    /// what needs attention under it, and a way to put it away.
    pub(super) fn health_view(
        &self,
        health: &serde_json::Value,
        c: Colors,
    ) -> Element<'_, Message> {
        let installed: BTreeSet<&str> = self
            .runtimes
            .iter()
            .filter(|r| r.installed())
            .map(|r| r.name.as_str())
            .collect();
        let mut rows = Vec::new();
        for runtime in health["runtimes"].as_array().into_iter().flatten() {
            let name = field(runtime, "name");
            if !installed.contains(name.as_str()) {
                continue;
            }
            let label = self
                .runtimes
                .iter()
                .find(|r| r.name == name)
                .map(|r| r.label.clone())
                .unwrap_or(name);
            let mut problems = Vec::new();
            for check in runtime["checks"].as_array().into_iter().flatten() {
                let status = field(check, "status");
                if matches!(
                    status.as_str(),
                    "ok" | "executable_available" | "unsupported"
                ) {
                    continue;
                }
                problems.push(format!(
                    "{}: {}",
                    field(check, "channel"),
                    field(check, "detail")
                ));
            }
            // Checked is a chip; a problem the alert chip, its first line
            // printed and all of them its detail.
            let mark: Element<'_, Message> = if problems.is_empty() {
                chip(
                    format!("health-ok-{label}"),
                    Some(Icon::Check),
                    "Configuration checked",
                    Tone::Positive,
                    c,
                )
            } else {
                super::view::alert_mark(format!("health-{label}"), problems.join("\n"), c)
            };
            let line = row![text(label).size(14).font(UI).width(Fill), mark]
                .spacing(12)
                .align_y(Center);
            rows.push(container(line).padding([10, 16]).width(Fill).into());
        }
        section(
            "Connection check",
            Some(ghost("close-health", "Close", Some(Message::SetupClose))),
            rows_body(rows, c),
            c,
        )
    }

    /// One setup plan as a reviewed change: what it is for, the steps from
    /// preview to a session that has loaded it, each file it touches as a
    /// diff of the entries it adds or takes back, and one Connect.
    pub(super) fn setup_view(&self, plan: &serde_json::Value, c: Colors) -> Element<'_, Message> {
        let plan_id = plan["id"].as_str().filter(|id| !id.is_empty());
        let id = plan_id.unwrap_or("unknown").to_owned();
        let phase = phase_of(plan);
        let changes: Vec<&serde_json::Value> =
            plan["changes"].as_array().into_iter().flatten().collect();
        let tool = changes
            .first()
            .map(|change| field(change, "runtime"))
            .or_else(|| {
                let targets = plan["targets"].as_array()?;
                (targets.len() == 1)
                    .then(|| targets[0].as_str().map(str::to_owned))
                    .flatten()
            })
            .and_then(|name| self.runtimes.iter().find(|r| r.name == name))
            .map(|r| r.label.clone());
        let shell_plan = changes
            .iter()
            .any(|change| field(change, "channel") == "shell");
        // The card is named for what it sets up; its state is the
        // footer's chip.
        let title_text = match &tool {
            Some(_) if shell_plan => "Shell".to_owned(),
            Some(tool) => tool.clone(),
            None => "Setup".to_owned(),
        };
        let applied = phase == Some(Phase::Applied);
        let undone = phase == Some(Phase::Undone);
        let stopped = self.setup_interrupted(phase);
        let reason = plan["reason"].as_str().filter(|s| !s.is_empty());
        let next_command = plan["next_command"].as_str().filter(|s| !s.is_empty());
        let any = !changes.is_empty();
        let has_body = any || reason.is_some() || next_command.is_some();
        // The files, in the plan's order, each with the entries it gains.
        let mut files: Vec<(String, Vec<String>)> = Vec::new();
        for change in &changes {
            let what = match field(change, "channel").as_str() {
                "mcp" => "MCP".to_owned(),
                "activity hooks" | "hooks" => "Hooks".to_owned(),
                "shell" => "Shell".to_owned(),
                other => other.to_owned(),
            };
            let line = format!("{what}: {}", field(change, "action"));
            let path = change["path"]
                .as_str()
                .map(|p| tilde(std::path::Path::new(p)))
                .unwrap_or_default();
            match files.iter_mut().find(|(p, _)| *p == path) {
                Some((_, lines)) => lines.push(line),
                None => files.push((path, vec![line])),
            }
        }
        let header = container(
            row![
                container(icon(Icon::File, c.muted, 16.0))
                    .center(32)
                    .style(move |_| c.tile(RADIUS_MD)),
                heading(title_text, 15).width(Fill)
            ]
            .spacing(12)
            .align_y(Center),
        )
        .padding([12, 15]);
        let mut body = column![].spacing(14).width(Fill);
        if let Some(reason) = reason {
            body = body.push(super::view::alert_mark("setup-refusal-reason", reason, c));
        }
        if let Some(next_command) = next_command {
            body = body
                .push(column![small("Next step", c), mono(next_command, 12, c.text)].spacing(4));
        }
        if any {
            for (path, lines) in files {
                body = body.push(diff_block(path, lines, undone, c));
            }
        }
        // Connect is there where an apply has work to do: a plan not yet
        // applied, or one whose apply stopped part-way (whatever it holds).
        let applicable = !self.setup_busy
            && matches!(
                phase.map(|phase| phase.next(false)),
                Some(Ok(setup::Step::Work { .. }))
            )
            && (any || stopped.is_some())
            && plan_id.is_some();
        // The state is the chip's word; what loads a saved change is its
        // detail.
        let (state_word, glyph, tone, next) = match (phase, stopped) {
            (Some(Phase::Applied), _) if shell_plan => (
                "Saved",
                Some(Icon::Check),
                Tone::Positive,
                Some("Open a new terminal to load it"),
            ),
            (Some(Phase::Applied), _) => (
                "Saved",
                Some(Icon::Check),
                Tone::Positive,
                Some("Start a fresh session to load it"),
            ),
            (Some(Phase::Undone), _) => ("Undone", None, Tone::Neutral, None),
            (Some(Phase::Refused), _) => (
                "Refused",
                Some(Icon::Alert),
                Tone::Attention,
                Some("Nothing was written"),
            ),
            // At rest part-way: what stopped and the button that finishes
            // it, with no progress mark for work nothing is doing.
            (Some(Phase::Applying), Some(stopped)) => (
                stopped,
                Some(Icon::Alert),
                Tone::Attention,
                Some("Connect again to finish it"),
            ),
            (Some(Phase::Undoing), Some(stopped)) => (
                stopped,
                Some(Icon::Alert),
                Tone::Attention,
                Some("Undo again to finish it"),
            ),
            (Some(Phase::Applying), None) => ("Applying…", Some(Icon::Ring), Tone::Info, None),
            (Some(Phase::Undoing), None) => ("Undoing…", Some(Icon::Ring), Tone::Info, None),
            (Some(Phase::Prepared), _) if reason.is_some() => (
                "Stopped before writing",
                Some(Icon::Alert),
                Tone::Attention,
                Some("Nothing was written"),
            ),
            (Some(Phase::Prepared) | None, _) if !any => {
                ("Nothing to change", None, Tone::Neutral, None)
            }
            (Some(Phase::Prepared) | None, _) => {
                ("Waiting for you", Some(Icon::Alert), Tone::Attention, None)
            }
        };
        let mut state_chip = Chip::new("setup-state", glyph, state_word, tone);
        if let Some(next) = next {
            state_chip = state_chip.detail(next);
        }
        let mut buttons = row![ghost(
            "close-setup",
            "Close",
            (!self.setup_busy).then_some(Message::SetupClose),
        )]
        .spacing(4)
        .align_y(Center);
        // Undo takes back an applied plan, and finishes an undo that began.
        if (applied || phase == Some(Phase::Undoing)) && plan_id.is_some() {
            buttons = buttons.push(action(
                "undo-setup",
                "Undo",
                (!self.setup_busy).then_some(Message::Setup(vec!["--undo".into(), id.clone()])),
                false,
            ));
        }
        if applicable {
            buttons = buttons.push(primary(
                "apply-setup",
                "Connect",
                Some(Message::Setup(vec!["--apply".into(), id.clone()])),
            ));
        }
        let footer = container(
            row![container(state_chip.view(c)).width(Fill), buttons]
                .spacing(12)
                .align_y(Center),
        )
        .padding([9, 12])
        .width(Fill)
        .style(move |_| {
            fill_style(
                mix(c.card, c.raised, 0.5),
                iced::border::bottom(RADIUS_LG - 1.0),
            )
        });
        let mut card = column![header, rule(c)].width(Fill);
        if has_body {
            card = card.push(container(body).padding([14, 16]));
        }
        frame(card.push(rule(c)).push(footer), c)
    }

    /// Settings: one card per section, a row per setting with the control
    /// at its right.
    pub(super) fn settings_view(&self, c: Colors) -> Element<'_, Message> {
        let s = &self.settings;
        let appearance = form_section(
            "Appearance",
            rows_body(
                vec![
                    setting(
                        "Theme",
                        segmented(
                            vec![
                                segment(
                                    "light-theme",
                                    "Light",
                                    Some(Message::Dark(false)),
                                    !self.shell.catalog.dark,
                                ),
                                segment(
                                    "dark-theme",
                                    "Dark",
                                    Some(Message::Dark(true)),
                                    self.shell.catalog.dark,
                                ),
                            ],
                            c,
                        ),
                    ),
                    setting(
                        "Text size",
                        stepper(
                            (
                                "smaller-ui",
                                "Smaller text",
                                (s.text_size > 10.0)
                                    .then_some(Message::TextSize(s.text_size - 1.0)),
                            ),
                            format!("{:.0} pt", s.text_size),
                            (
                                "larger-ui",
                                "Larger text",
                                (s.text_size < 24.0)
                                    .then_some(Message::TextSize(s.text_size + 1.0)),
                            ),
                            c,
                        ),
                    ),
                    setting(
                        "Notifications",
                        switch(
                            "notify-finished",
                            if s.notify_finished {
                                "Stop telling me when an agent finishes or waits"
                            } else {
                                "Tell me when an agent finishes or waits"
                            },
                            s.notify_finished,
                            Some(Message::NotifyFinished(!s.notify_finished)),
                            c,
                        ),
                    ),
                    setting(
                        "Roomy rows",
                        switch(
                            "roomy-rows",
                            if s.roomy {
                                "Use compact rows"
                            } else {
                                "Use roomier rows"
                            },
                            s.roomy,
                            Some(Message::Roomy(!s.roomy)),
                            c,
                        ),
                    ),
                ]
                .into_iter()
                .chain(crate::status_item::offered().then(|| {
                    setting(
                        "Menu bar item",
                        switch(
                            "menu-bar-item",
                            if s.menu_bar_item {
                                "Remove the menu bar item"
                            } else {
                                "Show the menu bar item"
                            },
                            s.menu_bar_item,
                            Some(Message::MenuBarItem(!s.menu_bar_item)),
                            c,
                        ),
                    )
                }))
                .collect(),
                c,
            ),
            c,
        );
        let mut swatches = row![].spacing(14);
        for palette in crate::theme::PALETTES {
            swatches = swatches.push(self.palette_swatch(palette, c));
        }
        let terminal = form_section(
            "Terminal",
            rows_body(
                vec![
                    setting(
                        "Terminal text",
                        stepper(
                            (
                                "smaller-terminal",
                                "Smaller terminal text",
                                (s.terminal_size > 9.0)
                                    .then_some(Message::TerminalSize(s.terminal_size - 1.0)),
                            ),
                            format!("{:.0} pt", s.terminal_size),
                            (
                                "larger-terminal",
                                "Larger terminal text",
                                (s.terminal_size < 24.0)
                                    .then_some(Message::TerminalSize(s.terminal_size + 1.0)),
                            ),
                            c,
                        ),
                    ),
                    field_row("Terminal colours", swatches.wrap().vertical_spacing(12)),
                ],
                c,
            ),
            c,
        );
        let mut installation_rows = vec![
            setting(
                "Update checks",
                switch(
                    "automatic-update-checks",
                    if self.shell.catalog.updates.enabled {
                        "Daily update checks: on"
                    } else {
                        "Daily update checks: off"
                    },
                    self.shell.catalog.updates.enabled,
                    self.shell.save_enabled.then_some(Message::AutomaticUpdates(
                        !self.shell.catalog.updates.enabled,
                    )),
                    c,
                ),
            ),
            // The section is Installation; its row is what Manage opens.
            setting(
                "Versions",
                custom(
                    "installation",
                    "Manage installation and retained versions",
                    row![
                        text("Manage")
                            .size(13)
                            .line_height(iced::Pixels(crate::controls::LABEL_LINE))
                            .font(UI),
                        icon(Icon::ChevronRight, c.muted, 13.0)
                    ]
                    .spacing(4)
                    .align_y(Center),
                    Some(Message::Navigate(Screen::Desktop)),
                    false,
                    Kind::Secondary,
                    [7, 10],
                ),
            ),
        ];
        if self.desktop.update_check_error {
            installation_rows.push(
                container(super::view::alert_mark(
                    "update-check-failed",
                    "Couldn’t check for updates.",
                    c,
                ))
                .padding([10, 16])
                .into(),
            );
        }
        let installation = form_section("Installation", rows_body(installation_rows, c), c);
        let mut fonts = column![setting(
            "Overpass and Overpass Mono",
            ghost(
                "font-license",
                if self.shell.font_license {
                    "Hide licence"
                } else {
                    "Show licence"
                },
                Some(Message::ToggleFontLicense)
            ),
        )];
        if self.shell.font_license {
            fonts = fonts.push(
                container(
                    text(include_str!("../fonts/LICENSE-Overpass.txt"))
                        .size(13)
                        .wrapping(iced::widget::text::Wrapping::WordOrGlyph),
                )
                .padding(16),
            );
        }
        let dock_section = crate::agent_dock::offered().then(|| {
            let dock = &s.dock;
            let show_label = if cfg!(target_os = "macos") {
                "Show AgentDocker’s dock"
            } else {
                "Show the dock"
            };
            let mut rows = vec![setting(
                show_label,
                switch(
                    "dock-enabled",
                    if dock.enabled {
                        "Hide AgentDocker’s dock"
                    } else {
                        "Show AgentDocker’s dock"
                    },
                    dock.enabled,
                    Some(Message::DockEnabled(!dock.enabled)),
                    c,
                ),
            )];
            if dock.enabled {
                rows.extend([
                    setting(
                        "Which screen",
                        ghost(
                            "dock-screen",
                            self.dock_screen_label(),
                            Some(Message::DockScreen(self.next_dock_screen())),
                        ),
                    ),
                    setting(
                        "Hide in full screen",
                        switch(
                            "dock-hide-fullscreen",
                            if dock.hide_in_fullscreen {
                                "Show the dock in full-screen apps"
                            } else {
                                "Hide the dock in full-screen apps"
                            },
                            dock.hide_in_fullscreen,
                            Some(Message::DockHideInFullscreen(!dock.hide_in_fullscreen)),
                            c,
                        ),
                    ),
                    setting(
                        "Step back when nothing needs you",
                        switch(
                            "dock-step-back",
                            if dock.step_back_at_rest {
                                "Keep the dock expanded at rest"
                            } else {
                                "Step back to a small pill at rest"
                            },
                            dock.step_back_at_rest,
                            Some(Message::DockStepBack(!dock.step_back_at_rest)),
                            c,
                        ),
                    ),
                    setting(
                        "Questions",
                        switch(
                            "dock-auto-questions",
                            if dock.auto_open_questions {
                                "Stop opening the dock for questions"
                            } else {
                                "Open the dock for questions"
                            },
                            dock.auto_open_questions,
                            Some(Message::DockAutoOpenQuestions(!dock.auto_open_questions)),
                            c,
                        ),
                    ),
                    setting(
                        "Prompts in a terminal",
                        switch(
                            "dock-auto-prompts",
                            if dock.auto_open_prompts {
                                "Stop opening the dock for prompts in a terminal"
                            } else {
                                "Open the dock for prompts in a terminal"
                            },
                            dock.auto_open_prompts,
                            Some(Message::DockAutoOpenPrompts(!dock.auto_open_prompts)),
                            c,
                        ),
                    ),
                    setting(
                        "Messages held",
                        switch(
                            "dock-auto-held-messages",
                            if dock.auto_open_held_messages {
                                "Stop opening the dock for held messages"
                            } else {
                                "Open the dock for held messages"
                            },
                            dock.auto_open_held_messages,
                            Some(Message::DockAutoOpenHeldMessages(
                                !dock.auto_open_held_messages,
                            )),
                            c,
                        ),
                    ),
                ]);
            }
            form_section(
                if cfg!(target_os = "macos") {
                    "AgentDocker’s dock"
                } else {
                    "Dock"
                },
                rows_body(rows, c),
                c,
            )
        });
        let mut sections: Vec<Element<'_, Message>> = vec![appearance];
        if let Some(section) = dock_section {
            sections.push(section);
        }
        sections.extend([terminal, installation, form_section("Fonts", fonts, c)]);
        column(sections).spacing(20).into()
    }

    /// A terminal palette as a swatch: a small preview drawn in its own
    /// ground, prompt and colours, ringed in the accent when chosen.
    fn palette_swatch(
        &self,
        palette: &'static crate::theme::Palette,
        c: Colors,
    ) -> Element<'_, Message> {
        let selected = self.settings.palette == palette.name;
        let ground: iced::Color = palette.ground.into();
        let ink: iced::Color = palette.text.into();
        let chip = |rgb: crate::color::Rgb| {
            let fill: iced::Color = rgb.into();
            container(Space::new().width(6).height(6)).style(move |_| c.dot(fill))
        };
        let preview = container(
            column![
                row![
                    text("$")
                        .size(10)
                        .font(style::MONO)
                        .color(prompt_ink(palette)),
                    container(Space::new().width(18).height(3))
                        .style(move |_| fill_style(alpha(ink, 0.85), 1.5))
                ]
                .spacing(4)
                .align_y(Center),
                row![
                    chip(palette.ansi[1]),
                    chip(palette.ansi[2]),
                    chip(palette.ansi[3]),
                    chip(palette.ansi[4]),
                    chip(palette.ansi[5])
                ]
                .spacing(3)
            ]
            .spacing(6),
        )
        .padding([7, 8])
        .width(64)
        .height(40)
        .style(move |_| container::Style {
            background: Some(ground.into()),
            border: Border {
                color: alpha(c.text, if c.dark { 0.14 } else { 0.10 }),
                width: 1.0,
                radius: RADIUS_SM.into(),
            },
            ..Default::default()
        });
        let ring = bare(
            format!("palette-{}", palette.name),
            palette.name,
            preview,
            Some(Message::Palette(palette.name.into())),
            2,
            iced::Size::new(Length::Shrink, Length::Shrink),
            move |_, status| ButtonStyle {
                background: None,
                text_color: c.text,
                border: Border {
                    color: if selected {
                        c.accent
                    } else if matches!(status, ButtonStatus::Hovered | ButtonStatus::Pressed) {
                        c.line_strong
                    } else {
                        iced::Color::TRANSPARENT
                    },
                    width: 2.0,
                    radius: (RADIUS_SM + 4.0).into(),
                },
                shadow: Default::default(),
                snap: true,
            },
        );
        column![
            ring,
            text(palette.name)
                .size(12)
                .font(if selected { style::HEADING } else { UI })
                .color(if selected { c.text } else { c.muted })
        ]
        .spacing(6)
        .align_x(Center)
        .into()
    }

    /// An agent's terminal in its frame: who and where over the live grid,
    /// with the state in a word and Detach at the right.
    pub(super) fn terminal_view(&self, c: Colors) -> Element<'_, Message> {
        let Some(terminal) = &self.terminal else {
            return empty(None, c);
        };
        let ended = matches!(terminal.status(), Status::Ended(_));
        let scrolled = terminal.scrolled_back();
        let (tone, word) = if ended {
            (Tone::Neutral, "Ended")
        } else if scrolled {
            (Tone::Attention, "Scrolled back")
        } else {
            (Tone::Positive, "Live")
        };
        let workdir = self
            .agents
            .iter()
            .find(|agent| agent.id.as_str() == terminal.agent)
            .and_then(|agent| agent.spec.workdir.as_deref())
            .map(tilde);
        let mut who = column![text(self.name_of(&terminal.agent)).size(14).font(UI)]
            .spacing(1)
            .width(Fill);
        if let Some(workdir) = workdir {
            // One line, cut at the edge rather than pushed under the
            // controls when the folder is deep.
            who = who.push(
                container(
                    text(workdir)
                        .size(11)
                        .font(style::MONO)
                        .color(c.faint)
                        .wrapping(iced::widget::text::Wrapping::None),
                )
                .width(Fill)
                .clip(true),
            );
        }
        let mut controls = row![chip("terminal-state", None, word, tone, c)]
            .spacing(10)
            .align_y(Center);
        if scrolled {
            controls = controls.push(custom(
                "terminal-live",
                "Return to live output",
                text("Return to live output").size(12).font(UI),
                Some(Message::TerminalScroll(-2000)),
                false,
                Kind::Ghost,
                [4, 8],
            ));
        }
        controls = controls.push(custom(
            "detach-terminal",
            "Detach",
            text("Detach").size(12).font(UI),
            Some(Message::Detach),
            false,
            Kind::Secondary,
            [4, 10],
        ));
        let mut pane =
            column![container(row![who, controls].spacing(10).align_y(Center)).padding([10, 14])]
                .width(Fill);
        if let Status::Ended(reason) = terminal.status() {
            pane = pane.push(
                container(text(reason).size(13).color(c.amber))
                    .padding(padding(0.0, 14.0, 10.0, 32.0)),
            );
        }
        if let Some(reason) = terminal.input_notice {
            pane = pane.push(
                container(
                    row![
                        text(reason).size(13).color(c.amber).width(Fill),
                        ghost(
                            "dismiss-terminal-input",
                            "Dismiss",
                            Some(Message::TerminalDismiss),
                        )
                    ]
                    .spacing(8)
                    .align_y(Center),
                )
                .padding(padding(0.0, 14.0, 8.0, 32.0)),
            );
        }
        let palette = self.settings.palette();
        let ground: iced::Color = palette.ground.into();
        pane = pane.push(rule(c)).push(
            container(crate::terminal::Display {
                terminal,
                palette,
                size: self.settings.terminal_size,
                height: (self.shell.height / self.scale_factor() - 336.0).max(240.0),
            })
            .padding(12)
            .width(Fill)
            .style(move |_| fill_style(ground, iced::border::bottom(RADIUS_LG - 1.0))),
        );
        // The keys out of the terminal (F6, ⌃]) are in the terminal's
        // spoken name and in Settings, not under it.
        frame(pane, c)
    }

    /// AgentDocker commands as a command panel: the prompt and the input
    /// over what the commands said, in the terminal palette.
    pub(super) fn console_view(&self, c: Colors) -> Element<'_, Message> {
        let palette = self.settings.palette();
        let ground: iced::Color = palette.ground.into();
        let ink: iced::Color = palette.text.into();
        let quiet = mix(ink, ground, 0.25);
        let prompt = prompt_ink(palette);
        let size = self.settings.terminal_size;
        // A running command is named beside the button that runs another.
        let mut line = row![
            text("$").size(15).font(style::MONO_BOLD).color(c.text),
            input(
                "console-command",
                "Command",
                &self.console_input,
                Message::ConsoleInput
            ),
            ghost(
                "previous-command",
                "Previous",
                (!self.console_history.is_empty()).then_some(Message::Recall(true)),
            ),
            ghost(
                "next-command",
                "Next",
                (!self.console_history.is_empty()).then_some(Message::Recall(false)),
            ),
        ]
        .spacing(8)
        .align_y(Center);
        if self.console_running > 0 {
            line = line.push(status_word("Running", c.accent, c));
        }
        line = line.push(primary(
            "run-command",
            if self.console_running > 0 {
                "Run another command"
            } else {
                "Run command"
            },
            (!self.console_input.trim().is_empty()).then_some(Message::RunConsole),
        ));
        let entry = container(line).padding([10, 12]);
        // The entry alone until a command has said something: the output
        // takes its place under it then.
        let mut panel = column![entry].width(Fill);
        if !self.console_output.is_empty() {
            // Each command line is the prompt in the palette's yellow and
            // the command in its ink; what the command said follows in a
            // quieter ink. Text widgets, not rich text: the output is what
            // assistive technology and the workflow driver read.
            let mut lines = column![].spacing(2);
            let mut block = String::new();
            let mut first = true;
            fn flush<'a>(
                lines: iced::widget::Column<'a, Message>,
                block: &mut String,
                size: f32,
                ink: iced::Color,
            ) -> iced::widget::Column<'a, Message> {
                if block.is_empty() {
                    return lines;
                }
                let words = std::mem::take(block);
                lines.push(
                    text(words.trim_end_matches('\n').to_owned())
                        .size(size)
                        .font(style::MONO)
                        .color(ink)
                        .wrapping(iced::widget::text::Wrapping::None),
                )
            }
            for line in self.console_output.split_inclusive('\n') {
                if let Some(command) = line.strip_prefix("$ ") {
                    lines = flush(lines, &mut block, size, quiet);
                    if !first {
                        lines = lines.push(Space::new().height(6));
                    }
                    lines = lines.push(
                        row![
                            text("$").size(size).font(style::MONO).color(prompt),
                            text(command.trim_end_matches('\n').to_owned())
                                .size(size)
                                .font(style::MONO)
                                .color(ink)
                                .wrapping(iced::widget::text::Wrapping::None)
                        ]
                        .spacing(8),
                    );
                } else {
                    block.push_str(line);
                }
                first = false;
            }
            lines = flush(lines, &mut block, size, quiet);
            panel = panel.push(rule(c)).push(
                container(
                    scrollable(container(lines).padding(padding(12.0, 14.0, 14.0, 14.0)))
                        .direction(iced::widget::scrollable::Direction::Horizontal(
                            iced::widget::scrollable::Scrollbar::new()
                                .width(6)
                                .scroller_width(6)
                                .margin(3),
                        ))
                        .width(Fill)
                        .style(move |theme, status| {
                            // The scrollbar belongs to the terminal ground:
                            // no rail, a thumb in the palette's own ink.
                            let mut style = iced::widget::scrollable::default(theme, status);
                            let dragging = matches!(
                                status,
                                iced::widget::scrollable::Status::Hovered {
                                    is_horizontal_scrollbar_hovered: true,
                                    ..
                                } | iced::widget::scrollable::Status::Dragged {
                                    is_horizontal_scrollbar_dragged: true,
                                    ..
                                }
                            );
                            style.horizontal_rail.background = None;
                            style.horizontal_rail.scroller.background =
                                alpha(ink, if dragging { 0.45 } else { 0.25 }).into();
                            style
                        }),
                )
                .width(Fill)
                .style(move |_| fill_style(ground, iced::border::bottom(RADIUS_LG - 1.0))),
            );
        }
        frame(panel, c)
    }

    /// Installation: whether there is an update, the versions here, what
    /// can be installed from a package, and the plan under review.
    pub(super) fn installation_view(&self, c: Colors) -> Element<'_, Message> {
        let p = &self.desktop;
        let mut screen = column![self.update_banner(c)].spacing(16);
        if p.busy {
            screen = screen.push(super::view::said(
                "installation-busy",
                "Verifying installation…",
                icon(Icon::Ring, c.accent, 14.0),
            ));
        }
        if let Some(error) = &p.error {
            screen = screen.push(super::view::error_line("installation-error", error, c));
        }
        if let Some(report) = p
            .report
            .as_ref()
            .filter(|r| r.get("installation").is_none())
        {
            screen = screen.push(self.plan_card(report, c));
        }
        screen = screen.push(self.versions_card(c));
        let narrow = self.narrow();
        let source_input = input(
            "desktop-source",
            "Package",
            &p.source,
            Message::DesktopSource,
        );
        let use_current = action(
            "desktop-use-current",
            "Use this application",
            (!p.busy).then_some(Message::DesktopUseCurrent),
            false,
        );
        let source: Element<'_, Message> = if narrow {
            column![source_input, use_current].spacing(8).into()
        } else {
            row![source_input, use_current]
                .spacing(8)
                .align_y(Center)
                .into()
        };
        let mut rows = vec![
            field_row("Package", source),
            field_row(
                "Prefix",
                input(
                    "desktop-prefix",
                    "Prefix",
                    &p.prefix,
                    Message::DesktopPrefix,
                ),
            ),
        ];
        if cfg!(target_os = "macos") {
            rows.push(setting(
                "Preview builds",
                switch(
                    "desktop-local",
                    if p.local_preview {
                        "Preview builds allowed"
                    } else {
                        "Allow preview builds"
                    },
                    p.local_preview,
                    (!p.busy).then_some(Message::DesktopLocal(!p.local_preview)),
                    c,
                ),
            ));
        }
        rows.push(
            container(
                row![
                    Space::new().width(Fill),
                    action(
                        "desktop-install",
                        "Preview installation",
                        p.preview("install")
                            .map(|_| Message::DesktopPreview("install".into())),
                        false,
                    )
                ]
                .align_y(Center),
            )
            .padding([10, 16])
            .into(),
        );
        screen = screen.push(section(
            "Install from a package",
            None,
            rows_body(rows, c),
            c,
        ));
        screen.into()
    }

    /// One row says whether there is an update: a disc, the headline, one
    /// sentence, and at most one filled action.
    fn update_banner(&self, c: Colors) -> Element<'_, Message> {
        let p = &self.desktop;
        let update = p
            .update
            .as_ref()
            .or_else(|| p.report.as_ref().and_then(|r| r.get("update")));
        let available = p.update_available();
        let later = available.is_some() && p.later.as_deref() == available;
        let consent = p.preview_consent_needed();
        let apply_pending = p.report.as_ref().is_some_and(|r| r["preview"] == true);
        let installed = update.and_then(|u| {
            u["installed_version"]
                .as_str()
                .or(u["running_version"].as_str())
        });
        let check = |filled: bool| -> Element<'_, Message> {
            let message = p
                .preview("update-check")
                .map(|_| Message::DesktopPreview("update-check".into()));
            if filled {
                primary("desktop-update-check", "Check for updates", message)
            } else {
                action("desktop-update-check", "Check for updates", message, false)
            }
        };
        let (glyph, tone, state_tone, headline, sentence, mut actions) = match available {
            Some(version) => {
                let download = p
                    .preview("update")
                    .map(|_| Message::DesktopPreview("update".into()));
                let label = format!("Download and preview {version}");
                let mut actions = row![].spacing(6).align_y(Center);
                if later || apply_pending {
                    actions = actions.push(check(false)).push(action(
                        "desktop-update",
                        label,
                        download,
                        false,
                    ));
                } else {
                    actions = actions
                        .push(ghost("update-later", "Later", Some(Message::UpdateLater)))
                        .push(primary("desktop-update", label, download));
                }
                (
                    Icon::Download,
                    c.accent,
                    Some(Tone::Info),
                    format!("Update available — {version}"),
                    if consent {
                        format!(
                            "{version} is a preview build. Allow preview builds below to download it."
                        )
                    } else if later {
                        "Put off for now. Download and preview it when you are ready.".to_owned()
                    } else {
                        "Downloads and checks it, then shows what would change. Nothing is installed until you apply it.".to_owned()
                    },
                    actions,
                )
            }
            None => {
                let filled = !apply_pending && update.is_none();
                let actions = row![check(filled)].align_y(Center);
                match update {
                    // Nothing on either channel yet: an answer, not a failure.
                    Some(u) if crate::desktop::unpublished(u) => (
                        Icon::Check,
                        c.faint,
                        Some(Tone::Neutral),
                        "No update published yet".to_owned(),
                        match installed {
                            Some(version) => format!(
                                "Nothing newer than {version} has been published. Check again later."
                            ),
                            None => "Nothing newer has been published for this installation. Check again later.".to_owned(),
                        },
                        actions,
                    ),
                    Some(u) => (
                        Icon::Check,
                        c.green,
                        Some(Tone::Positive),
                        "You have the newest release".to_owned(),
                        match installed {
                            Some(version) => {
                                format!("{version} on the {} channel.", field(u, "channel"))
                            }
                            None => format!("On the {} channel.", field(u, "channel")),
                        },
                        actions,
                    ),
                    None => (
                        Icon::Download,
                        c.muted,
                        None,
                        "Updates".to_owned(),
                        "Checks the published release feed. A check downloads nothing.".to_owned(),
                        actions,
                    ),
                }
            }
        };
        if p.checking_updates {
            actions = actions.push(chip(
                "update-checking",
                Some(Icon::Ring),
                "Checking…",
                Tone::Info,
                c,
            ));
        }
        // The disc is the state's icon; the version and the state's chip
        // beside it say it, what to do about it the chip's detail.
        let (word, version_line) = match headline.split_once(" — ") {
            Some((word, version)) => (word.to_owned(), version.to_owned()),
            None => (
                headline.clone(),
                installed.map(|v| v.to_string()).unwrap_or_default(),
            ),
        };
        let disc: Element<'_, Message> = container(icon(glyph, tone, 18.0))
            .center(36)
            .style(move |_| c.dot(alpha(tone, if c.dark { 0.16 } else { 0.12 })))
            .into();
        let mut words = row![text(version_line).size(14).font(UI)]
            .spacing(8)
            .align_y(Center)
            .width(Fill);
        // Nothing checked yet: no state, and what a check does is the
        // disc's tooltip.
        let disc = match state_tone {
            Some(state) => {
                words = words.push(
                    Chip::new("update-state", None, word, state)
                        .detail(sentence)
                        .view(c),
                );
                disc
            }
            None => super::view::tip(disc, sentence, c),
        };
        if p.update_check_error {
            words = words.push(
                Chip::new(
                    "update-feed-unreachable",
                    Some(Icon::Alert),
                    "Couldn’t reach the release feed",
                    Tone::Attention,
                )
                .detail("Try again.")
                .view(c),
            );
        }
        if update.is_some_and(|u| u["state_schema_change"] == true) {
            words = words.push(super::view::alert_mark(
                "update-schema-change",
                "This release changes the daemon's state schema: after installing, rollback needs a matching state backup.",
                c,
            ));
        }
        let content: Element<'_, Message> = if self.narrow() {
            column![
                row![disc, words].spacing(12).align_y(Center),
                row![Space::new().width(Fill), actions.wrap()]
            ]
            .spacing(12)
            .into()
        } else {
            row![disc, words, actions]
                .spacing(14)
                .align_y(Center)
                .into()
        };
        container(content)
            .padding([14, 16])
            .width(Fill)
            .style(move |_| c.card_style())
            .into()
    }

    /// The releases this installation knows of: one available from the
    /// feed, the current one and the one a rollback returns to.
    fn versions_card(&self, c: Colors) -> Element<'_, Message> {
        let p = &self.desktop;
        let update = p
            .update
            .as_ref()
            .or_else(|| p.report.as_ref().and_then(|r| r.get("update")));
        let status = p.report.as_ref().and_then(|r| r.get("installation"));
        let version_row = |version: String,
                           meta: Option<String>,
                           word: &'static str,
                           tone: iced::Color|
         -> Element<'_, Message> {
            let mut words = column![mono(version, 13, c.text)].spacing(2).width(Fill);
            if let Some(meta) = meta {
                words = words.push(mono(meta, 11, c.faint));
            }
            container(
                row![words, status_word(word, tone, c)]
                    .spacing(12)
                    .align_y(Center),
            )
            .padding([10, 16])
            .width(Fill)
            .into()
        };
        let mut rows = Vec::new();
        if let Some(version) = p.update_available() {
            rows.push(version_row(
                version.to_owned(),
                update.map(|u| format!("{} channel", field(u, "channel"))),
                "Available",
                c.accent,
            ));
        }
        match status {
            Some(installation) if installation.is_null() => rows.push(
                container(chip(
                    "installation-none",
                    None,
                    "No managed installation at this prefix",
                    Tone::Neutral,
                    c,
                ))
                .padding([10, 16])
                .into(),
            ),
            Some(installation) => {
                for (key, word, tone) in [
                    ("current", "Current", c.green),
                    ("previous", "Previous", c.faint),
                ] {
                    if !installation[key].is_null() {
                        rows.push(version_row(
                            field(&installation[key], "version"),
                            Some(format!(
                                "source {}",
                                field(&installation[key], "source_commit")
                            )),
                            word,
                            tone,
                        ));
                    }
                }
            }
            None => {
                if let Some(version) = update.and_then(|u| {
                    u["installed_version"]
                        .as_str()
                        .or(u["running_version"].as_str())
                }) {
                    rows.push(version_row(version.to_owned(), None, "Current", c.green))
                }
            }
        }
        let mut maintenance = row![].spacing(4).align_y(Center);
        for (operation, label) in [
            ("rollback", "Preview rollback"),
            ("prune", "Preview cleanup"),
            ("uninstall", "Preview removal"),
        ] {
            maintenance = maintenance.push(ghost(
                format!("desktop-{operation}"),
                label,
                p.preview(operation)
                    .map(|_| Message::DesktopPreview(operation.into())),
            ));
        }
        rows.push(container(maintenance.wrap()).padding([6, 10]).into());
        section(
            "Versions",
            Some(action(
                "desktop-status",
                "Show installed versions",
                p.preview("status")
                    .map(|_| Message::DesktopPreview("status".into())),
                false,
            )),
            rows_body(rows, c),
            c,
        )
    }

    /// The plan an install, update, rollback or cleanup preview made: the
    /// stages it goes through, the facts it pins, and Apply.
    fn plan_card<'a>(&'a self, report: &'a serde_json::Value, c: Colors) -> Element<'a, Message> {
        let p = &self.desktop;
        let preview = report["preview"] == true;
        let mut body = column![].spacing(14).width(Fill);
        if let Some(maintenance) = report.get("maintenance") {
            let mut facts: Vec<(String, Element<'a, Message>)> = Vec::new();
            for path in maintenance["remove"].as_array().into_iter().flatten() {
                facts.push((
                    "Remove".into(),
                    mono(path.as_str().unwrap_or("unknown"), 12, c.text).into(),
                ));
            }
            // What the plan sweeps is removed by Apply like the rest, so
            // it is shown like the rest: a plan that only sweeps is not
            // "nothing to remove".
            for leftover in maintenance["sweep"].as_array().into_iter().flatten() {
                facts.push((
                    "Remove".into(),
                    column![
                        mono(field(leftover, "path"), 12, c.text),
                        small(leftover_said(&field(leftover, "kind")).to_owned(), c)
                    ]
                    .spacing(2)
                    .into(),
                ));
            }
            let kept = ["retained", "unswept"]
                .into_iter()
                .flat_map(|key| maintenance[key].as_array().into_iter().flatten());
            for entry in kept {
                facts.push((
                    "Keep".into(),
                    column![
                        mono(field(entry, "path"), 12, c.text),
                        small(field(entry, "reason"), c)
                    ]
                    .spacing(2)
                    .into(),
                ));
            }
            if facts.is_empty() {
                body = body.push(super::view::said(
                    "nothing-to-remove",
                    "Nothing to remove.",
                    icon(Icon::Check, c.faint, 14.0),
                ));
            } else {
                body = body.push(kv_list(facts, c));
            }
        } else {
            // The stages an installation goes through, from what the
            // report proves: a download and a verified package are done
            // by the time there is a preview; Apply installs; the switch
            // to the new release is the daemon's to report.
            let downloaded = report["update"]["downloaded"].is_string();
            let (switched, switch_said) = switch_stage(report);
            let candidate = &report["candidate"];
            let mut stages: Vec<(Step, &str, Option<String>)> = Vec::new();
            if downloaded {
                stages.push((Step::Done, "Download", None));
            }
            stages.push((
                Step::Done,
                "Verify the package",
                candidate["version"].as_str().map(str::to_owned),
            ));
            stages.push((
                if preview { Step::Next } else { Step::Done },
                if preview {
                    "Install when you apply"
                } else {
                    "Installed"
                },
                None,
            ));
            stages.push((switched, "Switch over", switch_said.map(str::to_owned)));
            body = body.push(stage_list(stages, c));
            let mut facts: Vec<(String, Element<'a, Message>)> = vec![(
                "Release".into(),
                column![
                    mono(field(candidate, "version"), 13, c.text),
                    mono(
                        format!("source {}", field(candidate, "source_commit")),
                        11,
                        c.faint
                    )
                ]
                .spacing(2)
                .into(),
            )];
            for (key, label) in [
                ("source", "Package"),
                ("application", "Application"),
                ("bin", "Commands"),
                ("versions", "Versions"),
            ] {
                if let Some(path) = report[key].as_str() {
                    facts.push((
                        label.into(),
                        mono(tilde(std::path::Path::new(path)), 12, c.text).into(),
                    ));
                }
            }
            // What the daemon did, once it has been asked; before that,
            // what the update says it will be asked.
            if let Some(summary) = report["daemon"]["summary"].as_str() {
                facts.push(("Daemon".into(), text(summary.to_owned()).size(13).into()));
            } else if let Some(daemon) = report["update"]["daemon"].as_str() {
                facts.push(("Daemon".into(), text(daemon.to_owned()).size(13).into()));
            }
            body = body.push(kv_list(facts, c));
        }
        if let Some(cleanup) = report.get("extraction_cleanup") {
            body = body.push(note(
                format!(
                    "The operation completed, but temporary update files could not be removed: {} ({})",
                    field(cleanup, "path"),
                    field(cleanup, "error")
                ),
                c,
            ));
        }
        let mut card = column![container(body).padding([14, 16])].width(Fill);
        if preview {
            card = card.push(rule(c)).push(
                container(
                    row![
                        Space::new().width(Fill),
                        primary(
                            "desktop-apply",
                            "Apply",
                            p.apply().map(|_| Message::DesktopApply),
                        )
                    ]
                    .spacing(12)
                    .align_y(Center),
                )
                .padding([9, 12])
                .width(Fill)
                .style(move |_| {
                    fill_style(
                        mix(c.card, c.raised, 0.5),
                        iced::border::bottom(RADIUS_LG - 1.0),
                    )
                }),
            );
        }
        frame(card, c)
    }
}

/// One file of a setup plan as a diff: its path and how many entries it
/// gains (or, undone, loses), then each entry as a tinted line with a
/// bar and a sign at its left edge.
fn diff_block<'a>(
    path: String,
    lines: Vec<String>,
    undone: bool,
    c: Colors,
) -> Element<'a, Message> {
    let (sign, tone) = if undone {
        ("−", c.red)
    } else {
        ("+", c.green)
    };
    let count = format!("{sign}{}", lines.len());
    let header = container(
        row![
            icon(Icon::File, c.faint, 13.0),
            mono(path, 12, c.text).width(Fill),
            text(count).size(12).font(style::MONO_BOLD).color(tone)
        ]
        .spacing(8)
        .align_y(Center),
    )
    .padding([7, 10])
    .width(Fill)
    .style(move |_| {
        fill_style(
            mix(c.card, c.raised, 0.55),
            iced::border::top(RADIUS_MD - 1.0),
        )
    });
    let mut block = column![header, rule(c)].width(Fill);
    let count = lines.len();
    for (index, line) in lines.into_iter().enumerate() {
        let last = index + 1 == count;
        let wash = mix(c.card, tone, if c.dark { 0.12 } else { 0.08 });
        let bar = alpha(tone, 0.75);
        // The bar is the outer fill showing through the inner's left
        // padding, so it is always exactly as tall as the line.
        block = block.push(
            container(
                container(
                    row![
                        text(sign)
                            .size(12)
                            .font(style::MONO)
                            .color(tone)
                            .width(Length::Fixed(14.0)),
                        mono(line, 12, c.text).width(Fill)
                    ]
                    .spacing(6),
                )
                .padding([4, 10])
                .width(Fill)
                .style(move |_| {
                    fill_style(
                        wash,
                        if last {
                            iced::border::bottom_right(RADIUS_MD - 1.0)
                        } else {
                            0.0.into()
                        },
                    )
                }),
            )
            .padding(padding(0.0, 0.0, 0.0, 3.0))
            .width(Fill)
            .style(move |_| {
                fill_style(
                    mix(c.card, bar, bar.a),
                    if last {
                        iced::border::bottom(RADIUS_MD - 1.0)
                    } else {
                        0.0.into()
                    },
                )
            }),
        );
    }
    container(block)
        .padding(1)
        .width(Fill)
        .style(move |_| container::Style {
            background: Some(c.card.into()),
            border: Border {
                color: c.line,
                width: 1.0,
                radius: RADIUS_MD.into(),
            },
            ..Default::default()
        })
        .into()
}

/// Stages along a rail: a node per stage, tinted by its state, joined by
/// a two-point line, with the stage's words and a quiet fact beside it.
fn stage_list<'a>(stages: Vec<(Step, &str, Option<String>)>, c: Colors) -> Element<'a, Message> {
    let count = stages.len();
    let mut list = column![].width(Fill);
    for (index, (step, label, meta)) in stages.into_iter().enumerate() {
        let tone = match step {
            Step::Done => c.green,
            Step::Next => c.accent,
            Step::Waiting => c.faint,
            Step::Unsure => c.amber,
        };
        let glyph: Element<'a, Message> = match step {
            Step::Done => icon(Icon::Check, tone, 11.0),
            Step::Next => dot(tone, 6.0, c),
            Step::Waiting => Space::new().width(0).height(0).into(),
            Step::Unsure => icon(Icon::Alert, tone, 11.0),
        };
        let node = container(glyph)
            .center(20)
            .style(move |_| container::Style {
                background: Some(
                    if step == Step::Waiting {
                        c.card
                    } else {
                        mix(c.card, tone, if c.dark { 0.20 } else { 0.14 })
                    }
                    .into(),
                ),
                border: Border {
                    color: if step == Step::Waiting {
                        c.line_strong
                    } else {
                        alpha(tone, 0.8)
                    },
                    width: 1.0,
                    radius: 10.0.into(),
                },
                ..Default::default()
            });
        let mut marks = column![node].align_x(Center).width(20);
        if index + 1 < count {
            let joined = if step == Step::Done {
                alpha(c.green, 0.5)
            } else {
                c.line
            };
            marks = marks.push(
                container(Space::new().width(2).height(10)).style(move |_| fill_style(joined, 1.0)),
            );
        }
        let mut words = row![
            text(label.to_owned())
                .size(13)
                .font(if step == Step::Next {
                    style::HEADING
                } else {
                    UI
                })
                .color(match step {
                    Step::Done => c.muted,
                    Step::Next | Step::Unsure => c.text,
                    Step::Waiting => c.faint,
                })
                .width(Fill)
        ]
        .spacing(10)
        .align_y(Center);
        if let Some(meta) = meta {
            words = words.push(mono(meta, 11, c.faint));
        }
        list = list
            .push(row![marks, container(words).height(20).center_y(20).width(Fill)].spacing(12));
    }
    list.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The last stage of an installation, for each thing the report can
    /// say of the handover. Only a service that reloaded and answers is
    /// done. One that accepted the reload and has not answered since was
    /// shown as done, since its report says `reloaded: true` like the
    /// other; it and a lost answer are now their own state, to look at.
    #[test]
    fn the_switch_over_stage_is_done_only_for_a_service_that_reloaded_and_answers() {
        use crate::desktop::Serving;
        use agentdocker_core::desktop_report::Handover::*;
        // A preview has not asked the service yet, whatever it carries.
        for handover in [None, Some(Reloaded), Some(ReloadedSilent), Some(Unchanged)] {
            assert_eq!(
                switch_over(true, handover, true, Serving::This),
                (Step::Waiting, Some("next launch"))
            );
        }
        let after = |handover| switch_over(false, Some(handover), true, Serving::Nobody);
        assert_eq!(after(Reloaded), (Step::Done, None));
        assert_eq!(after(ReloadedSilent).0, Step::Unsure);
        assert_eq!(after(Unknown).0, Step::Unsure);
        assert_eq!(after(Refused).0, Step::Next);
        assert_eq!(after(NoDaemon), (Step::Next, Some("next launch")));
        // Each of them but a plain reload says what it is.
        for handover in [NoDaemon, Unchanged, ReloadedSilent, Refused, Unknown] {
            assert!(after(handover).1.is_some(), "{handover}");
        }
        // An unchanged activation asked the service nothing: it is done
        // only when the service answering is this release's own, and a
        // service whose release is not known is none of the other three.
        let unchanged = |serving| switch_over(false, Some(Unchanged), false, serving);
        assert_eq!(unchanged(Serving::This).0, Step::Done);
        assert_eq!(unchanged(Serving::Another).0, Step::Next);
        assert_eq!(
            unchanged(Serving::Nobody),
            (Step::Next, Some("next launch"))
        );
        let unknown = unchanged(Serving::Unknown);
        assert_eq!(unknown.0, Step::Unsure);
        assert!(unknown.1.unwrap().contains("agentdocker daemon status"));
        // The word is read, not the key beside it: `reloaded` is true in
        // the rows above, and only one of them is done for it.
        // A report with no word is read by that key, as it was.
        assert_eq!(
            switch_over(false, None, true, Serving::Nobody),
            (Step::Done, None)
        );
        assert_eq!(
            switch_over(false, None, false, Serving::This),
            (Step::Next, Some("next launch"))
        );
    }

    /// The sequence that was shown as a finished switch and was not.
    /// Daemon A serves. Release B is installed and A refuses to reload,
    /// so A keeps serving. B is then installed again: it is already
    /// active, no reload is asked, and the report says `unchanged`, with
    /// A still the daemon it saw. The stage is not done: the restart
    /// that the refusal left outstanding is still outstanding. Nor is it
    /// done when no daemon answers, or when one answers without saying
    /// what it runs, which is neither. It is done when the daemon
    /// answering is B's own. The reports are the ones `perform` builds,
    /// with the store and the release it names.
    #[test]
    fn an_unchanged_activation_is_not_a_finished_switch_while_another_release_serves() {
        // A prefix that is itself under `versions/<B>`: the store is the
        // one the report names, wherever else that name appears.
        let store = "/tmp/versions/bbbb/.local/share/agentdocker/desktop/versions";
        let daemon_of = |release: &str| {
            json!({"version": "1", "pid": 7,
                "executable": format!("{store}/{release}/agentdocker-desktop/bin/agentd")})
        };
        // The first install of B: refused, A keeps serving.
        let refused = json!({"preview": false, "versions": store, "candidate": {"id": "bbbb"},
            "daemon": {
                "answered": true, "reloaded": false, "serving": daemon_of("aaaa"),
                "refusal": {"code": "unavailable", "message": "reload is off"},
                "summary": "not reloaded", "outcome": "refused"}});
        assert_eq!(switch_stage(&refused).0, Step::Next);
        // B again, as `perform` reports an activation that changed nothing.
        let again = |serving: serde_json::Value| {
            json!({"preview": false, "versions": store, "candidate": {"id": "bbbb"},
                "daemon": {
                    "answered": !serving.is_null(), "reloaded": false, "serving": serving,
                    "summary": "unchanged: this release was already active",
                    "outcome": "unchanged"}})
        };
        assert_eq!(
            switch_stage(&again(daemon_of("aaaa"))),
            (
                Step::Next,
                Some("the service runs another release until it is restarted")
            ),
            "A still serves, under a prefix that names B"
        );
        assert_eq!(
            switch_stage(&again(serde_json::Value::Null)),
            (Step::Next, Some("next launch")),
            "no daemon answers"
        );
        // A daemon answers and does not say what it runs: not absent, not
        // another release's, not this one's.
        for unnamed in [
            json!({"version": "1", "pid": 7, "executable": null}),
            json!({"version": "1", "pid": 7}),
        ] {
            assert_eq!(switch_stage(&again(unnamed)).0, Step::Unsure);
        }
        assert_eq!(switch_stage(&again(daemon_of("bbbb"))).0, Step::Done);
        // And the preview of that second install has asked nothing yet.
        let mut preview = again(daemon_of("bbbb"));
        preview["preview"] = json!(true);
        assert_eq!(switch_stage(&preview).0, Step::Waiting);
    }

    #[test]
    fn a_tool_mark_reads_as_its_name() {
        assert_eq!(mark_letters("Claude Code"), "CC");
        assert_eq!(mark_letters("Claude Desktop"), "CD");
        assert_eq!(mark_letters("Codex"), "Co");
        assert_eq!(mark_letters("ChatGPT"), "Ch");
        assert_eq!(mark_letters("VS Code (editor)"), "VS");
        assert_eq!(mark_letters(""), "·");
    }

    #[test]
    fn later_puts_off_only_the_version_it_was_pressed_for() {
        let (tx, _commands) = crate::app::queue::channel();
        let (_sender, rx) = std::sync::mpsc::channel();
        let mut app = crate::app::App::bare(tx, rx);
        let _ = app.update(Message::UpdateLater);
        assert_eq!(app.desktop.later, None, "nothing to put off");
        app.desktop.update = Some(serde_json::json!({
            "update_available": true,
            "available": {"version": "0.3.0"}
        }));
        let _ = app.update(Message::UpdateLater);
        assert_eq!(app.desktop.later.as_deref(), Some("0.3.0"));
        // A newer release is a new question: it is not put off.
        app.desktop.update = Some(serde_json::json!({
            "update_available": true,
            "available": {"version": "0.3.1"}
        }));
        assert_ne!(app.desktop.later.as_deref(), app.desktop.update_available());
    }

    /// A tool's word sums up its sessions' readiness decisions: a held
    /// delivery — paused, or a provider block, which pauses it — and a
    /// receiver gone quiet say so; a ready one says it receives.
    /// Docker Agent, set up one agent file at a time, is not a tool with
    /// no integration: its row says where its setup goes.
    #[test]
    fn a_tool_set_up_per_agent_file_says_so() {
        let (tx, _commands) = crate::app::queue::channel();
        let (_sender, rx) = std::sync::mpsc::channel();
        let app = crate::app::App::bare(tx, rx);
        let (support_tier, missing_capabilities) =
            agentdocker_core::runtime::support_of("docker-agent");
        let runtime = RuntimeInfo {
            name: "docker-agent".into(),
            vendor: "fixture".into(),
            label: "Docker Agent".into(),
            cli: Some("/fixture/docker-agent".into()),
            version: None,
            apps: vec![],
            extensions: vec![],
            incomplete: vec![],
            config_dir: None,
            mcp: Wiring::Unsupported,
            hooks: Wiring::Unsupported,
            hooks_missing: vec![],
            shell: Wiring::Unsupported,
            running: 0,
            support_tier,
            missing_capabilities,
            unfinished_setup: None,
        };
        let chip = app.tool_state(&runtime).chip;
        assert_eq!(
            (chip.words, chip.detail),
            (
                "Set up per agent file".to_owned(),
                Some("Installed".to_owned())
            )
        );
        let mut other = runtime.clone();
        other.name = "aider".into();
        let (other_tier, other_missing) = agentdocker_core::runtime::support_of("aider");
        other.support_tier = other_tier;
        other.missing_capabilities = other_missing;
        assert_eq!(app.tool_state(&other).chip.words, "Integration unavailable");
    }

    #[test]
    fn a_tools_word_sums_up_its_sessions_decisions() {
        use agentdocker_core::{
            AdapterContact, AdapterKind, AgentRecord, AgentSpec, AgentStatus, InputDelivery,
            ProviderAvailability, ProviderIssue, ProviderIssueKind,
        };
        let (tx, _commands) = crate::app::queue::channel();
        let (_sender, rx) = std::sync::mpsc::channel();
        let mut app = crate::app::App::bare(tx, rx);
        app.link.open();
        let (support_tier, missing_capabilities) = agentdocker_core::runtime::support_of("codex");
        let runtime = RuntimeInfo {
            name: "codex".into(),
            vendor: "fixture".into(),
            label: "Codex".into(),
            cli: Some("/fixture/codex".into()),
            version: None,
            apps: vec![],
            extensions: vec![],
            incomplete: vec![],
            config_dir: None,
            mcp: Wiring::Wired,
            hooks: Wiring::Wired,
            hooks_missing: vec![],
            shell: Wiring::Unsupported,
            running: 1,
            support_tier,
            missing_capabilities,
            unfinished_setup: None,
        };
        let now = Utc::now();
        let birth = now - chrono::Duration::minutes(5);
        let mut agent = AgentRecord::new(
            AgentSpec {
                runtime: "codex".into(),
                ..Default::default()
            },
            false,
            birth,
        );
        agent.status = AgentStatus::Running;
        agent.process_started_at = Some(birth);
        agent.adapter_contacts.insert(
            AdapterKind::Mcp,
            AdapterContact {
                process_started_at: birth,
                observed_at: now,
            },
        );
        // The chip is the state; what it is connected or configured as is
        // its detail.
        let word = |app: &mut crate::app::App, agent: &AgentRecord| {
            app.agents = vec![agent.clone()];
            let chip = app.tool_state(&runtime).chip;
            (chip.words, chip.detail)
        };
        let connected = Some("Connected".to_owned());
        assert_eq!(
            word(&mut app, &agent),
            (
                "Messages wait for its next prompt".to_owned(),
                connected.clone()
            )
        );
        let delivery = |paused: bool, reported_at| InputDelivery {
            retained: None,
            process_started_at: birth,
            paused,
            pause_reason: None,
            reported_at,
            received: None,
            received_at: None,
            typing_until: None,
        };
        agent.input_delivery = Some(delivery(false, now));
        assert_eq!(
            word(&mut app, &agent),
            ("Receiving messages".to_owned(), None)
        );
        agent.provider_availability = Some(ProviderAvailability::blocked(
            birth,
            now,
            ProviderIssue::local(ProviderIssueKind::Usage),
            0,
        ));
        assert_eq!(
            word(&mut app, &agent),
            ("Messages paused".to_owned(), connected.clone()),
            "a provider block holds delivery whatever the receiver says"
        );
        agent.provider_availability = None;
        agent.input_delivery = Some(delivery(true, now));
        assert_eq!(
            word(&mut app, &agent),
            ("Messages paused".to_owned(), connected.clone())
        );
        agent.input_delivery = Some(delivery(false, birth));
        assert_eq!(
            word(&mut app, &agent),
            ("Not heard from recently".to_owned(), connected)
        );
        // Drawn, the row's chip is named by its words, the version in its
        // detail; a missing entry is the state, and which one its detail.
        let mut versioned = runtime.clone();
        versioned.version = Some("0.9.1".into());
        let view = crate::app::view::testing::seen(
            app.tool_state(&versioned).chip.view(Colors::new(true)),
        );
        let node = view.control("tool-state-codex").expect("the tool's chip");
        assert_eq!(node.1, "Not heard from recently");
        assert_eq!(node.2.as_deref(), Some("Connected · 0.9.1"));
        app.agents.clear();
        let mut missing = runtime.clone();
        missing.mcp = Wiring::Missing;
        let chip = app.tool_state(&missing).chip;
        assert_eq!(
            (chip.words.as_str(), chip.detail.as_deref(), chip.tone),
            ("Needs setup", Some("Missing MCP entry"), Tone::Attention)
        );
    }

    /// Hooks an earlier version installed are outdated: the row says so and
    /// which events they lack, and offers Set up, even while a session of
    /// the tool is connected through them.
    #[test]
    fn outdated_hooks_are_said_and_set_up_even_while_connected() {
        use agentdocker_core::{AdapterContact, AdapterKind, AgentRecord, AgentSpec, AgentStatus};
        let (tx, _commands) = crate::app::queue::channel();
        let (_sender, rx) = std::sync::mpsc::channel();
        let mut app = crate::app::App::bare(tx, rx);
        app.link.open();
        let (support_tier, missing_capabilities) =
            agentdocker_core::runtime::support_of("claude-code");
        let mut runtime = RuntimeInfo {
            name: "claude-code".into(),
            vendor: "fixture".into(),
            label: "Claude Code".into(),
            cli: Some("/fixture/claude".into()),
            version: None,
            apps: vec![],
            extensions: vec![],
            incomplete: vec![],
            config_dir: None,
            mcp: Wiring::Wired,
            hooks: Wiring::Missing,
            hooks_missing: vec!["PermissionRequest".into(), "CwdChanged".into()],
            shell: Wiring::Unsupported,
            running: 0,
            support_tier,
            missing_capabilities,
            unfinished_setup: None,
        };
        let outdated_chip = |app: &crate::app::App, runtime: &RuntimeInfo| {
            let chip = app.tool_state(runtime).chip;
            (chip.words, chip.detail, chip.tone)
        };
        let state = app.tool_state(&runtime);
        assert!(state.outdated);
        assert_eq!(
            outdated_chip(&app, &runtime),
            (
                "Hooks outdated".to_owned(),
                Some("Missing PermissionRequest and CwdChanged hooks".to_owned()),
                Tone::Attention
            )
        );
        assert!(app.tool_needs_action(&runtime));
        let now = Utc::now();
        let mut agent = AgentRecord::new(
            AgentSpec {
                runtime: "claude-code".into(),
                ..Default::default()
            },
            false,
            now,
        );
        agent.status = AgentStatus::Running;
        agent.process_started_at = Some(now);
        agent.adapter_contacts.insert(
            AdapterKind::Hooks,
            AdapterContact {
                process_started_at: now,
                observed_at: now,
            },
        );
        app.agents = vec![agent.clone()];
        let state = app.tool_state(&runtime);
        assert!(state.reporting);
        assert_eq!(
            outdated_chip(&app, &runtime),
            (
                "Hooks outdated".to_owned(),
                Some("Missing PermissionRequest and CwdChanged hooks".to_owned()),
                Tone::Attention
            )
        );
        assert!(app.tool_needs_action(&runtime));
        // A held delivery keeps the chip: outdated hooks do not hide that
        // messages are paused, and ride in its detail beside Set up.
        agent.input_delivery = Some(
            serde_json::from_value(serde_json::json!({
                "process_started_at": now,
                "paused": true,
                "reported_at": now,
            }))
            .expect("a paused delivery"),
        );
        app.agents = vec![agent];
        assert_eq!(
            outdated_chip(&app, &runtime),
            (
                "Messages paused".to_owned(),
                Some(
                    "Connected · Hooks outdated, missing PermissionRequest and CwdChanged hooks"
                        .to_owned()
                ),
                Tone::Attention
            )
        );
        assert!(app.tool_needs_action(&runtime));
        // Brought up to date, a connected tool needs nothing.
        runtime.hooks = Wiring::Wired;
        runtime.hooks_missing.clear();
        assert!(!app.tool_state(&runtime).outdated);
        assert!(!app.tool_needs_action(&runtime));
    }

    /// Words on screen: Commands is a field named Command and, once
    /// something ran, the output; no heading (the More tab names it), no
    /// example in the field, nothing standing in for output not there.
    #[test]
    fn the_console_is_a_command_field_and_output_once_there_is_some() {
        use crate::app::view::testing::seen;
        let (tx, _commands) = crate::app::queue::channel();
        let (_sender, rx) = std::sync::mpsc::channel();
        let mut app = crate::app::App::bare(tx, rx);
        let c = Colors::new(false);
        let view = seen(app.console_view(c));
        assert!(
            !view.texts.iter().any(|t| t == "AgentDocker commands"),
            "the More tab names the screen"
        );
        assert_eq!(view.control("console-command").unwrap().1, "Command");
        for gone in [
            "Run an AgentDocker command in this project",
            "e.g.",
            "Output appears here",
        ] {
            assert!(!view.reads(gone), "{gone}");
        }
        app.console_output = "$ ps\nnothing is running\n".into();
        let view = seen(app.console_view(c));
        assert!(view.reads("nothing is running"));
    }

    /// An applied setup's chip says the state in a word, what loads it in
    /// its detail; a session's contact chips say all there is to say and
    /// carry no tooltip that repeats them.
    #[test]
    fn a_saved_setup_is_a_word_and_contact_chips_add_no_tooltip() {
        use crate::app::view::testing::seen;
        use agentdocker_core::{AdapterContact, AdapterKind, AgentRecord, AgentSpec, AgentStatus};
        let (tx, _commands) = crate::app::queue::channel();
        let (_sender, rx) = std::sync::mpsc::channel();
        let mut app = crate::app::App::bare(tx, rx);
        app.link.open();
        let c = Colors::new(false);
        let plan = |channel: &str| {
            serde_json::json!({
                "id": "plan-fixture",
                "phase": "applied",
                "changes": [{
                    "runtime": "codex",
                    "channel": channel,
                    "action": "add",
                    "path": "/fixture/config.toml",
                }],
            })
        };
        for (channel, next) in [
            ("mcp", "Start a fresh session to load it"),
            ("shell", "Open a new terminal to load it"),
        ] {
            let view = seen(app.setup_view(&plan(channel), c));
            let state = view.control("setup-state").expect("the state chip");
            assert_eq!(state.1, "Saved");
            assert_eq!(state.2.as_deref(), Some(next));
            assert!(!view.reads("Saved;"));
        }

        let (support_tier, missing_capabilities) = agentdocker_core::runtime::support_of("codex");
        let runtime = RuntimeInfo {
            name: "codex".into(),
            vendor: "fixture".into(),
            label: "Codex".into(),
            cli: Some("/fixture/codex".into()),
            version: None,
            apps: vec![],
            extensions: vec![],
            incomplete: vec![],
            config_dir: None,
            mcp: Wiring::Wired,
            hooks: Wiring::Wired,
            hooks_missing: vec![],
            shell: Wiring::Unsupported,
            running: 1,
            support_tier,
            missing_capabilities,
            unfinished_setup: None,
        };
        let now = Utc::now();
        let birth = now - chrono::Duration::minutes(5);
        let mut agent = AgentRecord::new(
            AgentSpec {
                runtime: "codex".into(),
                ..Default::default()
            },
            false,
            birth,
        );
        agent.status = AgentStatus::Running;
        agent.process_started_at = Some(birth);
        agent.adapter_contacts.insert(
            AdapterKind::Mcp,
            AdapterContact {
                process_started_at: birth,
                observed_at: now,
            },
        );
        let id = agent.id.to_string();
        app.agents = vec![agent];
        app.runtimes = vec![runtime];
        app.shell.connection_details = Some("codex".into());
        let view = seen(app.connections(c));
        let mcp = view
            .control(&format!("contact-MCP-{id}"))
            .expect("the MCP contact chip");
        assert_eq!((mcp.1.as_str(), mcp.2.as_deref()), ("MCP · recent", None));
        let hooks = view
            .control(&format!("contact-Hooks-{id}"))
            .expect("the hooks contact chip");
        assert_eq!(
            (hooks.1.as_str(), hooks.2.as_deref()),
            ("Hooks · none", None)
        );
        assert!(!view.reads("recent contact"));
    }

    /// A receipt left part-way through an apply or an undo, with nothing
    /// of this window's running, was interrupted: the chip says which move
    /// stopped, with no progress word, its detail says what finishes it,
    /// the button that does is there, and the history says the same. While
    /// this window runs a setup operation it is the progress word.
    #[test]
    fn an_interrupted_setup_says_so_and_offers_what_finishes_it() {
        use crate::app::view::testing::seen;
        let (tx, _commands) = crate::app::queue::channel();
        let (_sender, rx) = std::sync::mpsc::channel();
        let mut app = crate::app::App::bare(tx, rx);
        app.link.open();
        let c = Colors::new(false);
        let plan = |phase: &str| {
            serde_json::json!({
                "id": "plan-fixture",
                "phase": phase,
                "changes": [{
                    "runtime": "codex",
                    "channel": "mcp",
                    "action": "add",
                    "path": "/fixture/config.toml",
                }],
            })
        };
        for (phase, stopped, finish, button, other, running) in [
            (
                "applying",
                "Apply interrupted",
                "Connect again to finish it",
                "apply-setup",
                "undo-setup",
                "Applying…",
            ),
            (
                "undoing",
                "Undo interrupted",
                "Undo again to finish it",
                "undo-setup",
                "apply-setup",
                "Undoing…",
            ),
        ] {
            app.setup_busy = false;
            let view = seen(app.setup_view(&plan(phase), c));
            let state = view.control("setup-state").expect("the state chip");
            assert_eq!(
                (state.1.as_str(), state.2.as_deref()),
                (stopped, Some(finish))
            );
            assert!(view.control(button).is_some_and(|b| b.3), "{phase}");
            assert!(view.control(other).is_none(), "{phase}");
            assert!(!view.reads(running) && !view.reads("Waiting for you"));

            app.setup_history = vec![plan(phase)];
            let view = seen(app.connections(c));
            let row = view.control("saved-setup-plan-fixture").expect("its row");
            assert_eq!(row.1, format!("{} · plan-fixture", stopped.to_lowercase()));
            let chip = view.control("saved-setup-phase-plan-fixture");
            assert_eq!(chip.expect("its chip").1, stopped);

            app.setup_busy = true;
            let view = seen(app.setup_view(&plan(phase), c));
            let state = view.control("setup-state").expect("the state chip");
            assert_eq!((state.1.as_str(), state.2.as_deref()), (running, None));
            assert!(!view.reads("interrupted"));
            let view = seen(app.connections(c));
            let row = view.control("saved-setup-plan-fixture").expect("its row");
            assert_eq!(row.1, format!("{phase} · plan-fixture"));
        }

        // A settled plan, and a word this build does not know, read as
        // they did: the phase as printed, and no move offered for the
        // unknown one.
        app.setup_busy = false;
        for (phase, word) in [
            ("prepared", "Waiting for you"),
            ("undone", "Undone"),
            ("paused", "Waiting for you"),
        ] {
            let view = seen(app.setup_view(&plan(phase), c));
            assert_eq!(view.control("setup-state").unwrap().1, word, "{phase}");
            assert_eq!(
                view.control("apply-setup").is_some(),
                phase == "prepared",
                "{phase}"
            );
            assert!(view.control("undo-setup").is_none(), "{phase}");
            app.setup_history = vec![plan(phase)];
            let view = seen(app.connections(c));
            let row = view.control("saved-setup-plan-fixture").expect("its row");
            assert_eq!(row.1, format!("{phase} · plan-fixture"));
        }
    }

    /// Settings says each name once: the Installation group heads its
    /// rows, and the row that opens the Installation screen is Versions.
    #[test]
    fn settings_say_each_name_once() {
        use crate::app::view::testing::seen;
        let (tx, _commands) = crate::app::queue::channel();
        let (_sender, rx) = std::sync::mpsc::channel();
        let mut app = crate::app::App::bare(tx, rx);
        let view = seen(app.settings_view(Colors::new(false)));
        let count = |words: &str| view.texts.iter().filter(|t| *t == words).count();
        assert_eq!(count("Installation"), 1, "{:?}", view.texts);
        assert_eq!(count("Versions"), 1);
        assert_eq!(
            view.control("installation").map(|c| c.1.as_str()),
            Some("Manage installation and retained versions")
        );
        assert!(!view.reads("SIL OPEN FONT LICENSE"));
        for visible in [true, false] {
            let _ = app.update(Message::ToggleFontLicense);
            let shown = seen(app.settings_view(Colors::new(false)));
            assert_eq!(shown.reads("SIL OPEN FONT LICENSE"), visible);
            let label = &shown.control("font-license").unwrap().1;
            assert_eq!(
                label,
                if visible {
                    "Hide licence"
                } else {
                    "Show licence"
                }
            );
        }
    }

    #[test]
    fn tools_view_groups_by_support_tier_and_names_missing_capabilities() {
        use crate::app::view::testing::seen;
        let (tx, _commands) = crate::app::queue::channel();
        let (_sender, rx) = std::sync::mpsc::channel();
        let mut app = crate::app::App::bare(tx, rx);
        let mk = |name: &str, label: &str| {
            let (support_tier, missing_capabilities) = agentdocker_core::runtime::support_of(name);
            RuntimeInfo {
                name: name.into(),
                vendor: "fixture".into(),
                label: label.into(),
                cli: Some(format!("/fixture/{name}").into()),
                mcp: Wiring::Wired,
                hooks: Wiring::Wired,
                support_tier,
                missing_capabilities,
                ..Default::default()
            }
        };
        app.runtimes = vec![
            mk("aider", "Aider"),
            mk("antigravity", "Antigravity CLI"),
            mk("claude-code", "Claude Code"),
            mk("opencode", "OpenCode"),
        ];
        let view = seen(app.connections(Colors::new(false)));
        let pos = |label: &str| {
            view.texts
                .iter()
                .position(|t| t == label)
                .unwrap_or_else(|| panic!("{label} missing in {:?}", view.texts))
        };
        // Supported, then partial, then none.
        assert!(pos("Claude Code") < pos("OpenCode"));
        assert!(pos("Antigravity CLI") < pos("OpenCode"));
        assert!(pos("OpenCode") < pos("Aider"));
        assert!(view.reads("Supported"));
        assert!(view.reads("Partial · lacks mid-turn messages, idle wake, managed launch, guided start, reconnect, verified listener authentication"));
        assert!(view.reads("None"));
    }

    #[test]
    fn a_refused_setup_and_unfinished_runtime_are_shown_without_apply_or_undo() {
        use crate::app::view::testing::seen;
        use agentdocker_core::setup::{UnfinishedSetup, WriteState};
        let (tx, _commands) = crate::app::queue::channel();
        let (_sender, rx) = std::sync::mpsc::channel();
        let mut app = crate::app::App::bare(tx, rx);
        app.link.open();
        let c = Colors::new(false);

        let refused = serde_json::json!({
            "id": "plan-refused",
            "phase": "refused",
            "targets": ["claude-code"],
            "changes": [],
            "kept": [],
            "notes": ["Next: `agentdocker setup claude-code --health`"],
            "refusal_kind": "claude_mcp_needs_review",
            "reason": "Claude Code MCP configuration needs review",
            "next_command": "agentdocker setup claude-code --health",
        });

        let (support_tier, missing_capabilities) =
            agentdocker_core::runtime::support_of("claude-code");
        app.runtimes = vec![RuntimeInfo {
            name: "claude-code".into(),
            vendor: "Anthropic".into(),
            label: "Claude Code".into(),
            cli: Some("/fixture/claude".into()),
            mcp: Wiring::Unverified,
            hooks: Wiring::Missing,
            support_tier,
            missing_capabilities,
            unfinished_setup: Some(UnfinishedSetup {
                id: "plan-refused".into(),
                phase: Phase::Refused,
                write_state: WriteState::NeverWritten,
                reason: Some("Claude Code MCP configuration needs review".into()),
                next_command: Some("agentdocker setup claude-code --health".into()),
            }),
            ..Default::default()
        }];

        let view = seen(app.setup_view(&refused, c));
        let state = view.control("setup-state").expect("refused state chip");
        assert_eq!(
            (state.1.as_str(), state.2.as_deref()),
            ("Refused", Some("Nothing was written"))
        );
        assert!(
            view.control("apply-setup").is_none(),
            "no Connect on refused"
        );
        assert!(view.control("undo-setup").is_none(), "no Undo on refused");
        assert!(view.reads("Claude Code MCP configuration needs review"));
        assert!(view.reads("agentdocker setup claude-code --health"));

        app.setup_history = vec![refused];
        app.shell.connection_details = Some("claude-code".into());
        let connections = seen(app.connections(c));
        let history_chip = connections
            .control("saved-setup-phase-plan-refused")
            .expect("refused history chip");
        assert_eq!(history_chip.1, "Refused");
        assert!(
            connections
                .control("unfinished-setup-claude-code")
                .is_some(),
            "tool Details surfaces the unfinished setup alert"
        );
    }
}
