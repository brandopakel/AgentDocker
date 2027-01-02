//! The line. The same ink, rules, type and signal colours on every screen.
//! A line has a colour and a contrasting label. A standing always has a word.
use iced::{Border, Color, Font, Theme, color, widget::container};

/// Keycaps, checkboxes, menu items.
pub const RADIUS_XS: f32 = 4.0;
/// Buttons, inputs, tooltips, rows, small tiles.
pub const RADIUS_SM: f32 = 6.0;
/// Menus, segmented tracks, rail rows, icon tiles.
pub const RADIUS_MD: f32 = 8.0;
/// Cards and panels.
pub const RADIUS_LG: f32 = 10.0;

pub const FACES: [&[u8]; 4] = [
    include_bytes!("../fonts/Overpass-SemiBold.ttf"),
    include_bytes!("../fonts/Overpass-ExtraBold.ttf"),
    include_bytes!("../fonts/OverpassMono-Medium.ttf"),
    include_bytes!("../fonts/OverpassMono-Bold.ttf"),
];
pub const UI: Font = Font {
    weight: iced::font::Weight::Semibold,
    ..Font::with_name("Overpass")
};
pub const HEADING: Font = Font {
    weight: iced::font::Weight::ExtraBold,
    ..UI
};
pub const MONO: Font = Font {
    weight: iced::font::Weight::Medium,
    ..Font::with_name("Overpass Mono")
};
pub const MONO_BOLD: Font = Font {
    weight: iced::font::Weight::Bold,
    ..MONO
};

pub const LISTENING: Color = color!(0x8a8a85);
pub const INK: Color = color!(0x111111);
const PAPER: Color = color!(0xf2f1ec);
const ALARM: Color = color!(0xd4002a);
const SIGNAL_RED: Color = color!(0xff4b3e);
const SIGNAL_AMBER: Color = color!(0xffb000);
const SIGNAL_GREEN: Color = color!(0x2bd67b);
/// Signal housing lights in order, followed by the unlit colour.
pub const LAMPS: [Color; 4] = [SIGNAL_RED, SIGNAL_AMBER, SIGNAL_GREEN, color!(0x3a3a3a)];
/// Normal, alarm and cancelled lettering on black tiles.
pub const DARK_LETTERS: [Color; 3] = [PAPER, color!(0xff8a7a), color!(0xa8a8a8)];

/// Blue, green, purple, teal, magenta, orange. Neither done nor alarm is
/// part of the cycle.
const LIGHT_LINES: [Color; 6] = [
    color!(0x0057b8),
    color!(0x00783a),
    color!(0x6f2c91),
    color!(0x00727a),
    color!(0xb5127a),
    color!(0xe87200),
];
const DARK_LINES: [Color; 6] = [
    color!(0x4d9bff),
    color!(0x35c27a),
    color!(0xb58cf0),
    color!(0x2fc4cc),
    color!(0xf06cb8),
    color!(0xff9a3d),
];

/// How a state's chip is coloured: core's five tones, which say which
/// tone a state has for the terminal as well; the colours are this file's.
pub use agentdocker_core::Tone;

#[derive(Clone, Copy)]
pub struct Colors {
    pub dark: bool,
    /// The window ground behind everything.
    pub ground: Color,
    /// The navigation rail.
    pub sidebar: Color,
    /// A raised surface: cards, list panels, inputs.
    pub card: Color,
    /// Secondary-button fill, segmented tracks, keycaps and icon tiles.
    pub raised: Color,
    /// Menus, popovers and tooltips: the one surface above a card.
    pub overlay: Color,
    pub text: Color,
    pub muted: Color,
    /// Eyebrows and tertiary detail.
    pub faint: Color,
    /// Card borders and row rules.
    pub line: Color,
    /// Inputs, outline buttons and unchecked controls.
    pub line_strong: Color,
    /// The signal: new to you, active, focus.
    pub accent: Color,
    /// A signal-filled control under the pointer.
    pub accent_hover: Color,
    /// Tinted ground behind a signal.
    pub accent_soft: Color,
    /// Ink on `accent_soft`.
    pub accent_ink: Color,
    /// The one primary action's fill: ink.
    pub primary: Color,
    /// The primary action under the pointer.
    pub primary_hover: Color,
    /// The label on `primary`.
    pub on_primary: Color,
    pub done: Color,
    pub cyan: Color,
    pub green: Color,
    pub amber: Color,
    pub red: Color,
    /// The fill of an armed destructive action; white reads on it.
    pub danger: Color,
}

