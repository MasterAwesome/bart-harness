use std::{
    io::{self, Write as _},
    time::{Duration, Instant},
};

use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use ratatui::{
    style::{Color, Style},
    text::Span,
};

const TIMEOUT: Duration = Duration::from_millis(300);
const MAX_REPLY_BYTES: usize = 1024;

type Rgb = (u8, u8, u8);

const SLOTS: [u8; 12] = [1, 2, 3, 4, 5, 6, 9, 10, 11, 12, 13, 14];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ColorMode {
    Mono,
    Ansi,
    TrueColor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Theme {
    pub(super) brand: Color,
    pub(super) brand_alt: Color,
    pub(super) accent: Color,
    pub(super) success: Color,
    pub(super) error: Color,
    pub(super) code: Color,
    pub(super) keyword: Color,
    pub(super) literal: Color,
    pub(super) text: Color,
    pub(super) border: Color,
    pub(super) surface: Color,
    pub(super) surface_hi: Color,
    pub(super) band: Option<Color>,
    pub(super) muted: Option<Color>,
    pub(super) added: Option<Color>,
    pub(super) removed: Option<Color>,
    truecolor: bool,
}

impl Theme {
    pub(super) const DARK: Self = Self::dark_from((20, 20, 24), (228, 224, 218));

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
        band: None,
        muted: None,
        added: None,
        removed: None,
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
        band: None,
        muted: None,
        added: None,
        removed: None,
        truecolor: false,
    };

    const fn dark_from(bg: Rgb, fg: Rgb) -> Self {
        let brand = (232, 168, 124);
        let brand_alt = (218, 132, 162);
        let accent = (138, 188, 224);
        let success = (132, 204, 158);
        let error = (232, 122, 132);
        Self {
            brand: rgb(brand),
            brand_alt: rgb(brand_alt),
            accent: rgb(accent),
            success: rgb(success),
            error: rgb(error),
            code: rgb((148, 202, 218)),
            keyword: rgb((168, 154, 228)),
            literal: rgb((228, 192, 122)),
            text: rgb(fg),
            border: rgb(mix_rgb(bg, fg, 18)),
            surface: rgb(mix_rgb(bg, fg, 6)),
            surface_hi: rgb(mix_rgb(bg, fg, 12)),
            band: Some(rgb(mix_rgb(mix_rgb(bg, fg, 6), brand, 6))),
            muted: Some(rgb(mix_rgb(bg, fg, 48))),
            added: Some(rgb(mix_rgb(bg, success, 15))),
            removed: Some(rgb(mix_rgb(bg, error, 16))),
            truecolor: true,
        }
    }

    pub(super) fn is_truecolor(&self) -> bool {
        self.truecolor
    }

    pub(super) fn muted_color(&self) -> Color {
        self.muted.unwrap_or(self.border)
    }

    pub(super) fn prism(&self, step: usize) -> Color {
        if !self.truecolor {
            return self.brand;
        }
        let stops = [self.brand, self.brand_alt, self.accent, self.success];
        let seg_len = 9usize;
        let cycle = seg_len * stops.len();
        let pos = step % cycle;
        let seg = pos / seg_len;
        let next = (seg + 1) % stops.len();
        lerp_color(stops[seg], stops[next], pos % seg_len, seg_len)
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::DARK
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
) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let count = chars.len();
    if count == 0 {
        return Vec::new();
    }
    let denom = count.saturating_sub(1).max(1);
    chars
        .into_iter()
        .enumerate()
        .map(|(i, ch)| {
            let color = lerp_color(from, to, i, denom);
            Span::styled(ch.to_string(), base.fg(color))
        })
        .collect()
}

