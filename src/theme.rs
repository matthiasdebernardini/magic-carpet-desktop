//! Nocturne: the one place that decides colour, radius, and border.
//!
//! `ui.rs` never writes a hex value. It picks a name from here, so a token
//! change lands everywhere at once and a payment state always looks the same
//! whether it is drawn on a bounty card or in the payments table.

use iced::widget::{button, checkbox, container, rule, text_input, toggler};
use iced::{Background, Border, Color, Shadow, Theme, Vector, border};

// ---------------------------------------------------------------- tokens

pub const BG: Color = Color::from_rgb8(0x16, 0x18, 0x26);
pub const SURFACE: Color = Color::from_rgb8(0x23, 0x25, 0x32);
pub const TEXT: Color = Color::from_rgb8(0xE9, 0xE9, 0xED);
/// The text colour at 16%. Every hairline in the app is this.
pub const DIVIDER: Color = Color::from_rgba8(0xE9, 0xE9, 0xED, 0.16);

pub const NEUTRAL_300: Color = Color::from_rgb8(0xCF, 0xD3, 0xE5);
pub const NEUTRAL_400: Color = Color::from_rgb8(0xB2, 0xB6, 0xCA);
pub const NEUTRAL_500: Color = Color::from_rgb8(0x93, 0x97, 0xAB);
pub const NEUTRAL_600: Color = Color::from_rgb8(0x75, 0x79, 0x8C);
pub const NEUTRAL_700: Color = Color::from_rgb8(0x59, 0x5D, 0x6C);
pub const NEUTRAL_800: Color = Color::from_rgb8(0x3F, 0x42, 0x4D);

pub const ACCENT: Color = Color::from_rgb8(0x91, 0x84, 0xD9);
pub const ACCENT_200: Color = Color::from_rgb8(0xE7, 0xE5, 0xFE);
pub const ACCENT_300: Color = Color::from_rgb8(0xD2, 0xCE, 0xFD);
pub const ACCENT_400: Color = Color::from_rgb8(0xB5, 0xAB, 0xFC);
pub const ACCENT_700: Color = Color::from_rgb8(0x5D, 0x52, 0x94);
pub const ACCENT_800: Color = Color::from_rgb8(0x42, 0x3A, 0x6A);

pub const OK: Color = Color::from_rgb8(0x7F, 0xC7, 0xA5);
pub const OK_TEXT: Color = Color::from_rgb8(0xAE, 0xDC, 0xC4);
pub const DONE_FILL: Color = Color::from_rgb8(0x24, 0x41, 0x3A);
pub const WARN: Color = Color::from_rgb8(0xD8, 0xBA, 0x82);
pub const WARN_TEXT: Color = Color::from_rgb8(0xE5, 0xCF, 0x9E);
pub const BAD: Color = Color::from_rgb8(0xD9, 0x8F, 0x8F);
pub const BAD_TEXT: Color = Color::from_rgb8(0xE2, 0xA5, 0xA5);

/// Radius for controls and cards. Chips use 6.
const R: f32 = 8.0;
const R_CHIP: f32 = 6.0;

/// Same colour, different alpha. `Color::scale_alpha` multiplies; this sets.
const fn a(c: Color, alpha: f32) -> Color {
    Color {
        r: c.r,
        g: c.g,
        b: c.b,
        a: alpha,
    }
}

/// The theme every screen is drawn with.
pub fn nocturne() -> Theme {
    Theme::custom(
        "Nocturne",
        iced::theme::Palette {
            background: BG,
            text: TEXT,
            primary: ACCENT,
            success: OK,
            danger: BAD,
            warning: WARN,
        },
    )
}

// --------------------------------------------------------------- surfaces

/// A bounty card: surface, hairline border, radius 8.
pub fn card(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(SURFACE)),
        border: Border {
            color: DIVIDER,
            width: 1.0,
            radius: R.into(),
        },
        ..container::Style::default()
    }
}

/// A quiet block of surface with no border: the note and the limits box.
pub fn panel(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(SURFACE)),
        border: border::rounded(R),
        ..container::Style::default()
    }
}

