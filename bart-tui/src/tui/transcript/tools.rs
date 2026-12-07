use super::{Call, DisplayDiff, Finished, RenderRow, muted};
use crate::tui::text::{self, Clean};
use crate::{
    tool::Status,
    tui::{text::clip_end, theme},
};
use ratatui::{
    style::{Color, Style, Stylize},
    text::{Line, Span},
};
use std::time::Duration;

const MAX_DIFF_ROWS: usize = 12;
const MAX_DIFF_LINE_BYTES: usize = 384;
use crate::tui::SPIN;

pub(super) struct Subject {
    pub(super) name: Clean,
    pub(super) rest: Clean,
}

impl Subject {
    pub(super) fn of(tool: &str, code: &str) -> Self {
        let mut lines = code.lines().map(str::trim).filter(|line| !line.is_empty());
        let first = lines.next().unwrap_or_default();
        let first = &first[..first.floor_char_boundary(first.len().min(500))];
        let suffix = if lines.next().is_some() { " …" } else { "" };
        if tool == "python" {
            Self {
                name: Clean::default(),
                rest: Clean::new(&format!("cell · {first}{suffix}")),
            }
        } else {
            Self {
                name: Clean::new(tool),
                rest: Clean::new(&format!(" {first}{suffix}")),
            }
        }
    }
}

fn summary(output: &str, jobs: &[u32]) -> String {
    let summary = count(output.lines().count());
    if jobs.is_empty() {
        return summary;
    }
    let ids: Vec<String> = jobs.iter().map(u32::to_string).collect();
    format!("{summary} · started job {}", ids.join(", "))
}

fn count(lines: usize) -> String {
    if lines == 1 {
        "1 line".into()
    } else {
        format!("{lines} lines")
    }
}

const RUNNING_SHOWN: usize = 3;

fn live_activities(
    call: &Call,
    live: Option<&crate::tool::Live>,
) -> Option<crate::tool::Activities> {
    call.live
        .zip(live)
        .and_then(|(id, live)| live.activities(id))
}

fn helper_color(name: &str, t: crate::tui::palette::Theme) -> Color {
    match name {
        "run" | "bg_run" => t.literal,
        "read" => t.accent,
        "edit" | "write" => t.brand_alt,
        "mcp" => t.brand,
        "web_search" => t.success,
        _ => t.code,
    }
}

pub(super) fn tools(
    calls: &[Call],
    live: Option<&crate::tool::Live>,
    width: u16,
    tick: usize,
    nested: bool,
) -> Vec<RenderRow> {
    let lead_w = if nested { 4 } else { 0 };
    let mut lines = Vec::new();
    for call in calls {
        let row = |line| RenderRow::detail(line, call.detail);
        let t = theme();
        let (glyph, color, summary, elapsed) = match &call.result {
            None => (
                SPIN[tick % SPIN.len()],
                t.prism(tick),
                "running…".to_owned(),
                Some(Duration::from_secs(call.started.elapsed().as_secs())),
            ),
            Some(Finished {
                output,
                status,
                elapsed,
            }) => {
                let (glyph, color) = match status {
                    Status::Succeeded => ("✓", t.success),
                    Status::Failed => ("✗", t.error),
                };
                (glyph, color, summary(output, &call.jobs), *elapsed)
            }
        };
        let duration = elapsed.map_or_else(String::new, |elapsed| {
            format!("  {:.1}s", elapsed.as_secs_f64())
        });
        let width = usize::from(width);
        let summary = clip_end(&summary, width / 2);
        let right = format!("{summary}{duration}");
        let Subject { name, rest } = &call.subject;
        let room = width.saturating_sub(lead_w + text::width(&right) + 5 + text::width(name));
        let clipped = clip_end(rest, room);
        let left_w = lead_w + text::width(glyph) + 1 + text::width(name) + text::width(&clipped);
        let gap = width
            .saturating_sub(left_w + text::width(&right) + 1)
            .max(2);
        let quiet = muted(Style::new().italic());
        let name_style = if name.is_empty() {
            quiet.bold()
        } else {
            Style::new().fg(helper_color(name, t)).bold()
        };
        let mut spans = Vec::with_capacity(8);
        if nested {
            spans.push(Span::styled("  ↳ ", Style::new().fg(t.border)));
        }
        spans.extend([
            Span::styled(glyph, Style::new().fg(color).bold()),
            Span::raw(" "),
            Span::styled(name.clone(), name_style),
        ]);
        spans.extend(crate::tui::links::clipped(rest, clipped, quiet));
        spans.extend([
            Span::raw(" ".repeat(gap)),
            Span::styled(summary, quiet),
            Span::styled(duration, Style::new().fg(t.muted_color())),
        ]);
        lines.push(row(Line::from(spans)));
        if call.result.is_none()
            && let Some(activities) = live_activities(call, live)
        {
            let running: Vec<_> = activities
                .rows
                .into_iter()
                .filter(|activity| activity.state == crate::tool::LiveState::Running)
                .collect();
            let sub_lead = if nested { "      ↳ " } else { "  ↳ " };
            for activity in running.iter().take(RUNNING_SHOWN) {
                let text = format!("{sub_lead}{}", activity.title);
                lines.push(row(Line::from(crate::tui::links::clipped(
                    &text,
                    clip_end(&text, width),
                    Style::new().fg(t.accent).italic(),
                ))));
            }
            if running.len() > RUNNING_SHOWN {
                lines.push(row(Line::styled(
                    clip_end(
                        &format!("{sub_lead}+{} more running", running.len() - RUNNING_SHOWN),
                        width,
                    ),
                    quiet,
                )));
            }
        }
        lines.extend(
            diff_rows(&call.diffs, "    ")
                .into_iter()
                .map(RenderRow::literal),
        );
    }
    lines
}

