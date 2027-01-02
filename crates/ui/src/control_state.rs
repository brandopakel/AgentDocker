//! One shared five-state interaction table for every control in AgentDocker's
//! desktop window and AgentDocker's dock.
//!
//! Every interactive control resolves its visual look (`rest`, `hover`,
//! `pressed`, `keyboard focus`, `disabled`) and pointer cursor (`Default`,
//! `Pointer`, `Text`) from [`look`]. No control in the window or the dock
//! invents its own hover, press, focus or disabled appearance.
//!
//! Reduced motion changes how a transition arrives, never whether a state
//! shows: every state in this table is static, immediate and high-contrast in
//! both light and dark appearances and across every accent.

use crate::app::style::{Colors, RADIUS_MD, RADIUS_SM, RADIUS_XS, Tone, alpha, mix};
use iced::Color;

/// The five canonical interaction states every control has.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InteractionState {
    Rest,
    Hover,
    Pressed,
    Focused,
    Disabled,
}

/// Platform-neutral pointer cursor intent for a control in a given state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ControlCursor {
    /// Non-interactive element or disabled control: default arrow.
    Default,
    /// Enabled clickable control: pointing hand.
    Pointer,
    /// Enabled text input or multiline editor: I-beam text cursor.
    Text,
}

impl ControlCursor {
    pub const fn to_iced(self) -> iced::mouse::Interaction {
        match self {
            Self::Default => iced::mouse::Interaction::None,
            Self::Pointer => iced::mouse::Interaction::Pointer,
            Self::Text => iced::mouse::Interaction::Text,
        }
    }
}

/// Button ladder variants on the window and dock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ButtonVariant {
    /// Filled primary action (`ink` fill, `on_primary` label).
    Primary,
    /// Ordinary hairline-outlined action.
    Secondary,
    /// Quiet tertiary action (Cancel, Dismiss, Details).
    Ghost,
    /// Armed destructive action (solid red fill).
    Danger,
    /// One choice inside a segmented track.
    Segment,
    /// Project header tab on the black header bar.
    Tab,
}

/// Where an icon-only button sits, so its contrast matches its surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IconSurface {
    /// Standard card/ground/overlay icon button (Copy, Close ×, Pause, Dock mark).
    Standard,
    /// Header arrow buttons (Back / Forward) on the black window header.
    Header,
    /// Rail icon button (project row `⋯`).
    Rail,
    /// Filled primary icon button (composer Send arrow).
    Primary,
    /// Stepper `−` / `+` half inside a bordered stepper box.
    Stepper,
}

/// Clickable row surfaces across the window and dock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowSurface {
    /// Standard list/session/palette/dock row (no fill at rest unless selected).
    Quiet,
    /// Navigation rail row using the rail's colour roles.
    Nav,
    /// Board map card row (`task-*`) sitting on the page ground.
    BoardCard,
    /// Question/approval choice row (bordered, optional destructive tone).
    Choice { danger: bool },
    /// Search trigger row in the sidebar (`Jump to…`).
    SearchTrigger,
}

/// Clickable chip kinds (distinct from passive state labels).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ActionChipKind {
    /// Toned interactive chip (pull request chip, dock `+N` overflow chip).
    Toned(Tone),
    /// Terminal colour palette preview swatch in Settings.
    Swatch,
}

/// Every interactive control family in the window and dock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ControlKind {
    Button(ButtonVariant),
    IconButton(IconSurface),
    Row(RowSurface),
    Avatar,
    ActionChip(ActionChipKind),
    Link,
    Switch { on: bool },
    MenuItem { destructive: bool },
    TextField { bare: bool },
}

/// Distinct keyboard focus indicator — never reused for hover.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FocusRing {
    pub color: Color,
    pub width: f32,
    pub inset: bool,
    /// When `!inset`, extra gap in logical pixels between the control's outer
    /// edge and the inner edge of the focus ring.
    pub outset_gap: f32,
}

/// The resolved visual look and cursor for one `(ControlKind, selected, InteractionState)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ControlLook {
    pub fill: Color,
    pub ink: Color,
    pub border: Color,
    pub border_width: f32,
    pub focus_ring: Option<FocusRing>,
    pub cursor: ControlCursor,
    pub shadow: bool,
    pub radius: f32,
}