impl Colors {
    pub fn new(dark: bool) -> Self {
        Self::with_accent(dark, Self::route(dark, 0).0)
    }

    /// Derive the full colour table for `dark` with a chosen `accent`, ensuring
    /// `accent_ink` holds at least 4.5:1 contrast on both `card` and `accent_soft`.
    pub fn with_accent(dark: bool, accent: Color) -> Self {
        let ground = if dark {
            color!(0x16171a)
        } else {
            color!(0xf4f4f1)
        };
        let text = if dark { PAPER } else { INK };
        let muted = if dark {
            color!(0xa3a29b)
        } else {
            color!(0x55554f)
        };
        let line = if dark {
            color!(0x3a3b40)
        } else {
            color!(0xc9c9c4)
        };
        let raised = if dark {
            color!(0x202226)
        } else {
            color!(0xeaeae5)
        };
        let green = Self::route(dark, 1).0;
        let teal = Self::route(dark, 3).0;
        let card = if dark { ground } else { Color::WHITE };
        let accent_soft = mix(ground, accent, 0.08);
        let mut accent_ink = mix(accent, text, 0.25);
        for step in [0.35, 0.50, 0.65, 0.80, 1.0] {
            if crate::control_state::contrast_ratio(accent_ink, card) >= 4.5
                && crate::control_state::contrast_ratio(accent_ink, accent_soft) >= 4.5
            {
                break;
            }
            accent_ink = mix(accent, text, step);
        }
        Self {
            dark,
            ground,
            text,
            muted,
            faint: muted,
            line,
            raised,
            sidebar: ground,
            card,
            overlay: if dark { raised } else { Color::WHITE },
            line_strong: mix(line, text, 0.25),
            accent,
            accent_hover: mix(accent, text, 0.15),
            accent_soft,
            accent_ink,
            primary: text,
            primary_hover: mix(text, ground, 0.15),
            on_primary: ground,
            done: if dark { color!(0x8c8b85) } else { muted },
            cyan: teal,
            green,
            amber: if dark { SIGNAL_AMBER } else { color!(0x94590f) },
            red: if dark { LAMPS[0] } else { ALARM },
            danger: ALARM,
        }
    }

    pub fn header(self) -> (Color, Color) {
        if self.dark {
            (Color::BLACK, DARK_LETTERS[0])
        } else {
            (INK, Color::WHITE)
        }
    }

    pub fn tab(self, selected: bool) -> (Color, Color) {
        let (black, white) = self.header();
        if selected {
            (white, INK)
        } else {
            (black, white)
        }
    }

