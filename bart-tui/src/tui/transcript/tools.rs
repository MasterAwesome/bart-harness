use super::{Call, DisplayDiff, Finished, RenderRow, muted};
use crate::tui::palette::{Ink, Surface};
use crate::tui::text::{self, Clean};
use crate::{
    tool::Status,
    tui::{text::clip_end, theme},
};
use ratatui::{
    style::{Color, Style},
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
        "run" | "bg_run" => t.color(Ink::Literal),
        "read" => t.color(Ink::Accent),
        "edit" | "write" => t.color(Ink::BrandAlt),
        "mcp" => t.color(Ink::Brand),
        "web_search" => t.color(Ink::Success),
        _ => t.color(Ink::Code),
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
                    Status::Succeeded => ("✓", t.color(Ink::Success)),
                    Status::Failed => ("✗", t.color(Ink::Error)),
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
        let quiet = t.style(Ink::Secondary);
        let name_style = if name.is_empty() {
            t.style(Ink::Primary).bold()
        } else {
            Style::new().fg(helper_color(name, t)).bold()
        };
        let mut spans = Vec::with_capacity(8);
        if nested {
            spans.push(Span::styled("  ↳ ", t.style(Ink::Decoration)));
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
            Span::styled(duration, t.style(Ink::Secondary)),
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
                    t.style(Ink::Accent).italic(),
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
                t.style(Ink::Accent).bold(),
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
                Span::raw(prefix.to_owned()),
                Span::styled("… Diff preview shortened · Ctrl+O for details", quiet),
            ]));
            break;
        }
        let gutter = match text.as_bytes().first() {
            Some(b'+') if bar => {
                Span::styled("┃ ", t.style(Ink::Success).bg(t.background(Surface::Base)))
            }
            Some(b'-') if bar => {
                Span::styled("┃ ", t.style(Ink::Error).bg(t.background(Surface::Base)))
            }
            _ => Span::styled(
                "│ ",
                t.style(Ink::Decoration).bg(t.background(Surface::Base)),
            ),
        };
        let lead = prefix.strip_suffix("  ").unwrap_or(prefix);
        lines.push(
            Line::from(vec![
                Span::styled(
                    lead.to_owned(),
                    Style::new().bg(t.background(Surface::Base)),
                ),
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
    match line.as_bytes().first() {
        Some(b'-') => (t.on(Ink::Error, Surface::Removed), true),
        Some(b'+') => (t.on(Ink::Success, Surface::Added), true),
        Some(b'@') => (t.style(Ink::Accent).italic(), false),
        Some(b'\\') => (muted(Style::new()), false),
        _ => (t.style(Ink::Primary), false),
    }
}