pub(super) fn diff_rows(diffs: &[DisplayDiff], prefix: &str) -> Vec<Line<'static>> {
    let t = theme();
    let quiet = muted(Style::new());
    let rows = diffs.iter().flat_map(|diff| {
        std::iter::once((
            crate::tui::links::style(
                Style::new().fg(t.accent).bold(),
                crate::tui::links::file(std::path::Path::new(&*diff.path)),
            ),
            &*diff.path,
            false,
        ))
        .chain(diff.hunks.lines().map(|line| {
            let (style, bar) = diff_style(line);
            (style, line, bar)
        }))
    });
    let mut lines = Vec::new();
    for (style, text, bar) in rows {
        if lines.len() == MAX_DIFF_ROWS || text.len() > MAX_DIFF_LINE_BYTES {
            lines.push(Line::from(vec![
                Span::raw(prefix.to_owned()).dim(),
                Span::styled("… Diff preview shortened · Ctrl+O for details", quiet),
            ]));
            break;
        }
        let gutter = match text.as_bytes().first() {
            Some(b'+') if bar => Span::styled("┃ ", Style::new().fg(t.success).bg(Color::Reset)),
            Some(b'-') if bar => Span::styled("┃ ", Style::new().fg(t.error).bg(Color::Reset)),
            _ => Span::styled("│ ", Style::new().fg(t.border).bg(Color::Reset)),
        };
        let lead = prefix.strip_suffix("  ").unwrap_or(prefix);
        lines.push(
            Line::from(vec![
                Span::styled(lead.to_owned(), Style::new().bg(Color::Reset)),
                gutter,
                Span::styled(text.to_owned(), style),
            ])
            .style(Style {
                bg: if bar { style.bg } else { None },
                ..Style::new()
            }),
        );
    }
    lines
}

pub(super) fn diff_style(line: &str) -> (Style, bool) {
    let t = theme();
    let bar = |wash: Option<Color>, text: Color| {
        wash.map_or_else(
            || Style::new().fg(text),
            |wash| Style::new().fg(text).bg(wash),
        )
    };
    match line.as_bytes().first() {
        Some(b'-') => (bar(t.removed, t.error), true),
        Some(b'+') => (bar(t.added, t.success), true),
        Some(b'@') => (Style::new().fg(t.accent).italic(), false),
        Some(b'\\') => (muted(Style::new()), false),
        _ => (Style::new().fg(t.text), false),
    }
}