/// The kill-switch box. Armed, it glows accent; off, it recedes.
pub fn arm_box(on: bool) -> impl Fn(&Theme) -> container::Style {
    move |_theme| container::Style {
        background: Some(Background::Color(if on {
            a(ACCENT, 0.08)
        } else {
            SURFACE
        })),
        border: Border {
            color: if on { ACCENT } else { NEUTRAL_800 },
            width: 1.0,
            radius: R.into(),
        },
        ..container::Style::default()
    }
}

/// The segmented control's outer frame.
pub fn segment_group(_theme: &Theme) -> container::Style {
    container::Style {
        border: Border {
            color: DIVIDER,
            width: 1.0,
            radius: R.into(),
        },
        ..container::Style::default()
    }
}

/// The 7px status light. Lit, it carries a soft accent halo.
pub fn dot(on: bool) -> impl Fn(&Theme) -> container::Style {
    move |_theme| container::Style {
        background: Some(Background::Color(if on { ACCENT } else { NEUTRAL_500 })),
        border: border::rounded(99),
        shadow: if on {
            Shadow {
                color: a(ACCENT, 0.55),
                offset: Vector::new(0.0, 0.0),
                blur_radius: 6.0,
            }
        } else {
            Shadow::default()
        },
        ..container::Style::default()
    }
}

/// One bar of the onboarding step indicator.
pub fn step_bar(done: bool) -> impl Fn(&Theme) -> container::Style {
    move |_theme| container::Style {
        background: Some(Background::Color(if done { ACCENT } else { ACCENT_800 })),
        border: border::rounded(2),
        ..container::Style::default()
    }
}

// ------------------------------------------------------------------ chips

/// Every payment state the app can show, and nothing else. The mapping from a
/// `PayState` or a server string to one of these lives in `ui.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chip {
    /// Money is owed and the app means to send it.
    Payable,
    /// Paid. A preimage exists.
    Ok,
    /// Paid and receipted, or otherwise finished.
    Done,
    /// Paid but the receipt never came.
    Warn,
    /// Refused, failed, or blocked.
    Bad,
    /// In flight, or simply off.
    Muted,
    /// A bounty still taking claims.
    Open,
}

pub fn chip(kind: Chip) -> impl Fn(&Theme) -> container::Style {
    move |_theme| {
        let (fill, ink, edge) = match kind {
            Chip::Payable => (a(ACCENT, 0.16), ACCENT_200, a(ACCENT, 0.5)),
            Chip::Ok => (a(OK, 0.12), OK_TEXT, Color::TRANSPARENT),
            Chip::Done => (DONE_FILL, OK_TEXT, Color::TRANSPARENT),
            Chip::Warn => (a(WARN, 0.11), WARN_TEXT, Color::TRANSPARENT),
            Chip::Bad => (a(BAD, 0.12), BAD_TEXT, Color::TRANSPARENT),
            Chip::Muted => (Color::TRANSPARENT, NEUTRAL_500, NEUTRAL_800),
            Chip::Open => (Color::TRANSPARENT, ACCENT_300, a(ACCENT, 0.45)),
        };
        container::Style {
            text_color: Some(ink),
            background: Some(Background::Color(fill)),
            border: Border {
                color: edge,
                width: if edge == Color::TRANSPARENT { 0.0 } else { 1.0 },
                radius: R_CHIP.into(),
            },
            ..container::Style::default()
        }
    }
}

// ---------------------------------------------------------------- buttons

fn outlined(edge: Color, ink: Color, wash: Color, status: button::Status) -> button::Style {
    let (fill, ink, edge) = match status {
        button::Status::Active => (Color::TRANSPARENT, ink, edge),
        button::Status::Hovered => (a(wash, 0.12), ink, edge),
        button::Status::Pressed => (a(wash, 0.22), ink, edge),
        button::Status::Disabled => (Color::TRANSPARENT, NEUTRAL_700, a(NEUTRAL_800, 0.7)),
    };
    button::Style {
        background: Some(Background::Color(fill)),
        text_color: ink,
        border: Border {
            color: edge,
            width: if edge == Color::TRANSPARENT { 0.0 } else { 1.0 },
            radius: R.into(),
        },
        ..button::Style::default()
    }
}