    /// Every accent colour defined by the theme for `dark`, iterated directly by
    /// the control-state contrast gate so any new accent added here is tested
    /// automatically.
    #[cfg(test)]
    pub const fn accents(dark: bool) -> &'static [Color] {
        if dark { &DARK_LINES } else { &LIGHT_LINES }
    }

    /// The pigments used together in the map and its renderer sample.
    pub fn route(dark: bool, index: usize) -> (Color, Color) {
        let lines = if dark { DARK_LINES } else { LIGHT_LINES };
        let i = index % lines.len();
        (lines[i], if dark || i == 5 { INK } else { Color::WHITE })
    }

    /// The roles for whatever theme a style closure was handed.
    pub fn of(theme: &Theme) -> Self {
        Self::new(theme.palette().background.r < 0.5)
    }

    /// The sidebar shares the page ground and its hover colour.
    pub fn rail(self) -> Self {
        Self {
            ground: self.sidebar,
            card: self.sidebar,
            ..self
        }
    }

    pub fn theme(self) -> Theme {
        Theme::custom(
            "agentdocker",
            iced::theme::Palette {
                background: self.ground,
                text: self.text,
                primary: self.accent,
                success: self.green,
                warning: self.amber,
                danger: self.red,
            },
        )
    }

    /// A flat surface with an optional hairline.
    pub fn surface(self, background: Color, bordered: bool) -> container::Style {
        container::Style {
            background: Some(background.into()),
            text_color: Some(self.text),
            border: Border {
                color: self.line,
                width: if bordered { 1.0 } else { 0.0 },
                radius: RADIUS_LG.into(),
            },
            ..Default::default()
        }
    }

    /// A menu, popover or tooltip: the overlay surface with the one small
    /// shadow the renderer can afford (a few hundred pixels, not a card).
    pub fn overlay_style(self) -> container::Style {
        container::Style {
            background: Some(self.overlay.into()),
            text_color: Some(self.text),
            border: Border {
                color: if self.dark {
                    self.line_strong
                } else {
                    self.line
                },
                width: 1.0,
                radius: RADIUS_MD.into(),
            },
            shadow: iced::Shadow {
                color: Color::from_rgba8(8, 12, 20, if self.dark { 0.35 } else { 0.12 }),
                offset: iced::Vector::new(0.0, 2.0),
                blur_radius: 8.0,
            },
            ..Default::default()
        }
    }

    /// A dialog or the command palette: the overlay surface without the
    /// menu's shadow. These are large, and tiny-skia evaluates a blurred
    /// shadow over every pixel it covers on every frame; the scrim behind
    /// them does the lifting instead.
    pub fn dialog_style(self) -> container::Style {
        container::Style {
            shadow: iced::Shadow::default(),
            border: Border {
                radius: (RADIUS_LG + 2.0).into(),
                ..self.overlay_style().border
            },
            ..self.overlay_style()
        }
    }

    /// A small square tile behind a glyph or a keycap: raised fill and a
    /// hairline.
    pub fn tile(self, radius: f32) -> container::Style {
        container::Style {
            background: Some(self.raised.into()),
            text_color: Some(self.muted),
            border: Border {
                color: self.line,
                width: 1.0,
                radius: radius.into(),
            },
            ..Default::default()
        }
    }

    /// A card: raised surface and hairline. No blurred shadow: tiny-skia
    /// evaluates a shadow per pixel over the whole quad on every frame and
    /// allocates for it, which with a hundred session rows in light mode
    /// cost gigabytes and a third of a core (measured 2026-09-10). Depth
    /// on large surfaces comes from the tint and the hairline instead.
    pub fn card_style(self) -> container::Style {
        self.surface(self.card, true)
    }

    /// An inline notice in a tone: a faint wash of the tone and a hairline
    /// of it, so it reads as a note rather than as another card.
    pub fn attention_style(self, tint: Color) -> container::Style {
        container::Style {
            background: Some(mix(self.card, tint, if self.dark { 0.08 } else { 0.06 }).into()),
            text_color: Some(self.text),
            border: Border {
                color: alpha(tint, if self.dark { 0.40 } else { 0.35 }),
                width: 1.0,
                radius: RADIUS_MD.into(),
            },
            ..Default::default()
        }
    }

    /// A state's chip: a wash of its tone behind its word, and the word in
    /// the tone deepened towards the text, so it carries 4.5:1 on its own
    /// wash over every surface it sits on (the test below). Neutral is a
    /// wash of the ink with the muted ink, the count chip's look.
    pub fn chip(self, tone: Tone) -> (Color, Color) {
        let hue = match tone {
            Tone::Neutral => return (alpha(self.text, 0.07), self.muted),
            Tone::Positive => {
                if self.dark {
                    SIGNAL_GREEN
                } else {
                    self.green
                }
            }
            Tone::Attention => self.amber,
            Tone::Alert => self.red,
            Tone::Info => self.accent,
        };
        (alpha(hue, 0.13), mix(hue, self.text, 0.35))
    }

    /// A small rounded label: counts and kinds, and every state's chip.
    pub fn pill(self, background: Color, ink: Color) -> container::Style {
        container::Style {
            background: Some(background.into()),
            text_color: Some(ink),
            border: Border {
                radius: RADIUS_SM.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A one-pixel rule.
    pub fn rule(self) -> container::Style {
        container::Style {
            background: Some(self.line.into()),
            ..Default::default()
        }
    }

    /// A filled circle.
    pub fn dot(self, fill: Color) -> container::Style {
        container::Style {
            background: Some(fill.into()),
            border: Border {
                radius: 999.0.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }
}

/// A project's own colour: a tint to sit behind its monogram and an ink
/// to draw the letter in. The hue is a hash of the project's identity, so
/// the same repository looks the same on every machine and in both
/// themes, and nothing has to be chosen or stored. Saturation and
/// lightness are fixed per theme so every tint carries the ink at 4.5:1.
pub fn identity(seed: &str, dark: bool) -> (Color, Color) {
    // FNV-1a: cheap, stable, and spread well enough for a hue wheel.
    let mut hash: u32 = 0x811c_9dc5;
    for byte in seed.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    // Twelve stops rather than a continuous wheel: neighbouring projects
    // land on visibly different hues instead of two near-identical blues.
    let hue = f32::from((hash % 12) as u8) * 30.0 + 15.0;
    if dark {
        (hsl(hue, 0.42, 0.26), hsl(hue, 0.70, 0.84))
    } else {
        (hsl(hue, 0.60, 0.90), hsl(hue, 0.65, 0.28))
    }
}

/// A role's colour: a tint for its chip and an ink for its name, at the
/// project marks' saturation and lightness, so each of the eight carries
/// its ink at 4.5:1 in both themes.
pub fn role_tone(color: agentdocker_core::RoleColor, dark: bool) -> (Color, Color) {
    use agentdocker_core::RoleColor as R;
    let hue = match color {
        R::Red => 2.0,
        R::Orange => 28.0,
        R::Yellow => 50.0,
        R::Green => 140.0,
        R::Cyan => 188.0,
        R::Blue => 218.0,
        R::Purple => 268.0,
        R::Pink => 328.0,
    };
    if dark {
        (hsl(hue, 0.42, 0.26), hsl(hue, 0.70, 0.84))
    } else {
        (hsl(hue, 0.60, 0.90), hsl(hue, 0.65, 0.28))
    }
}

/// HSL to sRGB, hue in degrees.
fn hsl(hue: f32, saturation: f32, lightness: f32) -> Color {
    let c = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let h = (hue.rem_euclid(360.0)) / 60.0;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as u8 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = lightness - c / 2.0;
    Color::from_rgb(r + m, g + m, b + m)
}

/// `color` at `a` opacity.
pub fn alpha(color: Color, a: f32) -> Color {
    Color { a, ..color }
}

/// `t` of the way from `from` to `to`.
pub fn mix(from: Color, to: Color, t: f32) -> Color {
    Color {
        r: from.r + (to.r - from.r) * t,
        g: from.g + (to.g - from.g) * t,
        b: from.b + (to.b - from.b) * t,
        a: from.a + (to.a - from.a) * t,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linear(channel: f32) -> f32 {
        if channel <= 0.03928 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    }
    /// WCAG relative luminance.
    fn luma(c: Color) -> f32 {
        0.2126 * linear(c.r) + 0.7152 * linear(c.g) + 0.0722 * linear(c.b)
    }
    fn contrast(a: Color, b: Color) -> f32 {
        let (l1, l2) = (luma(a) + 0.05, luma(b) + 0.05);
        l1.max(l2) / l1.min(l2)
    }

    #[test]
    fn line_labels_and_header_controls_carry_their_ink() {
        for dark in [false, true] {
            let c = Colors::new(dark);
            for index in 0..6 {
                let (fill, ink) = Colors::route(dark, index);
                assert_ne!(fill, c.red);
                assert!(contrast(ink, fill) >= 4.5, "line {index}, dark={dark}");
                if dark {
                    assert!(contrast(fill, c.ground) >= 6.3);
                    assert_eq!(ink, INK);
                }
            }
            for (fill, ink) in [c.header(), c.tab(true), c.tab(false)] {
                assert!(contrast(fill, ink) > 16.);
            }
            assert!(contrast(c.overlay, c.text) >= 4.5);
            assert!(contrast(c.red, c.overlay) >= 4.5);
            assert!(contrast(c.done, c.ground) >= 4.5);
            assert!(contrast(c.red, c.ground) >= 4.5);
            assert!(contrast(LISTENING, c.ground) >= 3.);
        }
    }

    #[test]
    fn dark_signs_and_rules_keep_their_contrast() {
        let c = Colors::new(true);
        let black = c.header().0;
        for letter in DARK_LETTERS {
            assert!(contrast(letter, black) >= 7.5);
        }
        for lamp in &LAMPS[..3] {
            assert!(contrast(*lamp, black) >= 6.);
        }
        for fill in [c.done, c.red] {
            assert!(contrast(INK, fill) >= 5.5);
        }
        assert!(contrast(c.text, c.ground) >= 15.8);
        assert!(contrast(c.muted, c.ground) >= 6.9);
        assert!(contrast(LISTENING, c.ground) >= 5.);
        // Unlit lamps and dividers are deliberately subdued, never text.
        assert!(contrast(LAMPS[3], black) >= 1.8);
        assert!(contrast(c.line, c.ground) >= 1.59);
        assert!(contrast(c.line, black) >= 1.8);
        assert!(contrast(c.raised, c.ground) >= 1.1);
    }

    #[test]
    fn every_role_colour_carries_its_name_and_stays_its_own() {
        for dark in [false, true] {
            let mut tints = std::collections::BTreeSet::new();
            for color in agentdocker_core::RoleColor::ALL {
                let (tint, ink) = role_tone(color, dark);
                assert!(
                    contrast(ink, tint) >= 4.5,
                    "{color:?}, dark={dark}: {}",
                    contrast(ink, tint)
                );
                tints.insert(format!("{:.3},{:.3},{:.3}", tint.r, tint.g, tint.b));
            }
            assert_eq!(tints.len(), 8, "eight distinct tints, dark={dark}");
        }
    }

    #[test]
    fn text_roles_stay_legible_on_every_surface() {
        for dark in [false, true] {
            let c = Colors::new(dark);
            // The rail is checked on its own step and selection washes.
            let rail = c.rail();
            for (roles, ground, place) in [
                (c, c.ground, "ground"),
                (c, c.card, "card"),
                (c, c.raised, "raised"),
                (c, c.overlay, "overlay"),
                (rail, rail.ground, "rail"),
                (rail, rail.raised, "selected rail row"),
            ] {
                assert!(
                    contrast(roles.text, ground) > 7.0,
                    "text on {place}, dark={dark}"
                );
                assert!(
                    contrast(roles.muted, ground) >= 4.5,
                    "muted on {place}, dark={dark}: {}",
                    contrast(roles.muted, ground)
                );
                assert!(
                    contrast(roles.faint, ground) >= 4.5,
                    "faint on {place}, dark={dark}: {}",
                    contrast(roles.faint, ground)
                );
            }
            assert_eq!(rail.ground, c.sidebar, "the rail is the sidebar colour");
            assert!(
                contrast(c.accent_ink, c.accent_soft) >= 4.5,
                "selected ink, dark={dark}"
            );
            for fill in [c.primary, c.primary_hover] {
                assert!(
                    contrast(c.on_primary, fill) >= 4.5,
                    "label on the primary action, dark={dark}: {}",
                    contrast(c.on_primary, fill)
                );
            }
            assert!(
                contrast(Color::WHITE, c.danger) >= 4.5,
                "white label on an armed destructive action, dark={dark}"
            );
            for tone in [c.green, c.amber, c.red] {
                assert!(
                    contrast(tone, c.card) >= 4.5,
                    "status word on a card, dark={dark}: {}",
                    contrast(tone, c.card)
                );
            }
        }
    }

    /// `over` with `wash` laid on it.
    fn over(ground: Color, wash: Color) -> Color {
        mix(ground, Color { a: 1.0, ..wash }, wash.a)
    }

    /// A chip's word reads at 4.5:1 on its own wash, wherever the chip
    /// sits: a card, the page, a raised step, the rail and its selected
    /// row, a selected list row, a tooltip. The tones stay told apart.
    #[test]
    fn every_chip_carries_its_word_on_every_surface() {
        let tones = [
            Tone::Neutral,
            Tone::Positive,
            Tone::Attention,
            Tone::Alert,
            Tone::Info,
        ];
        for dark in [false, true] {
            let c = Colors::new(dark);
            let rail = c.rail();
            for tone in tones {
                for (roles, ground, place) in [
                    (c, c.card, "card"),
                    (c, c.ground, "ground"),
                    (c, c.raised, "raised"),
                    (c, c.overlay, "overlay"),
                    (c, c.accent_soft, "selected row"),
                    (rail, rail.ground, "rail"),
                    (rail, rail.raised, "selected rail row"),
                ] {
                    let (wash, ink) = roles.chip(tone);
                    let shown = contrast(ink, over(ground, wash));
                    assert!(shown >= 4.5, "{tone:?} on {place}, dark={dark}: {shown}");
                }
            }
            let inks: std::collections::BTreeSet<String> = tones
                .iter()
                .map(|t| {
                    let ink = c.chip(*t).1;
                    format!("{:.3},{:.3},{:.3}", ink.r, ink.g, ink.b)
                })
                .collect();
            assert_eq!(inks.len(), tones.len(), "five inks, dark={dark}");
        }
    }

    #[test]
    fn the_theme_is_told_apart_from_its_palette() {
        for dark in [false, true] {
            assert_eq!(Colors::of(&Colors::new(dark).theme()).dark, dark);
        }
    }

    #[test]
    fn every_project_identity_carries_its_ink() {
        let seeds = [
            "AgentDocker",
            "lumen",
            "7d0e1c2b3a4f5e6d7c8b9a0f1e2d3c4b5a697887",
            "/Users/me/src/tools",
            "",
        ];
        for dark in [false, true] {
            for seed in seeds {
                let (tint, ink) = identity(seed, dark);
                assert!(
                    contrast(ink, tint) >= 4.5,
                    "ink on tint for {seed:?}, dark={dark}: {}",
                    contrast(ink, tint)
                );
                assert_eq!(identity(seed, dark), (tint, ink), "stable for {seed:?}");
            }
            // Exhaust the wheel: every stop must carry its ink, not just
            // the ones these seeds happen to land on.
            let mut hues = std::collections::BTreeSet::new();
            for n in 0..200u32 {
                let (tint, ink) = identity(&n.to_string(), dark);
                assert!(contrast(ink, tint) >= 4.5, "stop for seed {n}, dark={dark}");
                hues.insert(format!("{:.3},{:.3},{:.3}", tint.r, tint.g, tint.b));
            }
            assert_eq!(hues.len(), 12, "twelve distinct stops, dark={dark}");
        }
        assert_ne!(identity("AgentDocker", false).0, identity("lumen", false).0);
    }

    #[test]
    fn hsl_reaches_the_primaries() {
        let red = hsl(0.0, 1.0, 0.5);
        assert!((red.r - 1.0).abs() < 1e-6 && red.g.abs() < 1e-6 && red.b.abs() < 1e-6);
        let green = hsl(120.0, 1.0, 0.5);
        assert!(green.r.abs() < 1e-6 && (green.g - 1.0).abs() < 1e-6);
        let grey = hsl(200.0, 0.0, 0.5);
        assert!((grey.r - 0.5).abs() < 1e-6 && (grey.b - 0.5).abs() < 1e-6);
    }

    #[test]
    fn mixing_moves_towards_the_target() {
        let half = mix(Color::BLACK, Color::WHITE, 0.5);
        assert!((half.r - 0.5).abs() < 1e-6 && (half.g - 0.5).abs() < 1e-6);
        assert_eq!(alpha(Color::WHITE, 0.3).a, 0.3);
    }
}