pub(super) fn hint_spans(
    items: impl IntoIterator<Item = String>,
    theme: Theme,
    bg: Option<Color>,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let base = bg.map_or_else(Style::new, |color| Style::new().bg(color));
    let sep_style = base.fg(theme.border);
    let key_style = base.fg(theme.text);
    let desc_style = base.fg(theme.muted_color());
    for (index, item) in items.into_iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" · ", sep_style));
        }
        if let Some((key, desc)) = item.split_once(' ') {
            spans.push(Span::styled(key.to_owned(), key_style));
            spans.push(Span::styled(format!(" {desc}"), desc_style));
        } else {
            spans.push(Span::styled(item, key_style));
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
        let fg = self
            .foreground
            .unwrap_or(if light { (32, 30, 28) } else { (228, 224, 218) });
        let pick = |slot: usize, fallback: Rgb| -> Rgb {
            let Some(normal) = self.slots[slot] else {
                return fallback;
            };
            let candidate = if contrast(normal, bg) >= READABLE {
                normal
            } else if let Some(bright) = self.slots[slot + 8]
                && contrast(bright, bg) >= READABLE
            {
                bright
            } else {
                (1..=6)
                    .map(|step| mix_rgb(normal, fg, step * 10))
                    .find(|&candidate| contrast(candidate, bg) >= READABLE)
                    .unwrap_or(fallback)
            };
            let softened = mix_rgb(candidate, fg, 14);
            if contrast(softened, bg) >= READABLE {
                softened
            } else {
                candidate
            }
        };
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
        let brand = pick(3, d_brand);
        let brand_alt = pick(5, d_alt);
        let accent = pick(6, d_accent);
        let success = pick(2, d_success);
        let error = pick(1, d_error);
        let code = pick(6, d_code);
        let keyword = pick(4, d_keyword);
        let literal = pick(3, d_literal);
        let muted = (35..=65)
            .step_by(5)
            .map(|pct| mix_rgb(bg, fg, pct))
            .find(|&candidate| contrast(candidate, bg) >= READABLE)
            .unwrap_or_else(|| mix_rgb(bg, fg, 55));
        let lift = if light { 5 } else { 6 };
        let hi_lift = if light { 10 } else { 12 };
        Theme {
            brand: rgb(brand),
            brand_alt: rgb(brand_alt),
            accent: rgb(accent),
            success: rgb(success),
            error: rgb(error),
            code: rgb(code),
            keyword: rgb(keyword),
            literal: rgb(literal),
            text: rgb(fg),
            border: rgb(mix_rgb(bg, fg, 18)),
            surface: rgb(mix_rgb(bg, fg, lift)),
            surface_hi: rgb(mix_rgb(bg, fg, hi_lift)),
            band: Some(rgb(mix_rgb(mix_rgb(bg, fg, lift), brand, 7))),
            muted: Some(rgb(muted)),
            added: Some(rgb(mix_rgb(bg, success, 14))),
            removed: Some(rgb(mix_rgb(bg, error, 15))),
            truecolor: true,
        }
    }
}

pub(super) fn theme(mode: ColorMode) -> (Theme, Vec<Event>) {
    match mode {
        ColorMode::Mono => (Theme::MONO, Vec::new()),
        ColorMode::Ansi => (Theme::ANSI, Vec::new()),
        ColorMode::TrueColor => {
            let mut pending = Vec::new();
            let theme = query(&mut pending).theme();
            (theme, pending)
        }
    }
}

fn query(pending: &mut Vec<Event>) -> Palette {
    let mut request = b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\".to_vec();
    for slot in SLOTS {
        request.extend(format!("\x1b]4;{slot};?\x1b\\").bytes());
    }
    let mut out = io::stdout();
    if out.write_all(&request).and_then(|()| out.flush()).is_err() {
        return Palette::default();
    }
    let deadline = Instant::now() + TIMEOUT;
    collect(
        pending,
        std::iter::from_fn(|| {
            let left = deadline.checked_duration_since(Instant::now())?;
            event::poll(left).ok()?.then(event::read)?.ok()
        }),
    )
}

