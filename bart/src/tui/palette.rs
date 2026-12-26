use std::{
    io::{self, Write as _},
    time::{Duration, Instant},
};

use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};

const TIMEOUT: Duration = Duration::from_millis(300);

type Rgb = (u8, u8, u8);

const SLOTS: [u8; 12] = [1, 2, 3, 4, 5, 6, 9, 10, 11, 12, 13, 14];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColorMode {
    Mono,
    Ansi,
    TrueColor,
}

impl ColorMode {
    fn detect() -> Self {
        let term = std::env::var("TERM").ok();
        if std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty())
            || term
                .as_deref()
                .is_none_or(|term| term.is_empty() || term == "dumb")
        {
            Self::Mono
        } else if std::env::var("COLORTERM")
            .is_ok_and(|hint| matches!(hint.as_str(), "truecolor" | "24bit"))
            || term.is_some_and(|term| term.ends_with("-direct"))
        {
            Self::TrueColor
        } else {
            Self::Ansi
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Ink {
    Brand,
    BrandAlt,
    Accent,
    Success,
    Error,
    Code,
    Keyword,
    Literal,
    Primary,
    Decoration,
    Secondary,
}

#[derive(Clone, Copy)]
pub(super) enum Surface {
    Base,
    Panel,
    Selected,
    Prompt,
    Added,
    Removed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Theme {
    brand: Color,
    brand_alt: Color,
    accent: Color,
    success: Color,
    error: Color,
    code: Color,
    keyword: Color,
    literal: Color,
    text: Color,
    border: Color,
    surface: Color,
    surface_hi: Color,
    band: Color,
    muted: Color,
    added: Color,
    removed: Color,
    truecolor: bool,
}

impl Theme {
    pub(super) const ANSI: Self = Self {
        brand: Color::Yellow,
        brand_alt: Color::Magenta,
        accent: Color::Cyan,
        success: Color::Green,
        error: Color::Red,
        code: Color::Cyan,
        keyword: Color::Blue,
        literal: Color::Yellow,
        text: Color::Reset,
        border: Color::DarkGray,
        surface: Color::Reset,
        surface_hi: Color::Reset,
        band: Color::Reset,
        muted: Color::Reset,
        added: Color::Reset,
        removed: Color::Reset,
        truecolor: false,
    };

    pub(super) const MONO: Self = Self {
        brand: Color::Reset,
        brand_alt: Color::Reset,
        accent: Color::Reset,
        success: Color::Reset,
        error: Color::Reset,
        code: Color::Reset,
        keyword: Color::Reset,
        literal: Color::Reset,
        text: Color::Reset,
        border: Color::Reset,
        surface: Color::Reset,
        surface_hi: Color::Reset,
        band: Color::Reset,
        muted: Color::Reset,
        added: Color::Reset,
        removed: Color::Reset,
        truecolor: false,
    };

    pub(super) fn is_truecolor(&self) -> bool {
        self.truecolor
    }

    pub(super) fn color(self, ink: Ink) -> Color {
        match ink {
            Ink::Brand => self.brand,
            Ink::BrandAlt => self.brand_alt,
            Ink::Accent => self.accent,
            Ink::Success => self.success,
            Ink::Error => self.error,
            Ink::Code => self.code,
            Ink::Keyword => self.keyword,
            Ink::Literal => self.literal,
            Ink::Primary => self.text,
            Ink::Decoration => self.border,
            Ink::Secondary => self.muted,
        }
    }

    pub(super) fn background(self, surface: Surface) -> Color {
        match surface {
            Surface::Base => Color::Reset,
            Surface::Panel => self.surface,
            Surface::Selected => self.surface_hi,
            Surface::Prompt => self.band,
            Surface::Added => self.added,
            Surface::Removed => self.removed,
        }
    }

    pub(super) fn style(self, ink: Ink) -> Style {
        Style::new().fg(self.color(ink))
    }

    pub(super) fn on(self, ink: Ink, surface: Surface) -> Style {
        self.style(ink).bg(self.background(surface))
    }

    pub(super) fn selection(self) -> Style {
        if self.is_truecolor() {
            Style::new().bg(self.background(Surface::Selected))
        } else {
            self.style(Ink::Primary).reversed()
        }
    }

    const SEGMENT: usize = 9;

    pub(super) fn prism(&self, step: usize) -> Color {
        if !self.truecolor {
            return self.brand;
        }
        let stops = [self.brand, self.brand_alt, self.accent, self.success];
        let seg = step / Self::SEGMENT % stops.len();
        let next = (seg + 1) % stops.len();
        lerp_color(stops[seg], stops[next], step % Self::SEGMENT, Self::SEGMENT)
    }

    pub(super) fn wordmark(
        &self,
        mark: &'static str,
        word: &'static str,
        phase: usize,
    ) -> Line<'static> {
        let from = self.prism(phase);
        let to = self.prism(phase + Self::SEGMENT);
        let mut spans = Vec::with_capacity(2 + mark.len() + word.len());
        for text in [mark, word] {
            spans.push(Span::raw(" "));
            spans.extend(gradient_spans(text, from, to, Style::new().bold()));
        }
        Line::from(spans)
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::ANSI
    }
}

const fn rgb((r, g, b): Rgb) -> Color {
    Color::Rgb(r, g, b)
}

const fn mix_rgb(from: Rgb, to: Rgb, percent: u32) -> Rgb {
    const fn ch(a: u8, b: u8, percent: u32) -> u8 {
        let v = (a as u32 * (100 - percent) + b as u32 * percent + 50) / 100;
        if v > 255 { 255 } else { v as u8 }
    }
    (
        ch(from.0, to.0, percent),
        ch(from.1, to.1, percent),
        ch(from.2, to.2, percent),
    )
}

fn lerp_color(a: Color, b: Color, num: usize, den: usize) -> Color {
    let den = den.max(1);
    let num = num.min(den);
    match (a, b) {
        (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) => {
            let mix = |x: u8, y: u8| {
                let v = (usize::from(x) * (den - num) + usize::from(y) * num + den / 2) / den;
                u8::try_from(v).unwrap_or(u8::MAX)
            };
            Color::Rgb(mix(r1, r2), mix(g1, g2), mix(b1, b2))
        }
        _ => a,
    }
}

pub(super) fn gradient_spans(
    text: &str,
    from: Color,
    to: Color,
    base: Style,
) -> impl Iterator<Item = Span<'_>> {
    let denom = text.chars().count().saturating_sub(1);
    text.char_indices()
        .enumerate()
        .map(move |(i, (start, ch))| {
            let color = lerp_color(from, to, i, denom);
            Span::styled(&text[start..start + ch.len_utf8()], base.fg(color))
        })
}

pub(super) fn hint_spans<'a>(
    items: impl IntoIterator<Item = (&'static str, &'a str)>,
    mut room: usize,
    interruptible: bool,
) -> Vec<Span<'a>> {
    let t = super::theme();
    let mut spans = Vec::new();
    for (key, action) in items {
        let gap = if spans.is_empty() { 0 } else { 3 };
        let width =
            super::text::width(key) + super::text::width(action) + usize::from(!action.is_empty());
        let Some(rest) = room.checked_sub(gap + width) else {
            break;
        };
        room = rest;
        if gap > 0 {
            spans.push(Span::styled(" · ", t.style(Ink::Decoration)));
        }
        let style = if action.is_empty() {
            t.style(Ink::Secondary)
        } else if interruptible && key == "Esc" {
            t.style(Ink::Error).bold()
        } else {
            t.style(Ink::Primary)
        };
        spans.push(Span::styled(key, style));
        if !action.is_empty() {
            spans.push(Span::styled(" ", t.style(Ink::Secondary)));
            spans.push(Span::styled(action, t.style(Ink::Secondary)));
        }
    }
    spans
}