/// sRGB channel linearization for WCAG relative luminance.
pub fn srgb_linear(channel: f32) -> f32 {
    let c = channel.clamp(0.0, 1.0);
    if c <= 0.03928 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG relative luminance of an opaque sRGB colour.
pub fn luminance(c: Color) -> f32 {
    0.2126 * srgb_linear(c.r) + 0.7152 * srgb_linear(c.g) + 0.0722 * srgb_linear(c.b)
}

/// WCAG contrast ratio between two opaque colours (`1.0..=21.0`).
pub fn contrast_ratio(a: Color, b: Color) -> f32 {
    let (l1, l2) = (luminance(a) + 0.05, luminance(b) + 0.05);
    l1.max(l2) / l1.min(l2)
}

/// Alpha-composite `fg` over opaque `bg`.
#[cfg(test)]
pub fn composite_over(bg: Color, fg: Color) -> Color {
    let a = fg.a.clamp(0.0, 1.0);
    Color {
        r: bg.r * (1.0 - a) + fg.r * a,
        g: bg.g * (1.0 - a) + fg.g * a,
        b: bg.b * (1.0 - a) + fg.b * a,
        a: 1.0,
    }
}

/// Choose white or dark ink (`0x111111`) with the stronger contrast on `bg`.
pub fn contrasting_ink(bg: Color) -> Color {
    let dark_ink = crate::app::style::INK;
    if contrast_ratio(Color::WHITE, bg) >= contrast_ratio(dark_ink, bg) {
        Color::WHITE
    } else {
        dark_ink
    }
}

/// Adjust `accent` only when needed so a 2px keyboard focus ring always holds
/// at least 3.2:1 contrast against `surface` (for example on the black window
/// header in light mode, or on an accent-filled ON switch).
fn ring_color_for(colors: Colors, surface: Color) -> Color {
    let candidate = colors.accent;
    if contrast_ratio(candidate, surface) >= 3.2 {
        return candidate;
    }
    let towards = contrasting_ink(surface);
    for step in [0.30, 0.50, 0.70, 0.85, 1.0] {
        let shifted = mix(candidate, towards, step);
        if contrast_ratio(shifted, surface) >= 3.5 {
            return shifted;
        }
    }
    towards
}

/// Resolve the five-state visual look and cursor for any control in the app or dock.
pub fn look(
    page: Colors,
    kind: ControlKind,
    selected: bool,
    state: InteractionState,
) -> ControlLook {
    let c = match kind {
        ControlKind::Row(RowSurface::Nav) | ControlKind::IconButton(IconSurface::Rail) => {
            page.rail()
        }
        _ => page,
    };
    let clear = Color::TRANSPARENT;
    let cursor = match (kind, state) {
        (_, InteractionState::Disabled) => ControlCursor::Default,
        (ControlKind::TextField { .. }, _) => ControlCursor::Text,
        _ => ControlCursor::Pointer,
    };
    let radius = match kind {
        ControlKind::Button(ButtonVariant::Tab) | ControlKind::MenuItem { .. } => 0.0,
        ControlKind::Row(RowSurface::Nav) | ControlKind::Row(RowSurface::SearchTrigger) => {
            RADIUS_MD
        }
        ControlKind::IconButton(IconSurface::Stepper) => RADIUS_SM - 1.0,
        ControlKind::Switch { .. } => 10.0,
        ControlKind::Avatar => 999.0,
        ControlKind::ActionChip(ActionChipKind::Swatch) => RADIUS_SM + 4.0,
        ControlKind::ActionChip(ActionChipKind::Toned(_)) => RADIUS_SM,
        ControlKind::Link => RADIUS_XS,
        _ => RADIUS_SM,
    };

    // Base rest tokens `(fill, ink, border, border_width, backing_surface)`.
    let (mut fill, mut ink, mut border, mut border_width, backing) = match kind {
        ControlKind::Button(ButtonVariant::Primary)
        | ControlKind::IconButton(IconSurface::Primary) => {
            (c.primary, c.on_primary, clear, 0.0, c.card)
        }
        ControlKind::Button(ButtonVariant::Danger) => (c.danger, Color::WHITE, clear, 0.0, c.card),
        ControlKind::Button(ButtonVariant::Secondary) => {
            if selected {
                (c.raised, c.text, c.line_strong, 1.0, c.card)
            } else {
                (clear, c.text, c.line_strong, 1.0, c.card)
            }
        }
        ControlKind::Button(ButtonVariant::Ghost) => {
            if selected {
                (c.raised, c.text, clear, 0.0, c.card)
            } else {
                (clear, c.muted, clear, 0.0, c.card)
            }
        }
        ControlKind::Button(ButtonVariant::Segment) => {
            if selected {
                (
                    if c.dark { c.raised } else { c.card },
                    c.text,
                    if c.dark { c.line_strong } else { c.line },
                    1.0,
                    c.raised,
                )
            } else {
                (clear, c.muted, clear, 0.0, c.raised)
            }
        }
        ControlKind::Button(ButtonVariant::Tab) => {
            let (bg, fg) = c.tab(selected);
            (bg, fg, clear, 0.0, bg)
        }
        ControlKind::IconButton(IconSurface::Header) => {
            let (bg, fg) = c.header();
            (clear, fg, clear, 0.0, bg)
        }
        ControlKind::IconButton(IconSurface::Standard) => {
            if selected {
                (c.raised, c.text, clear, 0.0, c.card)
            } else {
                (clear, c.muted, clear, 0.0, c.card)
            }
        }
        ControlKind::IconButton(IconSurface::Rail) => {
            if selected {
                (c.raised, c.text, clear, 0.0, c.ground)
            } else {
                (clear, mix(c.text, c.ground, 0.18), clear, 0.0, c.ground)
            }
        }
        ControlKind::IconButton(IconSurface::Stepper) => (clear, c.text, clear, 0.0, c.card),
        ControlKind::Row(RowSurface::Quiet) => {
            if selected {
                (c.raised, c.text, clear, 0.0, c.card)
            } else {
                (clear, c.text, clear, 0.0, c.card)
            }
        }
        ControlKind::Row(RowSurface::Nav) => {
            if selected {
                (c.raised, c.text, clear, 0.0, c.ground)
            } else {
                (clear, mix(c.text, c.ground, 0.18), clear, 0.0, c.ground)
            }
        }
        ControlKind::Row(RowSurface::BoardCard) => {
            let base = if selected { c.accent_soft } else { c.ground };
            (base, c.text, clear, 0.0, c.ground)
        }
        ControlKind::Row(RowSurface::Choice { danger }) => {
            let (fg, edge) = if danger {
                (c.red, alpha(c.red, if c.dark { 0.45 } else { 0.35 }))
            } else {
                (c.text, c.line_strong)
            };
            let bg = if selected { alpha(fg, 0.08) } else { clear };
            (bg, fg, edge, 1.0, c.card)
        }
        ControlKind::Row(RowSurface::SearchTrigger) => {
            (alpha(c.text, 0.04), c.muted, c.line, 1.0, c.ground)
        }
        ControlKind::Avatar => {
            let bg = if selected {
                mix(c.card, c.text, 0.06)
            } else {
                c.card
            };
            let ring = if selected { c.text } else { c.line_strong };
            (bg, c.text, ring, 1.5, c.overlay)
        }
        ControlKind::ActionChip(ActionChipKind::Toned(tone)) => {
            let (wash, fg) = c.chip(tone);
            let edge = if selected {
                alpha(fg, 0.45)
            } else {
                alpha(fg, 0.16)
            };
            (wash, fg, edge, 1.0, c.card)
        }
        ControlKind::ActionChip(ActionChipKind::Swatch) => {
            let edge = if selected { c.accent } else { clear };
            (clear, c.text, edge, 2.0, c.card)
        }
        ControlKind::Link => {
            let bg = if selected { c.raised } else { clear };
            (bg, c.text, clear, 0.0, c.card)
        }
        ControlKind::Switch { on } => {
            let off_track = if c.dark {
                c.line
            } else {
                mix(c.line_strong, c.muted, 0.35)
            };
            let track = if on { c.accent } else { off_track };
            let thumb = if on {
                contrasting_ink(track)
            } else {
                Color::WHITE
            };
            (track, thumb, clear, 0.0, c.card)
        }
        ControlKind::MenuItem { destructive } => {
            if destructive {
                (clear, c.red, clear, 0.0, c.overlay)
            } else if selected {
                (c.text, c.overlay, clear, 0.0, c.overlay)
            } else {
                (clear, c.text, clear, 0.0, c.overlay)
            }
        }
        ControlKind::TextField { bare } => {
            if bare {
                (clear, c.text, clear, 0.0, c.overlay)
            } else {
                (c.card, c.text, c.line_strong, 1.0, c.card)
            }
        }
    };

    // Apply state-specific visual delta from the one shared rule set.
    let mut focus_ring = None;
    match state {
        InteractionState::Rest => {}
        InteractionState::Hover | InteractionState::Pressed => {
            let pressed = state == InteractionState::Pressed;
            match kind {
                ControlKind::Button(ButtonVariant::Primary)
                | ControlKind::IconButton(IconSurface::Primary) => {
                    fill = if pressed {
                        mix(c.primary, c.ground, 0.28)
                    } else {
                        c.primary_hover
                    };
                }
                ControlKind::Button(ButtonVariant::Danger) => {
                    fill = mix(c.danger, Color::BLACK, if pressed { 0.26 } else { 0.14 });
                }
                ControlKind::Button(ButtonVariant::Secondary) => {
                    let wash = if pressed { 0.13 } else { 0.06 };
                    fill = if selected {
                        mix(c.raised, c.text, wash)
                    } else {
                        alpha(c.text, wash)
                    };
                    border = mix(c.line_strong, c.text, if pressed { 0.42 } else { 0.22 });
                }
                ControlKind::Button(ButtonVariant::Ghost)
                | ControlKind::IconButton(IconSurface::Standard) => {
                    let wash = if pressed { 0.14 } else { 0.07 };
                    fill = if selected {
                        mix(c.raised, c.text, wash)
                    } else {
                        alpha(c.text, wash)
                    };
                    ink = c.text;
                }
                ControlKind::Button(ButtonVariant::Segment) => {
                    if selected {
                        let base = if c.dark { c.raised } else { c.card };
                        let base_edge = if c.dark { c.line_strong } else { c.line };
                        fill = mix(base, c.text, if pressed { 0.11 } else { 0.05 });
                        border = mix(base_edge, c.text, if pressed { 0.36 } else { 0.18 });
                    } else {
                        fill = alpha(c.text, if pressed { 0.13 } else { 0.06 });
                        ink = c.text;
                    }
                }
                ControlKind::Button(ButtonVariant::Tab) => {
                    fill = mix(fill, ink, if pressed { 0.22 } else { 0.12 });
                }
                ControlKind::IconButton(IconSurface::Header) => {
                    let (header_bg, header_fg) = c.header();
                    fill = mix(header_bg, header_fg, if pressed { 0.24 } else { 0.13 });
                    ink = header_fg;
                }
                ControlKind::IconButton(IconSurface::Rail) | ControlKind::Row(RowSurface::Nav) => {
                    let wash = if pressed { 0.13 } else { 0.06 };
                    fill = if selected {
                        mix(c.raised, c.text, wash)
                    } else {
                        alpha(c.text, wash)
                    };
                    ink = c.text;
                }
                ControlKind::IconButton(IconSurface::Stepper) => {
                    fill = alpha(c.text, if pressed { 0.14 } else { 0.07 });
                }
                ControlKind::Row(RowSurface::Quiet) => {
                    let wash = if pressed { 0.13 } else { 0.06 };
                    fill = if selected {
                        mix(c.raised, c.text, wash)
                    } else {
                        alpha(c.text, wash)
                    };
                }
                ControlKind::Row(RowSurface::BoardCard) => {
                    let base = if selected { c.accent_soft } else { c.ground };
                    fill = mix(base, c.text, if pressed { 0.11 } else { 0.05 });
                }
                ControlKind::Row(RowSurface::Choice { danger }) => {
                    if danger {
                        fill = alpha(c.red, if pressed { 0.15 } else { 0.09 });
                        ink = mix(
                            c.red,
                            c.text,
                            if pressed {
                                0.30
                            } else if c.dark {
                                0.22
                            } else {
                                0.16
                            },
                        );
                        border = alpha(c.red, if pressed { 0.72 } else { 0.55 });
                    } else {
                        fill = alpha(c.text, if pressed { 0.13 } else { 0.06 });
                        border = mix(c.line_strong, c.text, if pressed { 0.42 } else { 0.22 });
                    }
                }
                ControlKind::Row(RowSurface::SearchTrigger) => {
                    fill = alpha(c.text, if pressed { 0.14 } else { 0.08 });
                    border = mix(c.line, c.text, if pressed { 0.40 } else { 0.22 });
                    ink = c.text;
                }
                ControlKind::Avatar => {
                    fill = mix(c.card, c.text, if pressed { 0.18 } else { 0.09 });
                    border = mix(border, c.text, if pressed { 0.45 } else { 0.25 });
                }
                ControlKind::ActionChip(ActionChipKind::Toned(tone)) => {
                    let (_, base_ink) = c.chip(tone);
                    let hue = match tone {
                        Tone::Neutral => c.text,
                        Tone::Positive => c.green,
                        Tone::Attention => c.amber,
                        Tone::Alert => c.red,
                        Tone::Info => c.accent,
                    };
                    let wash_alpha = match (tone, pressed) {
                        (Tone::Neutral, false) => 0.13,
                        (Tone::Neutral, true) => 0.20,
                        (_, false) => 0.19,
                        (_, true) => 0.26,
                    };
                    fill = alpha(hue, wash_alpha);
                    ink = mix(base_ink, c.text, if pressed { 0.34 } else { 0.20 });
                    border = alpha(ink, if pressed { 0.65 } else { 0.42 });
                }
                ControlKind::ActionChip(ActionChipKind::Swatch) => {
                    if selected {
                        fill = alpha(c.accent, if pressed { 0.22 } else { 0.12 });
                        border = if pressed {
                            mix(c.accent, c.text, 0.28)
                        } else {
                            c.accent_hover
                        };
                    } else {
                        fill = alpha(c.text, if pressed { 0.12 } else { 0.06 });
                        border = if pressed { c.muted } else { c.line_strong };
                    }
                }
                ControlKind::Link => {
                    let wash = if pressed { 0.13 } else { 0.06 };
                    fill = if selected {
                        mix(c.raised, c.text, wash)
                    } else {
                        alpha(c.text, wash)
                    };
                    ink = c.text;
                }
                ControlKind::Switch { on } => {
                    if on {
                        fill = if pressed {
                            mix(c.accent, c.text, 0.28)
                        } else {
                            c.accent_hover
                        };
                        ink = contrasting_ink(fill);
                    } else {
                        let off_track = if c.dark {
                            c.line
                        } else {
                            mix(c.line_strong, c.muted, 0.35)
                        };
                        fill = mix(off_track, c.text, if pressed { 0.22 } else { 0.12 });
                    }
                }
                ControlKind::MenuItem { destructive } => {
                    if destructive {
                        fill = alpha(c.red, if pressed { 0.15 } else { 0.09 });
                        ink = mix(
                            c.red,
                            c.text,
                            if pressed {
                                0.30
                            } else if c.dark {
                                0.22
                            } else {
                                0.16
                            },
                        );
                    } else if selected {
                        fill = mix(c.text, c.ground, if pressed { 0.24 } else { 0.14 });
                    } else {
                        fill = alpha(c.text, if pressed { 0.13 } else { 0.06 });
                    }
                }
                ControlKind::TextField { bare } => {
                    if bare {
                        fill = alpha(c.text, if pressed { 0.06 } else { 0.03 });
                    } else {
                        fill = if pressed {
                            mix(c.card, c.raised, 0.35)
                        } else {
                            c.card
                        };
                        border = mix(
                            c.line_strong,
                            if pressed { c.accent } else { c.text },
                            if pressed { 0.45 } else { 0.35 },
                        );
                    }
                }
            }
        }
        InteractionState::Focused => {
            let ring_surface = match kind {
                ControlKind::Button(ButtonVariant::Tab) if selected => fill,
                _ => backing,
            };
            let ring_color = ring_color_for(c, ring_surface);
            match kind {
                ControlKind::TextField { .. } => {
                    border = ring_color;
                    border_width = 2.0;
                    focus_ring = Some(FocusRing {
                        color: ring_color,
                        width: 2.0,
                        inset: true,
                        outset_gap: 0.0,
                    });
                }
                ControlKind::ActionChip(ActionChipKind::Swatch) | ControlKind::Switch { .. } => {
                    focus_ring = Some(FocusRing {
                        color: ring_color,
                        width: 2.0,
                        inset: false,
                        outset_gap: 2.0,
                    });
                }
                _ => {
                    focus_ring = Some(FocusRing {
                        color: ring_color,
                        width: 2.0,
                        inset: true,
                        outset_gap: 0.0,
                    });
                }
            }
        }
        InteractionState::Disabled => match kind {
            ControlKind::TextField { bare } => {
                if !bare {
                    fill = c.raised;
                    border = c.line;
                    border_width = 1.0;
                }
                ink = c.muted;
            }
            ControlKind::Switch { .. } => {
                fill = alpha(fill, 0.45);
                ink = alpha(ink, 0.65);
            }
            _ => {
                ink = alpha(ink, 0.45);
                fill = alpha(fill, fill.a * 0.5);
                border = alpha(border, border.a * 0.5);
            }
        },
    }

    let shadow = matches!(kind, ControlKind::Button(ButtonVariant::Segment))
        && selected
        && !c.dark
        && state != InteractionState::Disabled;

    ControlLook {
        fill,
        ink,
        border,
        border_width,
        focus_ring,
        cursor,
        shadow,
        radius,
    }
}

/// Map an Iced button `Status` onto the shared [`InteractionState`].
pub const fn from_button_status(status: iced::widget::button::Status) -> InteractionState {
    match status {
        iced::widget::button::Status::Active => InteractionState::Rest,
        iced::widget::button::Status::Hovered => InteractionState::Hover,
        iced::widget::button::Status::Pressed => InteractionState::Pressed,
        iced::widget::button::Status::Disabled => InteractionState::Disabled,
    }
}

/// Map an Iced text input `Status` onto the shared [`InteractionState`].
pub const fn from_text_input_status(status: iced::widget::text_input::Status) -> InteractionState {
    match status {
        iced::widget::text_input::Status::Active => InteractionState::Rest,
        iced::widget::text_input::Status::Hovered => InteractionState::Hover,
        iced::widget::text_input::Status::Focused { .. } => InteractionState::Focused,
        iced::widget::text_input::Status::Disabled => InteractionState::Disabled,
    }
}

/// Map an Iced text editor `Status` onto the shared [`InteractionState`].
pub const fn from_text_editor_status(
    status: iced::widget::text_editor::Status,
) -> InteractionState {
    match status {
        iced::widget::text_editor::Status::Active => InteractionState::Rest,
        iced::widget::text_editor::Status::Hovered => InteractionState::Hover,
        iced::widget::text_editor::Status::Focused { .. } => InteractionState::Focused,
        iced::widget::text_editor::Status::Disabled => InteractionState::Disabled,
    }
}

/// Resolve an Iced [`iced::widget::button::Style`] directly from the shared table.
pub fn iced_button_style(
    theme: &iced::Theme,
    status: iced::widget::button::Status,
    kind: ControlKind,
    selected: bool,
) -> iced::widget::button::Style {
    let resolved = look(
        Colors::of(theme),
        kind,
        selected,
        from_button_status(status),
    );
    iced::widget::button::Style {
        background: (resolved.fill.a > 0.0).then(|| resolved.fill.into()),
        text_color: resolved.ink,
        border: iced::Border {
            color: resolved.border,
            width: if resolved.border.a > 0.0 {
                resolved.border_width
            } else {
                0.0
            },
            radius: resolved.radius.into(),
        },
        shadow: if resolved.shadow {
            iced::Shadow {
                color: Color::from_rgba8(16, 24, 40, 0.10),
                offset: iced::Vector::new(0.0, 1.0),
                blur_radius: 2.0,
            }
        } else {
            Default::default()
        },
        snap: true,
    }
}

/// Resolve an Iced [`iced::widget::text_input::Style`] directly from the shared table.
pub fn iced_text_input_style(
    theme: &iced::Theme,
    status: iced::widget::text_input::Status,
    bare: bool,
) -> iced::widget::text_input::Style {
    let c = Colors::of(theme);
    let resolved = look(
        c,
        ControlKind::TextField { bare },
        false,
        from_text_input_status(status),
    );
    iced::widget::text_input::Style {
        background: resolved.fill.into(),
        border: iced::Border {
            color: resolved.border,
            width: if resolved.border.a > 0.0 {
                resolved.border_width
            } else {
                0.0
            },
            radius: resolved.radius.into(),
        },
        icon: c.muted,
        placeholder: c.faint,
        value: resolved.ink,
        selection: alpha(c.accent, 0.35),
    }
}

/// Resolve an Iced [`iced::widget::text_editor::Style`] directly from the shared table.
pub fn iced_text_editor_style(
    theme: &iced::Theme,
    status: iced::widget::text_editor::Status,
    bare: bool,
    radius: f32,
) -> iced::widget::text_editor::Style {
    let c = Colors::of(theme);
    let resolved = look(
        c,
        ControlKind::TextField { bare },
        false,
        from_text_editor_status(status),
    );
    iced::widget::text_editor::Style {
        background: resolved.fill.into(),
        border: iced::Border {
            color: resolved.border,
            width: if resolved.border.a > 0.0 {
                resolved.border_width
            } else {
                0.0
            },
            radius: radius.into(),
        },
        placeholder: c.faint,
        value: resolved.ink,
        selection: alpha(c.accent, 0.35),
    }
}

/// Exhaustive step function across every `(ControlKind, ...)` variant.
/// Having no wildcard guarantees that adding a new `ControlKind`,
/// `ButtonVariant`, `IconSurface`, `RowSurface`, `ActionChipKind`, or `Tone`
/// fails to compile until it is chained into the table tests.
#[cfg(test)]
fn next_control_kind(kind: ControlKind) -> Option<ControlKind> {
    match kind {
        ControlKind::Button(ButtonVariant::Primary) => {
            Some(ControlKind::Button(ButtonVariant::Secondary))
        }
        ControlKind::Button(ButtonVariant::Secondary) => {
            Some(ControlKind::Button(ButtonVariant::Ghost))
        }
        ControlKind::Button(ButtonVariant::Ghost) => {
            Some(ControlKind::Button(ButtonVariant::Danger))
        }
        ControlKind::Button(ButtonVariant::Danger) => {
            Some(ControlKind::Button(ButtonVariant::Segment))
        }
        ControlKind::Button(ButtonVariant::Segment) => {
            Some(ControlKind::Button(ButtonVariant::Tab))
        }
        ControlKind::Button(ButtonVariant::Tab) => {
            Some(ControlKind::IconButton(IconSurface::Standard))
        }
        ControlKind::IconButton(IconSurface::Standard) => {
            Some(ControlKind::IconButton(IconSurface::Header))
        }
        ControlKind::IconButton(IconSurface::Header) => {
            Some(ControlKind::IconButton(IconSurface::Rail))
        }
        ControlKind::IconButton(IconSurface::Rail) => {
            Some(ControlKind::IconButton(IconSurface::Primary))
        }
        ControlKind::IconButton(IconSurface::Primary) => {
            Some(ControlKind::IconButton(IconSurface::Stepper))
        }
        ControlKind::IconButton(IconSurface::Stepper) => Some(ControlKind::Row(RowSurface::Quiet)),
        ControlKind::Row(RowSurface::Quiet) => Some(ControlKind::Row(RowSurface::Nav)),
        ControlKind::Row(RowSurface::Nav) => Some(ControlKind::Row(RowSurface::BoardCard)),
        ControlKind::Row(RowSurface::BoardCard) => {
            Some(ControlKind::Row(RowSurface::Choice { danger: false }))
        }
        ControlKind::Row(RowSurface::Choice { danger: false }) => {
            Some(ControlKind::Row(RowSurface::Choice { danger: true }))
        }
        ControlKind::Row(RowSurface::Choice { danger: true }) => {
            Some(ControlKind::Row(RowSurface::SearchTrigger))
        }
        ControlKind::Row(RowSurface::SearchTrigger) => Some(ControlKind::Avatar),
        ControlKind::Avatar => Some(ControlKind::ActionChip(ActionChipKind::Toned(
            Tone::Neutral,
        ))),
        ControlKind::ActionChip(ActionChipKind::Toned(Tone::Neutral)) => Some(
            ControlKind::ActionChip(ActionChipKind::Toned(Tone::Positive)),
        ),
        ControlKind::ActionChip(ActionChipKind::Toned(Tone::Positive)) => Some(
            ControlKind::ActionChip(ActionChipKind::Toned(Tone::Attention)),
        ),
        ControlKind::ActionChip(ActionChipKind::Toned(Tone::Attention)) => {
            Some(ControlKind::ActionChip(ActionChipKind::Toned(Tone::Alert)))
        }
        ControlKind::ActionChip(ActionChipKind::Toned(Tone::Alert)) => {
            Some(ControlKind::ActionChip(ActionChipKind::Toned(Tone::Info)))
        }
        ControlKind::ActionChip(ActionChipKind::Toned(Tone::Info)) => {
            Some(ControlKind::ActionChip(ActionChipKind::Swatch))
        }
        ControlKind::ActionChip(ActionChipKind::Swatch) => Some(ControlKind::Link),
        ControlKind::Link => Some(ControlKind::Switch { on: false }),
        ControlKind::Switch { on: false } => Some(ControlKind::Switch { on: true }),
        ControlKind::Switch { on: true } => Some(ControlKind::MenuItem { destructive: false }),
        ControlKind::MenuItem { destructive: false } => {
            Some(ControlKind::MenuItem { destructive: true })
        }
        ControlKind::MenuItem { destructive: true } => Some(ControlKind::TextField { bare: false }),
        ControlKind::TextField { bare: false } => Some(ControlKind::TextField { bare: true }),
        ControlKind::TextField { bare: true } => None,
    }
}

/// Every `(ControlKind, selected)` combination exercised by the shared table contract tests.
#[cfg(test)]
pub fn all_table_entries() -> Vec<(ControlKind, bool)> {
    let mut entries = Vec::new();
    for kind in std::iter::successors(Some(ControlKind::Button(ButtonVariant::Primary)), |&k| {
        next_control_kind(k)
    }) {
        match kind {
            ControlKind::Switch { .. } | ControlKind::TextField { .. } => {
                entries.push((kind, false));
            }
            ControlKind::Button(_)
            | ControlKind::IconButton(_)
            | ControlKind::Row(_)
            | ControlKind::Avatar
            | ControlKind::ActionChip(_)
            | ControlKind::Link
            | ControlKind::MenuItem { .. } => {
                entries.push((kind, false));
                entries.push((kind, true));
            }
        }
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    fn visual_differs(a: ControlLook, b: ControlLook) -> bool {
        let color_diff = |x: Color, y: Color| {
            (x.r - y.r).abs() > 0.004
                || (x.g - y.g).abs() > 0.004
                || (x.b - y.b).abs() > 0.004
                || (x.a - y.a).abs() > 0.004
        };
        color_diff(a.fill, b.fill)
            || color_diff(a.ink, b.ink)
            || color_diff(a.border, b.border)
            || (a.border_width - b.border_width).abs() > 0.05
            || a.focus_ring != b.focus_ring
    }

    fn surface_for(c: Colors, kind: ControlKind, selected: bool) -> Color {
        match kind {
            ControlKind::Button(ButtonVariant::Tab) => c.tab(selected).0,
            ControlKind::IconButton(IconSurface::Header) => c.header().0,
            ControlKind::Button(ButtonVariant::Segment) => c.raised,
            ControlKind::Row(RowSurface::Nav)
            | ControlKind::IconButton(IconSurface::Rail)
            | ControlKind::Row(RowSurface::SearchTrigger) => c.rail().ground,
            ControlKind::Row(RowSurface::BoardCard) => c.ground,
            ControlKind::MenuItem { .. }
            | ControlKind::Avatar
            | ControlKind::TextField { bare: true } => c.overlay,
            _ => c.card,
        }
    }

    /// Every kind in the shared table has five distinct, well-formed looks across
    /// light, dark, and every accent colour the app uses:
    /// - Rest != Hover != Pressed
    /// - Keyboard focus has a dedicated ring never shared with Hover
    /// - Disabled reads as disabled and drops to Default cursor
    /// - Pointer cursor is Pointer for clickable controls and Text for inputs
    /// - Ink contrast holds >= 4.5:1 and focus-ring contrast holds >= 3.0:1.
    #[test]
    fn every_control_kind_has_five_distinct_accessible_looks_in_light_dark_and_all_accents() {
        let mut palettes = Vec::new();
        for dark in [false, true] {
            palettes.push((format!("default-dark={dark}"), Colors::new(dark)));
            for (idx, &accent) in Colors::accents(dark).iter().enumerate() {
                palettes.push((
                    format!("accent-{idx}-dark={dark}"),
                    Colors::with_accent(dark, accent),
                ));
            }
        }

        for (label, colors) in palettes {
            for (kind, selected) in all_table_entries() {
                let rest = look(colors, kind, selected, InteractionState::Rest);
                let hover = look(colors, kind, selected, InteractionState::Hover);
                let pressed = look(colors, kind, selected, InteractionState::Pressed);
                let focused = look(colors, kind, selected, InteractionState::Focused);
                let disabled = look(colors, kind, selected, InteractionState::Disabled);

                assert!(
                    visual_differs(rest, hover),
                    "{label} {kind:?} selected={selected}: Hover must differ from Rest"
                );
                assert!(
                    visual_differs(hover, pressed),
                    "{label} {kind:?} selected={selected}: Pressed must differ from Hover"
                );
                assert!(
                    visual_differs(rest, pressed),
                    "{label} {kind:?} selected={selected}: Pressed must differ from Rest"
                );
                assert!(
                    focused.focus_ring.is_some(),
                    "{label} {kind:?} selected={selected}: Focused must draw a focus ring"
                );
                assert!(
                    hover.focus_ring.is_none()
                        && rest.focus_ring.is_none()
                        && pressed.focus_ring.is_none()
                        && disabled.focus_ring.is_none(),
                    "{label} {kind:?} selected={selected}: only Focused draws a keyboard focus ring"
                );
                assert!(
                    visual_differs(focused, hover) && visual_differs(focused, rest),
                    "{label} {kind:?} selected={selected}: Focused must differ from Rest and Hover"
                );
                assert!(
                    visual_differs(disabled, rest),
                    "{label} {kind:?} selected={selected}: Disabled must differ from Rest"
                );

                // Cursor contract.
                let expected_cursor = match kind {
                    ControlKind::TextField { .. } => ControlCursor::Text,
                    _ => ControlCursor::Pointer,
                };
                assert_eq!(rest.cursor, expected_cursor, "{label} {kind:?}");
                assert_eq!(hover.cursor, expected_cursor, "{label} {kind:?}");
                assert_eq!(pressed.cursor, expected_cursor, "{label} {kind:?}");
                assert_eq!(focused.cursor, expected_cursor, "{label} {kind:?}");
                assert_eq!(
                    disabled.cursor,
                    ControlCursor::Default,
                    "{label} {kind:?}: disabled controls must use Default cursor"
                );

                // Focus ring contrast >= 3.0:1 against the surface behind it.
                let backing = surface_for(colors, kind, selected);
                let ring = focused.focus_ring.unwrap();
                let ring_bg = match kind {
                    ControlKind::Button(ButtonVariant::Tab) if selected => rest.fill,
                    _ => backing,
                };
                let ring_contrast = contrast_ratio(ring.color, ring_bg);
                assert!(
                    ring_contrast >= 3.0,
                    "{label} {kind:?} selected={selected}: focus ring contrast {ring_contrast:.2} < 3.0"
                );
                if matches!(
                    kind,
                    ControlKind::ActionChip(ActionChipKind::Swatch) | ControlKind::Switch { .. }
                ) {
                    assert!(
                        !ring.inset && (ring.outset_gap - 2.0).abs() < 0.01,
                        "{label} {kind:?}: focus ring must stand outside with a 2pt gap"
                    );
                }

                // Text / thumb ink contrast >= 4.5:1 across Rest, Hover, Pressed, Focused
                // (excluding Avatar / Swatch which render artwork/preview inside the frame,
                // and Switch::off whose thumb sits over a neutral track evaluated at >= 3.0:1).
                let min_contrast = match kind {
                    ControlKind::Avatar | ControlKind::ActionChip(ActionChipKind::Swatch) => {
                        continue;
                    }
                    ControlKind::Switch { on: false } => 3.0,
                    _ => 4.5,
                };
                for (state_name, resolved) in [
                    ("Rest", rest),
                    ("Hover", hover),
                    ("Pressed", pressed),
                    ("Focused", focused),
                ] {
                    let effective_bg = composite_over(backing, resolved.fill);
                    let effective_ink = composite_over(effective_bg, resolved.ink);
                    let ratio = contrast_ratio(effective_ink, effective_bg);
                    assert!(
                        ratio >= min_contrast,
                        "{label} {kind:?} selected={selected} {state_name}: ink contrast {ratio:.2} < {min_contrast}"
                    );
                }
            }
        }
    }
}