fn collect(pending: &mut Vec<Event>, events: impl Iterator<Item = Event>) -> Palette {
    let mut reply = Palette::default();
    let mut candidate = Vec::new();
    let mut bytes = Vec::new();
    for event in events {
        let byte = match &event {
            Event::Key(key)
                if key.modifiers == KeyModifiers::ALT && key.code == KeyCode::Char(']') =>
            {
                Some(b"\x1b]".as_slice())
            }
            Event::Key(key)
                if key.modifiers == KeyModifiers::ALT && key.code == KeyCode::Char('\\') =>
            {
                Some(b"\x1b\\".as_slice())
            }
            Event::Key(key)
                if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('g') =>
            {
                Some(b"\x07".as_slice())
            }
            _ => None,
        };
        if byte == Some(b"\x1b]".as_slice()) {
            pending.append(&mut candidate);
            bytes.clear();
        }
        if candidate.is_empty() && byte != Some(b"\x1b]".as_slice()) {
            pending.push(event);
            continue;
        }
        if let Some(byte) = byte {
            bytes.extend_from_slice(byte);
        } else if let Event::Key(key) = &event
            && let KeyCode::Char(ch) = key.code
            && (key.modifiers.is_empty()
                || (key.modifiers == KeyModifiers::SHIFT && ch.is_ascii_uppercase()))
            && ch.is_ascii()
        {
            bytes.push(u8::try_from(ch).expect("checked ASCII"));
        } else {
            pending.append(&mut candidate);
            pending.push(event);
            bytes.clear();
            continue;
        }
        candidate.push(event);
        if bytes.ends_with(b"\x07") || bytes.ends_with(b"\x1b\\") {
            let palette = parse(&bytes);
            if palette.foreground.is_some()
                || palette.background.is_some()
                || palette.slots.iter().any(Option::is_some)
            {
                reply.foreground = palette.foreground.or(reply.foreground);
                reply.background = palette.background.or(reply.background);
                for (slot, color) in reply.slots.iter_mut().zip(palette.slots) {
                    *slot = color.or(*slot);
                }
                candidate.clear();
                if reply.foreground.is_some()
                    && reply.background.is_some()
                    && SLOTS
                        .iter()
                        .all(|&slot| reply.slots[usize::from(slot)].is_some())
                {
                    break;
                }
            } else {
                pending.append(&mut candidate);
            }
            bytes.clear();
        } else if bytes.len() >= MAX_REPLY_BYTES {
            pending.append(&mut candidate);
            bytes.clear();
        }
    }
    pending.append(&mut candidate);
    reply
}

fn parse(reply: &[u8]) -> Palette {
    let Ok(text) = std::str::from_utf8(reply) else {
        return Palette::default();
    };
    let mut palette = Palette {
        foreground: color(text, "\x1b]10;"),
        background: color(text, "\x1b]11;"),
        ..Palette::default()
    };
    for slot in SLOTS {
        palette.slots[usize::from(slot)] = color(text, &format!("\x1b]4;{slot};"));
    }
    palette
}

fn color(text: &str, prefix: &str) -> Option<Rgb> {
    let start = text.find(prefix)? + prefix.len();
    let value = text[start..].strip_prefix("rgb:")?;
    let end = value.find(['\x07', '\x1b'])?;
    let mut components = value[..end].split('/').map(|hex| {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    #[test]
    fn replies_finish_on_requested_slots_without_eating_keys() {
        let key = |ch, modifiers| Event::Key(KeyEvent::new(KeyCode::Char(ch), modifiers));
        for complete in [false, true] {
            let typed = key('q', KeyModifiers::NONE);
            let mut events = vec![typed.clone()];
            for code in ["10".into(), "11".into()].into_iter().chain(
                SLOTS
                    .into_iter()
                    .take(if complete { 12 } else { 11 })
                    .map(|n| format!("4;{n}")),
            ) {
                events.push(key(']', KeyModifiers::ALT));
                events.extend(
                    format!("{code};rgb:01/02/03")
                        .chars()
                        .map(|c| key(c, KeyModifiers::NONE)),
                );
                events.push(key('g', KeyModifiers::CONTROL));
            }
            events.push(typed.clone());
            let mut events = events.into_iter();
            let mut pending = Vec::new();
            let palette = collect(&mut pending, events.by_ref());
            assert_eq!(palette.slots[14].is_some(), complete);
            assert_eq!(events.len(), usize::from(complete));
            pending.extend(events);
            assert_eq!(pending, [typed.clone(), typed]);
        }
    }
}