/// The action the screen wants you to take. Outlined, never filled, and it
/// brightens up the accent scale as the pointer commits.
pub fn btn_primary(_theme: &Theme, status: button::Status) -> button::Style {
    let (fill, ink, edge) = match status {
        button::Status::Active => (Color::TRANSPARENT, ACCENT, ACCENT),
        button::Status::Hovered => (a(ACCENT, 0.12), ACCENT_400, ACCENT),
        button::Status::Pressed => (a(ACCENT, 0.22), ACCENT_200, ACCENT_400),
        button::Status::Disabled => (Color::TRANSPARENT, NEUTRAL_700, a(NEUTRAL_800, 0.7)),
    };
    button::Style {
        background: Some(Background::Color(fill)),
        text_color: ink,
        border: Border {
            color: edge,
            width: 1.0,
            radius: R.into(),
        },
        ..button::Style::default()
    }
}

pub fn btn_secondary(_theme: &Theme, status: button::Status) -> button::Style {
    outlined(DIVIDER, TEXT, TEXT, status)
}

pub fn btn_ghost(_theme: &Theme, status: button::Status) -> button::Style {
    outlined(Color::TRANSPARENT, ACCENT, ACCENT, status)
}

/// One half of the Bounties / Payments switch.
pub fn btn_segment(selected: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| {
        if selected {
            button::Style {
                background: Some(Background::Color(a(ACCENT, 0.12))),
                text_color: ACCENT_200,
                border: Border {
                    color: a(ACCENT, 0.55),
                    width: 1.0,
                    radius: R_CHIP.into(),
                },
                ..button::Style::default()
            }
        } else {
            button::Style {
                background: Some(Background::Color(match status {
                    button::Status::Hovered | button::Status::Pressed => a(TEXT, 0.06),
                    _ => Color::TRANSPARENT,
                })),
                text_color: NEUTRAL_500,
                border: border::rounded(R_CHIP),
                ..button::Style::default()
            }
        }
    }
}

// ----------------------------------------------------------------- inputs

pub fn input_style(_theme: &Theme, status: text_input::Status) -> text_input::Style {
    let edge = match status {
        text_input::Status::Focused { .. } => ACCENT,
        text_input::Status::Hovered => a(TEXT, 0.28),
        text_input::Status::Disabled => a(TEXT, 0.08),
        text_input::Status::Active => DIVIDER,
    };
    text_input::Style {
        background: Background::Color(SURFACE),
        border: Border {
            color: edge,
            width: 1.0,
            radius: R.into(),
        },
        icon: NEUTRAL_500,
        placeholder: NEUTRAL_600,
        value: TEXT,
        selection: ACCENT_800,
    }
}

/// The kill switch. Armed is accent; off is a neutral outline.
pub fn toggle_style(_theme: &Theme, status: toggler::Status) -> toggler::Style {
    let on = match status {
        toggler::Status::Active { is_toggled }
        | toggler::Status::Hovered { is_toggled }
        | toggler::Status::Disabled { is_toggled } => is_toggled,
    };
    toggler::Style {
        background: Background::Color(if on { ACCENT_700 } else { SURFACE }),
        background_border_width: 1.0,
        background_border_color: if on { ACCENT } else { NEUTRAL_700 },
        foreground: Background::Color(if on { ACCENT_200 } else { NEUTRAL_500 }),
        foreground_border_width: 0.0,
        foreground_border_color: Color::TRANSPARENT,
        text_color: Some(TEXT),
        border_radius: None,
        padding_ratio: 0.2,
    }
}

/// The per-bounty auto-pay opt-in.
pub fn check_style(_theme: &Theme, status: checkbox::Status) -> checkbox::Style {
    let checked = match status {
        checkbox::Status::Active { is_checked }
        | checkbox::Status::Hovered { is_checked }
        | checkbox::Status::Disabled { is_checked } => is_checked,
    };
    checkbox::Style {
        background: Background::Color(if checked {
            a(ACCENT, 0.18)
        } else {
            Color::TRANSPARENT
        }),
        icon_color: ACCENT_200,
        border: Border {
            color: if checked { ACCENT } else { NEUTRAL_700 },
            width: 1.0,
            radius: 5.0.into(),
        },
        text_color: Some(if checked { ACCENT_300 } else { NEUTRAL_500 }),
    }
}

// ------------------------------------------------------------------ rules

pub fn divider_rule(_theme: &Theme) -> rule::Style {
    rule::Style {
        color: DIVIDER,
        radius: 0.0.into(),
        fill_mode: rule::FillMode::Full,
        snap: true,
    }
}