#[derive(Default)]
struct Palette {
    foreground: Option<Rgb>,
    background: Option<Rgb>,
    slots: [Option<Rgb>; 16],
}

const READABLE: f64 = 4.5;
const TEXT_TARGET: f64 = 5.5;
const SECONDARY_TARGET: f64 = 7.0;

fn toward_readable(from: Rgb, to: Rgb, surfaces: &[Rgb], target: f64) -> Rgb {
    (0..=100)
        .map(|step| mix_rgb(from, to, step))
        .find(|&color| {
            surfaces
                .iter()
                .all(|&surface| contrast(color, surface) >= target)
        })
        .unwrap_or(to)
}

fn contrast(a: Rgb, b: Rgb) -> f64 {
    let luminance = |(r, g, b): Rgb| {
        let linear = |channel: u8| {
            let value = f64::from(channel) / 255.0;
            if value <= 0.040_45 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

impl Palette {
    fn theme(&self) -> Theme {
        let Some(bg) = self.background else {
            return Theme::ANSI;
        };
        let luma = 299 * u32::from(bg.0) + 587 * u32::from(bg.1) + 114 * u32::from(bg.2);
        let light = luma >= 128 * 1000;
        let preferred =
            self.foreground
                .unwrap_or(if light { (32, 30, 28) } else { (228, 224, 218) });
        let (black, white) = ((0, 0, 0), (255, 255, 255));
        let strongest = if contrast(white, bg) > contrast(black, bg) {
            white
        } else {
            black
        };
        let target = if contrast(strongest, bg) >= TEXT_TARGET {
            TEXT_TARGET
        } else {
            READABLE
        };
        let fg = toward_readable(preferred, strongest, &[bg], target);
        let (d_brand, d_alt, d_accent, d_success, d_error, d_code, d_keyword, d_literal) = if light
        {
            (
                (182, 92, 46),
                (176, 68, 108),
                (36, 112, 166),
                (34, 134, 86),
                (192, 52, 72),
                (28, 118, 144),
                (96, 76, 186),
                (164, 102, 24),
            )
        } else {
            (
                (232, 168, 124),
                (218, 132, 162),
                (138, 188, 224),
                (132, 204, 158),
                (232, 122, 132),
                (148, 202, 218),
                (168, 154, 228),
                (228, 192, 122),
            )
        };
        let base_pick = |slot: usize, fallback: Rgb| {
            self.slots[slot]
                .filter(|&color| contrast(color, bg) >= READABLE)
                .or_else(|| self.slots[slot + 8].filter(|&color| contrast(color, bg) >= READABLE))
                .or(self.slots[slot])
                .unwrap_or(fallback)
        };
        let wash = |color, amount| {
            let candidate = mix_rgb(bg, color, amount);
            toward_readable(candidate, bg, &[strongest], target)
        };
        let panel = wash(fg, if light { 5 } else { 6 });
        let selected = wash(fg, if light { 10 } else { 12 });
        let band = toward_readable(
            mix_rgb(panel, base_pick(3, d_brand), 7),
            bg,
            &[strongest],
            target,
        );
        let added = wash(base_pick(2, d_success), 14);
        let removed = wash(base_pick(1, d_error), 15);
        let surfaces = [bg, panel, selected, band, added, removed];
        let primary = toward_readable(fg, strongest, &surfaces, target);
        let pick = |slot, fallback| {
            let color = mix_rgb(base_pick(slot, fallback), primary, 14);
            toward_readable(color, primary, &surfaces, READABLE)
        };
        let muted = toward_readable(
            mix_rgb(bg, primary, 35),
            primary,
            &surfaces,
            SECONDARY_TARGET,
        );
        Theme {
            brand: rgb(pick(3, d_brand)),
            brand_alt: rgb(pick(5, d_alt)),
            accent: rgb(pick(6, d_accent)),
            success: rgb(pick(2, d_success)),
            error: rgb(pick(1, d_error)),
            code: rgb(pick(6, d_code)),
            keyword: rgb(pick(4, d_keyword)),
            literal: rgb(pick(3, d_literal)),
            text: rgb(primary),
            border: rgb(mix_rgb(bg, fg, 18)),
            surface: rgb(panel),
            surface_hi: rgb(selected),
            band: rgb(band),
            muted: rgb(muted),
            added: rgb(added),
            removed: rgb(removed),
            truecolor: true,
        }
    }
}

#[derive(Default)]
pub(super) struct Probe {
    until: Option<Instant>,
    palette: Palette,
}

impl Probe {
    pub(super) fn start() -> Option<Self> {
        match ColorMode::detect() {
            ColorMode::Mono => {
                let _ = super::THEME.set(Theme::MONO);
                return None;
            }
            ColorMode::Ansi => return None,
            ColorMode::TrueColor => {}
        }
        let mut request = String::from("\x1b]10;?\x1b\\\x1b]11;?\x1b\\");
        for slot in SLOTS {
            use std::fmt::Write as _;
            let _ = write!(request, "\x1b]4;{slot};?\x1b\\");
        }
        let mut out = io::stdout().lock();
        out.write_all(request.as_bytes())
            .and_then(|()| out.flush())
            .ok()?;
        Some(Self::default())
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.until
    }

    pub(super) fn reply(&mut self, text: &str) {
        let waiting = self.palette.background.is_none();
        self.palette.apply(text);
        if waiting && self.palette.background.is_some() {
            self.until = Some(Instant::now() + TIMEOUT);
        }
        if self.complete() {
            self.until = Some(Instant::now());
        }
    }

    pub(super) fn finish(self) -> Theme {
        self.palette.theme()
    }

    fn complete(&self) -> bool {
        self.palette.background.is_some()
            && self.palette.foreground.is_some()
            && SLOTS
                .iter()
                .all(|&i| self.palette.slots[usize::from(i)].is_some())
    }
}

impl Palette {
    fn apply(&mut self, text: &str) -> Option<()> {
        let (field, value) = text.rsplit_once(";rgb:")?;
        let slot = match field {
            "10" => &mut self.foreground,
            "11" => &mut self.background,
            _ => {
                let index = field.strip_prefix("4;")?.parse::<u8>().ok()?;
                if !SLOTS.contains(&index) {
                    return None;
                }
                self.slots.get_mut(usize::from(index))?
            }
        };
        *slot = Some(color(value)?);
        Some(())
    }
}

fn color(value: &str) -> Option<Rgb> {
    let mut components = value.split('/').map(|hex| {
        let digits = u32::try_from(hex.len())
            .ok()
            .filter(|&n| (1..=4).contains(&n))?;
        if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let value = u32::from_str_radix(hex, 16).ok()?;
        let max = 16u32.pow(digits) - 1;
        u8::try_from((value * 255 + max / 2) / max).ok()
    });
    let rgb = (
        components.next()??,
        components.next()??,
        components.next()??,
    );
    components.next().is_none().then_some(rgb)
}
