use crate::tui::palette::{Ink, Surface as PaletteSurface};
use crate::tui::palette::{gradient_spans, hint_spans};
use crate::tui::text::{Clean, Item, clip_end, fit, width as text_width};

use ratatui::{
    Frame, Terminal,
    backend::Backend,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Padding, Paragraph, Wrap},
};

use super::{App, Dispatch, MAX_COMPOSER_ROWS, Surface, parse_slash};
use crate::tui::SPIN;
use crate::tui::theme;

const STATUS_SEPARATOR: &str = " · ";
const WIDE_STATUS_WIDTH: usize = 100;

#[derive(Clone, Copy, Default)]
struct Background {
    running_jobs: usize,
    agents: usize,
    active_agents: usize,
}

#[derive(Clone, Copy)]
enum HintContext {
    Mention,
    SlashMention,
    Skill,
    Slash,
    Command,
    SwarmPrompt,
    Normal,
}

pub(in crate::tui) use crate::tui::widgets::confirm::FrameStamp;

type TerminalSizeProbe = fn() -> std::io::Result<(u16, u16)>;

pub(in crate::tui) struct Painted {
    pub(super) stamp: FrameStamp,
    pub(super) review: bool,
    pub(super) conversation: bool,
    pub(super) terminal_size: Option<TerminalSizeProbe>,
    pub(super) spinner_visible: bool,
}

fn interpreter_dialog(
    frame: &mut Frame,
    area: Rect,
    path: &str,
    pending: bool,
    feedback: Option<(&str, Color)>,
    error: bool,
) {
    let t = theme();
    let panel = area.centered(Constraint::Max(66), Constraint::Length(8));
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(t.style(Ink::Brand))
        .style(Style::new().bg(t.background(PaletteSurface::Panel)))
        .title(Span::styled(
            " ▚▞ Custom Python interpreter ",
            t.style(Ink::Brand).bold(),
        ))
        .padding(Padding::horizontal(1));
    let body = block.inner(panel);
    frame.render_widget(Clear, panel);
    frame.render_widget(block, panel);
    let [label, field, message, actions] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .areas(body);
    frame.render_widget(
        Paragraph::new(if body.width < 42 {
            "Executable path (Python 3.10+)"
        } else {
            "Absolute path to a Python 3.10+ executable"
        })
        .style(t.on(Ink::Secondary, PaletteSurface::Panel)),
        label,
    );
    let input = crate::tui::text::clip_start(
        &format!("{path}▏"),
        usize::from(field.width.saturating_sub(2)),
    );
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("❯ ", t.on(Ink::Accent, PaletteSurface::Selected).bold()),
            Span::styled(input, t.on(Ink::Primary, PaletteSurface::Selected).bold()),
        ]))
        .style(Style::new().bg(t.background(PaletteSurface::Selected))),
        field,
    );
    if let Some((text, color)) = feedback {
        let prefix = if error { "Error: " } else { "" };
        frame.render_widget(
            Paragraph::new(format!("{prefix}{text}"))
                .style(
                    Style::new()
                        .fg(color)
                        .bg(t.background(PaletteSurface::Panel)),
                )
                .wrap(Wrap { trim: true }),
            message,
        );
    } else if path.is_empty() {
        frame.render_widget(
            Paragraph::new("Example: /usr/bin/python3")
                .style(t.on(Ink::Secondary, PaletteSurface::Panel).italic()),
            message,
        );
    }
    let footer = if pending {
        Line::from(Span::styled(
            "Checking interpreter…",
            t.on(Ink::Accent, PaletteSurface::Panel).italic(),
        ))
    } else {
        Line::from(hint_spans(
            [("Enter", "save"), ("Esc", "cancel")],
            usize::MAX,
            false,
        ))
    };
    frame.render_widget(
        Paragraph::new(footer).style(Style::new().bg(t.background(PaletteSurface::Panel))),
        actions,
    );
}

impl App {
    pub(super) fn render_frame<B: Backend>(
        &mut self,
        screen: &mut Terminal<B>,
        running_jobs: usize,
    ) -> Result<Painted, B::Error> {
        let mut reviewable = false;
        let mut spinner_visible = false;
        self.active.paint.logo = Rect::default();
        let (agents, active_agents) = self
            .active
            .view
            .as_ref()
            .and_then(super::SessionView::agents)
            .map_or((0, 0), |agents| agents.counts());
        let background = Background {
            running_jobs,
            agents,
            active_agents,
        };
        let completed = screen.draw(|frame| {
            if let Some(Surface::Viewer { viewer, .. }) = &self.active.surface {
                viewer.draw(frame, &self.active.status, self.animation().tick);
            } else {
                reviewable = self.draw_frame(frame, background);
            }
            let spinner = SPIN[self.animation().tick % SPIN.len()];
            spinner_visible = self.live_visible()
                && (self.active.turn.is_some() || running_jobs > 0 || active_agents > 0)
                && frame
                    .buffer_mut()
                    .content
                    .iter()
                    .rev()
                    .any(|cell| cell.symbol() == spinner);
            crate::tui::links::paint(frame.buffer_mut());
        })?;
        let stamp = FrameStamp {
            seq: self.active.paint.seq + 1,
            size: (completed.area.width, completed.area.height),
        };
        let review = reviewable;
        Ok(Painted {
            stamp,
            review,
            conversation: self.active.surface.is_none(),
            terminal_size: None,
            spinner_visible,
        })
    }

    fn draw_frame(&mut self, frame: &mut Frame, background: Background) -> bool {
        let t = theme();
        let feedback = self.active.status.text().map(|text| {
            (
                text,
                match self.active.status.kind() {
                    super::StatusKind::Info => t.color(Ink::Accent),
                    super::StatusKind::Warning => t.color(Ink::Literal),
                    super::StatusKind::Error => t.color(Ink::Error),
                },
            )
        });
        if let Some(Surface::Picker(picker)) = &self.active.surface {
            let area = crate::tui::picker::content_area(frame.area());
            if let crate::tui::picker::Picker::Settings(settings) = picker
                && let Some((path, pending)) = settings.interpreter_draft()
            {
                picker.menu().draw(frame, area, None);
                interpreter_dialog(
                    frame,
                    frame.area(),
                    path,
                    pending,
                    feedback,
                    self.active.status.kind() == super::StatusKind::Error,
                );
                return false;
            }
            if let Some(confirm) = picker.confirm() {
                let area = if matches!(picker, crate::tui::picker::Picker::Settings(_))
                    && area.width >= 20
                    && area.height >= 7
                {
                    picker.menu().draw(frame, area, None);
                    let panel = area.centered(Constraint::Max(62), Constraint::Length(8));
                    let block = Block::bordered()
                        .border_type(BorderType::Rounded)
                        .border_style(t.style(Ink::Literal))
                        .style(Style::new().bg(t.background(PaletteSurface::Panel)))
                        .title(Span::styled(
                            " Restart required ",
                            t.style(Ink::Literal).bold(),
                        ));
                    let inner = block.inner(panel);
                    frame.render_widget(Clear, panel);
                    frame.render_widget(block, panel);
                    inner
                } else {
                    area
                };
                return confirm.draw(
                    frame,
                    area,
                    feedback,
                    confirm.layout(area, feedback.is_some()),
                );
            }
            picker.menu().draw(frame, area, feedback);
            return false;
        }
        if let Some(Surface::Approval(answer)) = &self.active.surface
            && answer.answer.pending()
        {
            let area = frame.area();
            let feedback = answer
                .command
                .as_ref()
                .map(|command| {
                    (
                        format!("{command}  ·  Enter settings  ·  Esc back"),
                        t.color(Ink::Accent),
                    )
                })
                .or_else(|| feedback.map(|(text, color)| (text.to_owned(), color)));
            let layout = answer.confirm.layout(area, feedback.is_some());
            if let Some(panel) = layout.panel {
                self.draw_live(
                    frame,
                    Rect {
                        height: panel.y - area.y,
                        ..area
                    },
                );
            }
            let Some(Surface::Approval(answer)) = &self.active.surface else {
                return false;
            };
            return answer.confirm.draw(
                frame,
                area,
                feedback
                    .as_ref()
                    .map(|(text, color)| (text.as_str(), *color)),
                layout,
            );
        }
        let loading = self.active_task(crate::tui::tasks::Kind::Inspect);
        if self.active.surface.is_none()
            && let Some(pane) = &mut self.active.agents
        {
            self.active.paint.conversation = pane.draw(frame, frame.area(), loading, feedback);
            return false;
        }
        let lead = 2;
        let find_mode = self.active.surface.is_none() && self.active.scrollback.search().in_mode();
        let transcript_rows = u16::from(find_mode);
        let top_rows = frame
            .area()
            .height
            .saturating_sub(4 * transcript_rows)
            .min(2);
        let height = frame.area().height - top_rows;
        let shown = self.composer_rows(frame.area().width);
        let hint_rows = u16::from(
            find_mode
                || self.active.turn.is_some()
                || self.active.status.text().is_some()
                || usize::from(frame.area().height) >= shown + 6,
        );
        if top_rows > 0 {
            self.draw_top_bar(frame, top_rows);
        }
        let shown = u16::try_from(shown).unwrap_or(1);
        let decorated = frame.area().width >= 6
            && height >= shown.saturating_add(4 + hint_rows + transcript_rows);
        let status_rows = u16::from(height > 1 + 2 * transcript_rows);
        let hint_rows = hint_rows.min(height.saturating_sub(status_rows + 1 + transcript_rows));
        let draft_rows = shown
            .min(height.saturating_sub(status_rows + hint_rows + transcript_rows))
            .max(u16::from(height > 0));
        let borders = u16::from(decorated) * 2;
        let spacer = u16::from(decorated);
        let available =
            height.saturating_sub(draft_rows + borders + spacer + status_rows + hint_rows);
        let count = self.active.drafts.submitted.len() + self.active.drafts.returned.len();
        let pending_rows = u16::try_from(count)
            .unwrap_or(u16::MAX)
            .min(3)
            .min(available.saturating_sub(transcript_rows));
        let mut y = frame.area().y + top_rows;
        let [live, _, pending, composer, status, hints] = [
            available - pending_rows,
            spacer,
            pending_rows,
            draft_rows + borders,
            status_rows,
            hint_rows,
        ]
        .map(|height| {
            let area = Rect {
                y,
                height,
                ..frame.area()
            };
            y += height;
            area
        });
        let hint_context = self.draw_live(frame, live);

        frame.render_widget(
            Paragraph::new(self.pending_lines(pending.width, pending.height)),
            pending,
        );
        let composer_mode = if matches!(
            hint_context,
            HintContext::Mention | HintContext::SlashMention
        ) {
            composer::ComposerMode::Mention
        } else if matches!(
            hint_context,
            HintContext::Slash
                | HintContext::Command
                | HintContext::Skill
                | HintContext::SwarmPrompt
        ) {
            composer::ComposerMode::Command
        } else if self.active.turn.is_some() {
            composer::ComposerMode::Busy
        } else {
            composer::ComposerMode::Prompt
        };
        draw_composer(
            frame,
            composer,
            &mut self.active.drafts.composer,
            lead,
            decorated,
            self.active.info.name.as_deref(),
            !find_mode,
            composer_mode,
        );

        let pending = if pending_rows == 0 { count } else { 0 };
        if let Some(note) = find_mode.then(|| self.status_hint(status.width)).flatten() {
            frame.render_widget(Paragraph::new(note), status);
        } else {
            self.draw_status(frame, status, background, pending);
        }
        if hint_rows > 0 {
            let find_bar = find_mode
                .then(|| {
                    self.active
                        .scrollback
                        .search()
                        .prompt_line(hints.width, "Enter find")
                        .or_else(|| self.active.scrollback.search().nav_line(hints.width))
                })
                .flatten();
            let hint = find_bar
                .or_else(|| self.status_hint(hints.width))
                .unwrap_or_else(|| {
                    self.hint_line(
                        usize::from(hints.width),
                        hint_context,
                        background.agents > 0,
                    )
                });
            frame.render_widget(hint, hints);
        }
        false
    }

    fn status_hint(&self, width: u16) -> Option<Line<'static>> {
        let t = theme();
        self.active.status.text().map(|text| {
            let (glyph, color) = match self.active.status.kind() {
                super::StatusKind::Info => ("◆ ", t.color(Ink::Accent)),
                super::StatusKind::Warning => ("▲ ", t.color(Ink::Literal)),
                super::StatusKind::Error => ("✗ ", t.color(Ink::Error)),
            };
            let body = clip_end(text, usize::from(width).saturating_sub(3));
            let mut spans = vec![
                Span::raw(" "),
                Span::styled(glyph, Style::new().fg(color).bold()),
            ];
            spans.extend(crate::tui::links::clipped(
                text,
                body,
                Style::new().fg(color),
            ));
            Line::from(spans)
        })
    }

    fn logo(&self) -> Line<'static> {
        let interval = if self.active.turn.is_some() {
            std::time::Duration::from_millis(200)
        } else {
            crate::tui::LOGO_GLIDE_INTERVAL
        };
        let phase =
            (self.animation().started.elapsed().as_millis() / interval.as_millis()) as usize;
        theme().wordmark("▚▞", "bart", phase)
    }

    pub(in crate::tui) fn glide_logo(
        &self,
        screen: &mut crate::tui::Screen,
    ) -> std::io::Result<()> {
        use ratatui::crossterm::{cursor, execute, queue, terminal};
        let area = self.active.paint.logo;
        let mut patch = ratatui::buffer::Buffer::empty(area);
        patch.set_line(area.x, area.y, &self.logo(), area.width);
        let next_frame = screen.current_buffer_mut();
        for pos in area.positions() {
            if patch[pos].symbol() != " " {
                next_frame[pos].set_diff_option(ratatui::buffer::CellDiffOption::AlwaysUpdate);
            }
        }
        let backend = screen.backend_mut();
        queue!(
            backend,
            terminal::BeginSynchronizedUpdate,
            cursor::SavePosition
        )?;
        let result = backend.draw(area.positions().filter_map(|pos| {
            let cell = &patch[pos];
            (cell.symbol() != " ").then_some((pos.x, pos.y, cell))
        }));
        let restore = execute!(
            backend,
            cursor::RestorePosition,
            terminal::EndSynchronizedUpdate
        );
        result.and(restore)
    }

    fn draw_top_bar(&mut self, frame: &mut Frame, top_rows: u16) {
        let t = theme();
        let bar = Rect {
            height: frame.area().height.min(1),
            ..frame.area()
        };

        let width = usize::from(bar.width);
        let logo = self.logo();
        let logo_area = Rect {
            width: u16::try_from(logo.width())
                .unwrap_or(bar.width)
                .min(bar.width),
            ..bar
        };
        let mut left = logo.spans;

        let model = self.active.info.settings.model.clone();
        let effort = self.active.info.settings.reasoning_effort.as_deref();
        let right_spans = top_bar_right(&model, effort, t);
        let right_width: usize = right_spans.iter().map(Span::width).sum();

        let version = concat!(" ", env!("CARGO_PKG_VERSION"));
        let mut left_len: usize = left.iter().map(Span::width).sum();
        if left_len + version.len() + 2 + right_width <= width {
            left.push(Span::styled(version, t.style(Ink::Secondary)));
            left_len += version.len();
        }
        let dir = &*self.directory;
        if !dir.is_empty() {
            let dir_badge_len = 3 + text_width(dir);
            if left_len + dir_badge_len + 2 + right_width <= width {
                left.push(Span::styled(" · ", t.style(Ink::Decoration)));
                left.push(Span::styled(dir.to_owned(), t.style(Ink::Secondary)));
            }
        }
        let left = Line::from(left);
        let left_w = u16::try_from(left.width())
            .unwrap_or(bar.width)
            .min(bar.width);
        frame.render_widget(Paragraph::new(left), bar);
        if t.is_truecolor() && logo_area.width > 1 {
            self.active.paint.logo = logo_area;
        }

        let right_start = (left_w + 1).min(bar.width);
        let right_area = Rect {
            x: bar.x + right_start,
            width: bar.width.saturating_sub(right_start),
            ..bar
        };
        if right_area.width > 0 {
            let right_line = if right_width <= usize::from(right_area.width) {
                Line::from(right_spans)
            } else {
                Line::from(Span::styled(
                    clip_end(&model, usize::from(right_area.width)),
                    t.style(Ink::Secondary),
                ))
            };
            frame.render_widget(Paragraph::new(right_line).right_aligned(), right_area);
        }

        if top_rows >= 2 && frame.area().height >= 2 {
            let rule_area = Rect {
                y: bar.y + 1,
                height: 1,
                ..bar
            };
            frame.render_widget(
                Paragraph::new(Line::styled(
                    "─".repeat(usize::from(rule_area.width)),
                    t.style(Ink::Decoration),
                )),
                rule_area,
            );
        }
    }

    fn draw_welcome(&self, frame: &mut Frame, area: Rect) {
        const LARGE: [&str; 10] = [
            " ▐███▌                                           ",
            " ▐███▌                                    ▟██    ",
            " ▐███▌                                   ▐███    ",
            " ▐███▙▄████▙▄    ▄▟██████▄    ███▙▗▟██▌▟████████▌",
            " ▐████▛▀▀▜███▙  ▝██▛▀▀▀████▖  ████████▌▀▀████▀▀▀▘",
            " ▐███▌    ████▌        ▐███▌  ████▀      ████    ",
            " ▐███▌    ▐███▌  ▄▄████████▌  ████       ████    ",
            " ▐███▌    ████▘▗███▛▀  ▐███▌  ████       ████    ",
            " ▐████▄▄▄████▘ ▝███▙▄▄▄████▌  ████       ▜███▙▟▙ ",
            " ▐███▀▀███▛▀    ▝▜████▀▘▀██▌  ████        ▀████▛▘",
        ];
        const MEDIUM: [&str; 6] = [
            " ██▌                      ▄▖  ",
            " ██▌                     ▟█▌  ",
            " ███▛▜██▖ ▐█▛▀██▖ ▐█▙██▛▀██▛▀▘",
            " ██▌  ▜██  ▗▄▄▟██ ▐██    ██▌  ",
            " ██▌  ██▛▗██▀▀▜██ ▐██    ██▌  ",
            " ██▀███▀ ▝▜███▀██ ▐██    ▝███▌",
        ];
        const SMALL: [&str; 3] = [
            "█               ▄ ",
            "█▀▄  ▄▀█  █▀▀  ▀█▀",
            "█▄▀  ▀▄█  █     ▀▄",
        ];
        let t = theme();
        let (art, width): (&[&str], u16) = if area.width >= 60 && area.height >= 15 {
            (&LARGE, 49)
        } else if area.width >= 34 && area.height >= 9 {
            (&MEDIUM, 30)
        } else if area.width >= 22 && area.height >= 5 {
            (&SMALL, 18)
        } else {
            return;
        };
        let height = u16::try_from(art.len()).unwrap_or(u16::MAX);
        let lines = art
            .iter()
            .map(|row| {
                Line::from_iter(gradient_spans(
                    row,
                    t.color(Ink::Brand),
                    t.color(Ink::BrandAlt),
                    Style::new(),
                ))
            })
            .collect::<Vec<_>>();
        frame.render_widget(
            Paragraph::new(lines),
            area.centered(Constraint::Length(width), Constraint::Length(height)),
        );
    }

    fn draw_status(&self, frame: &mut Frame, area: Rect, background: Background, pending: usize) {
        let t = theme();
        let wide = usize::from(area.width) >= WIDE_STATUS_WIDTH;
        let prefix = self.usage_prefix(wide);
        let reserved = joined_status_width(prefix.iter().flatten().map(Span::width));
        let left = self.status_left(background, usize::from(area.width), pending, reserved);
        let left_width = u16::try_from(left.width())
            .unwrap_or(area.width)
            .min(area.width);
        let gap = u16::from(left_width > 0 && left_width < area.width);
        let right_start = left_width + gap;
        let right_width = area.width - right_start;
        frame.render_widget(
            Paragraph::new(left),
            Rect {
                width: left_width,
                ..area
            },
        );
        let right = if wide {
            usage_line(
                prefix.into_iter().flatten().chain(self.usage_details()),
                usize::from(right_width),
                t,
            )
        } else {
            usage_line(prefix.into_iter().flatten(), usize::from(right_width), t)
        };
        frame.render_widget(
            Paragraph::new(right.right_aligned()),
            Rect {
                x: area.x.saturating_add(right_start),
                width: right_width,
                ..area
            },
        );
    }

    fn status_left(
        &self,
        Background {
            running_jobs,
            agents,
            active_agents,
        }: Background,
        width: usize,
        pending: usize,
        reserved: usize,
    ) -> Line<'static> {
        let t = theme();
        let mut items = Vec::new();
        if self.active.info.recording_stopped {
            let style = t.style(Ink::Error).bold();
            items.push(
                Item::new(100, Span::styled("REC OFF", style))
                    .compact(Span::styled(if width >= 4 { "!REC" } else { "!" }, style)),
            );
        }
        if self.active.scrollback.in_history() {
            items.push(Item::new(
                90,
                Span::styled("history", t.style(Ink::Literal)),
            ));
        }
        let waiting = running_jobs > 0 || active_agents > 0;
        let activity = if let Some(turn) = &self.active.turn {
            let tick = self.animation().tick;
            let marker = Span::styled(SPIN[tick % SPIN.len()], Style::new().fg(t.prism(tick)));
            Item::new(
                80,
                turn.progress.status(turn.started.elapsed(), marker.clone()),
            )
            .compact(vec![
                marker,
                Span::styled(
                    format!(" {}", turn.progress.compact()),
                    t.style(Ink::Primary).bold(),
                ),
            ])
        } else if waiting {
            Item::new(80, Span::styled("wait", t.style(Ink::Secondary)))
        } else {
            let label = if self.work.on_open.is_some() {
                " queued"
            } else if self.opening() {
                " opening"
            } else {
                " ready"
            };
            Item::new(
                80,
                vec![
                    Span::styled("●", t.style(Ink::Success)),
                    Span::styled(label, t.style(Ink::Primary)),
                ],
            )
        };
        let minimum = joined_status_width(items.iter().map(|item| item.full.width()).chain(
            std::iter::once(activity.short.as_ref().unwrap_or(&activity.full).width()),
        ));
        let left_room = width
            .saturating_sub(reserved + usize::from(reserved > 0))
            .max(minimum.min(width));
        let activity_index = items.len();
        items.push(activity);
        for (count, name, ink) in [
            (running_jobs, "job", Ink::Accent),
            (agents, "agent", Ink::Secondary),
        ] {
            if count > 0 {
                let plural = if count == 1 { "" } else { "s" };
                items.push(
                    Item::new(
                        70,
                        Span::styled(format!("{count} {name}{plural}"), t.style(ink)),
                    )
                    .spaced(),
                );
            }
        }
        if waiting {
            let needed = joined_status_width(items.iter().map(|item| item.full.width()));
            if needed > left_room {
                let activity = &mut items[activity_index];
                if let Some(compact) = activity.short.take() {
                    activity.full = compact;
                } else if needed
                    .saturating_sub(activity.full.width() + text_width(STATUS_SEPARATOR))
                    <= left_room
                {
                    items.remove(activity_index);
                }
            }
        }
        if pending > 0 {
            let style = t.style(Ink::BrandAlt);
            items.push(
                Item::new(60, Span::styled(format!("{pending} pending"), style))
                    .compact(Span::styled(format!("{pending} pend"), style)),
            );
        }
        fit(items, left_room, t.style(Ink::Decoration))
    }

    fn hint_line(&self, width: usize, context: HintContext, has_agents: bool) -> Line<'static> {
        let interrupt = if width < 8 {
            ("Esc", "")
        } else if width < 30 {
            ("Esc", "stop")
        } else {
            ("Esc", "interrupt")
        };
        let main = self.active.surface.is_none();
        let slash = ("/", "commands");
        let units: &[(&str, &str)] = match context {
            HintContext::Mention => &[("Esc", "dismiss"), ("Enter/Tab", "complete")],
            HintContext::Skill if self.active.turn.is_some() => &[
                interrupt,
                ("Tab", "complete"),
                ("Enter", "steer"),
                ("↑/↓", "select"),
            ],
            HintContext::Skill => &[("Tab", "complete"), ("Enter", "send"), ("↑/↓", "select")],
            HintContext::SlashMention => &[
                ("Esc", "dismiss"),
                ("Enter", "command"),
                ("Tab", "complete"),
            ],
            HintContext::Slash if self.active.turn.is_some() && width < 40 => &[
                interrupt,
                ("Tab", "run"),
                ("Enter", "run"),
                ("↑/↓", "select"),
            ],
            HintContext::Slash if self.active.turn.is_some() => {
                &[interrupt, ("Enter/Tab", "run command"), ("↑/↓", "select")]
            }
            HintContext::Slash if width < 24 => {
                &[("Tab", "run"), ("Enter", "run"), ("↑/↓", "select")]
            }
            HintContext::Slash => &[("Enter/Tab", "run command"), ("↑/↓", "select")],
            HintContext::Command if self.active.turn.is_some() => &[
                interrupt,
                ("Enter", "command"),
                ("Tab", "queue"),
                ("Ctrl+O", "details"),
            ],
            HintContext::Command => &[("Enter", "command"), ("Ctrl+O", "details")],
            HintContext::Normal
                if self.active.drafts.composer.is_empty() && self.active.drafts.has_pending() =>
            {
                if self.active.turn.is_some() {
                    &[interrupt, ("↑", "edit pending"), ("Ctrl+O", "details")]
                } else {
                    &[("↑", "edit pending"), slash, ("Ctrl+O", "details")]
                }
            }
            HintContext::Normal | HintContext::SwarmPrompt if self.active.turn.is_some() => &[
                interrupt,
                ("Enter", "steer"),
                ("Tab", "queue"),
                ("Ctrl+O", "details"),
            ],
            HintContext::SwarmPrompt => &[("Enter", "send"), ("Ctrl+O", "details")],
            HintContext::Normal if self.active.scrollback.in_history() => {
                &[("Ctrl+End", "latest"), slash, ("Ctrl+O", "details")]
            }
            HintContext::Normal => &[slash, ("Ctrl+O", "details")],
        };
        let show_agents = has_agents
            && matches!(
                context,
                HintContext::Normal | HintContext::Command | HintContext::SwarmPrompt
            );
        Line::from(hint_spans(
            units
                .iter()
                .copied()
                .chain(show_agents.then_some(("Ctrl+S", "agents")))
                .chain(main.then_some(("Ctrl+F", "search"))),
            width,
            self.active.turn.is_some(),
        ))
    }

    fn composer_rows(&mut self, width: u16) -> usize {
        let room = usize::from(width.saturating_sub(3)).max(1);
        let (rows, cursor) = self.active.drafts.composer.layout(room);
        rows.len().max(cursor.0 + 1).min(MAX_COMPOSER_ROWS)
    }

    fn pending_lines(&self, width: u16, rows: u16) -> Vec<Line<'static>> {
        if rows == 0 || width == 0 {
            return Vec::new();
        }
        let t = theme();
        let count = self.active.drafts.submitted.len() + self.active.drafts.returned.len();
        let shown = usize::from(rows).saturating_sub(usize::from(count > usize::from(rows)));
        let mut lines: Vec<_> = self
            .active
            .drafts
            .submitted
            .iter()
            .map(|pending| match pending.input.delivery() {
                Dispatch::FollowUp => (" ⋯ queue ", t.color(Ink::Accent), &pending.input.text),
                _ => (" ↳ steer ", t.color(Ink::BrandAlt), &pending.input.text),
            })
            .chain(
                self.active
                    .drafts
                    .returned
                    .iter()
                    .map(|pending| (" ⋯ recall ", t.color(Ink::Accent), &pending.input.text)),
            )
            .take(shown)
            .map(|(badge, color, text)| {
                let badge_w = text_width(badge);
                let end = text
                    .char_indices()
                    .nth(usize::from(width))
                    .map_or(text.len(), |(at, _)| at);
                let mut preview = Clean::new(&text[..end]).replace('\n', " ⏎ ");
                if end < text.len() {
                    preview.push(' ');
                }
                Line::from(vec![
                    Span::styled(
                        badge,
                        Style::new()
                            .fg(color)
                            .bg(t.background(PaletteSurface::Selected))
                            .bold(),
                    ),
                    Span::raw(" "),
                    Span::styled(
                        clip_end(&preview, usize::from(width).saturating_sub(badge_w + 1)),
                        t.style(Ink::Primary),
                    ),
                ])
            })
            .collect();
        if shown < count {
            lines.push(Line::from(Span::styled(
                clip_end(
                    &format!("  +{} more pending messages", count - shown),
                    usize::from(width),
                ),
                t.style(Ink::Secondary).italic(),
            )));
        }
        lines
    }

    fn draw_live(&mut self, frame: &mut Frame, area: Rect) -> HintContext {
        let t = theme();
        let find_mode = self.active.surface.is_none() && self.active.scrollback.search().in_mode();
        let (menu, context) = if find_mode
            || matches!(&self.active.surface, Some(Surface::Approval(answer)) if answer.answer.pending())
        {
            (Vec::new(), HintContext::Normal)
        } else {
            let inner_w = area.width.saturating_sub(4);
            self.menu_rows(usize::from(inner_w.saturating_sub(2)))
        };
        let popup_title = match context {
            HintContext::Mention | HintContext::SlashMention => "files",
            HintContext::Skill => "skills",
            _ => "commands",
        };
        let transcript_rows = u16::from(find_mode);
        let menu_height = u16::try_from(menu.len() + 1)
            .unwrap_or(u16::MAX)
            .min(area.height.saturating_sub(transcript_rows))
            .min(9);
        let (conversation, menu_area) = if menu.is_empty() || menu_height == 0 {
            (area, None)
        } else {
            let [conversation, menu_area] =
                Layout::vertical([Constraint::Fill(1), Constraint::Length(menu_height)])
                    .areas(area);
            (conversation, Some(menu_area))
        };
        self.active.paint.conversation = conversation;
        let in_history = self.active.scrollback.in_history();
        let history = self
            .active
            .scrollback
            .view(usize::from(conversation.height), &self.active.transcript);
        if history.is_empty()
            && !in_history
            && self.active.turn.is_none()
            && self.active.surface.is_none()
            && self.active.drafts.composer.text().is_empty()
            && !find_mode
        {
            self.draw_welcome(frame, conversation);
        } else {
            let buf = frame.buffer_mut();
            for (index, line) in history
                .iter()
                .take(usize::from(conversation.height))
                .enumerate()
            {
                crate::tui::text::render_line(
                    line,
                    Rect::new(
                        conversation.x,
                        conversation.y + index as u16,
                        conversation.width,
                        1,
                    ),
                    buf,
                );
            }
        }
        let Some(menu_area) = menu_area else {
            return context;
        };
        frame.render_widget(Clear, menu_area);
        let [header_area, inner] =
            Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(menu_area);
        let title_w = text_width(popup_title);
        let rule_rest = usize::from(header_area.width).saturating_sub(title_w + 4);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("─ ", t.style(Ink::Decoration)),
                Span::styled(popup_title, t.style(Ink::Brand).bold()),
                Span::styled(
                    format!(" {}", "─".repeat(rule_rest)),
                    t.style(Ink::Decoration),
                ),
            ])),
            header_area,
        );
        let selected = self.active.drafts.menu.min(menu.len().saturating_sub(1));
        let first = selected.saturating_sub(usize::from(inner.height).saturating_sub(1));
        let lines: Vec<_> = menu
            .into_iter()
            .enumerate()
            .skip(first)
            .take(usize::from(inner.height))
            .map(|(index, mut row)| {
                let active = index == selected;
                let row_style = if active { t.selection() } else { Style::new() };
                let marker = if active {
                    Span::styled(" ❯ ", row_style.fg(t.color(Ink::Brand)).bold())
                } else {
                    Span::styled("   ", row_style)
                };
                for (col, span) in row.iter_mut().enumerate() {
                    span.style = span.style.patch(if active && col == 0 {
                        row_style.fg(t.color(Ink::Brand)).bold()
                    } else if active && popup_title == "commands" {
                        row_style.fg(t.color(Ink::Primary))
                    } else {
                        row_style
                    });
                }
                row.insert(0, marker);
                let row_w: usize = row.iter().map(Span::width).sum();
                let pad = usize::from(inner.width).saturating_sub(row_w);
                if pad > 0 && active {
                    row.push(Span::styled(" ".repeat(pad), row_style));
                }
                Line::from(row).style(row_style)
            })
            .collect();
        let paragraph = Paragraph::new(lines);
        let height = u16::try_from(paragraph.line_count(inner.width)).unwrap_or(u16::MAX);
        let scroll = height.saturating_sub(inner.height);
        frame.render_widget(paragraph.scroll((scroll, 0)), inner);

        context
    }

    fn menu_rows(&self, width: usize) -> (Vec<Vec<Span<'static>>>, HintContext) {
        let t = theme();
        let prompt = match parse_slash(self.active.drafts.composer.text()) {
            Some((super::keys::Slash::Swarm, Some(_))) => HintContext::SwarmPrompt,
            Some(_) => HintContext::Command,
            None => HintContext::Normal,
        };
        let found = self.mentions();
        if !found.is_empty() {
            return (
                found
                    .iter()
                    .map(|found| {
                        let style = crate::tui::links::style(
                            t.style(Ink::Primary),
                            crate::tui::links::file(&self.shared.cwd().join(&found.path)),
                        );
                        let highlight = style.fg(t.color(Ink::Accent)).bold();
                        let mut matched = found.matched.iter().copied().peekable();
                        let mut spans = Vec::new();
                        let mut start = 0;
                        let mut current = style;
                        for (at, (byte, _)) in found.display.char_indices().enumerate() {
                            let next = if matched.next_if_eq(&at).is_some() {
                                highlight
                            } else {
                                style
                            };
                            if at == 1 || (at != 0 && next != current) {
                                spans.push(Span::styled(
                                    found.display[start..byte].to_owned(),
                                    current,
                                ));
                                start = byte;
                            }
                            current = next;
                        }
                        spans.push(Span::styled(found.display[start..].to_owned(), current));
                        spans
                    })
                    .collect(),
                if matches!(prompt, HintContext::Command) {
                    HintContext::SlashMention
                } else {
                    HintContext::Mention
                },
            );
        }
        let menu = self.menu();
        let context = if menu.is_empty() {
            prompt
        } else {
            match menu[self.active.drafts.menu.min(menu.len() - 1)] {
                super::keys::Suggestion::Skill(_) => HintContext::Skill,
                super::keys::Suggestion::Command(_) => HintContext::Slash,
            }
        };
        let name_width = menu
            .iter()
            .map(|item| text_width(item.label().0))
            .max()
            .unwrap_or(0)
            .clamp(8, 24);
        (
            menu.into_iter()
                .map(|item| {
                    let (name, about) = item.label();
                    let label = clip_end(&format!("/{name}"), width);
                    let label_width = text_width(&label);
                    let gap = name_width
                        .saturating_add(2)
                        .saturating_sub(label_width)
                        .max(1)
                        .min(width.saturating_sub(label_width));
                    let name =
                        Span::styled(format!("{label}{}", " ".repeat(gap)), t.style(Ink::Primary));
                    let about = clip_end(about, width.saturating_sub(name.width()));
                    vec![name, Span::styled(about, t.style(Ink::Secondary))]
                })
                .collect(),
            context,
        )
    }

    fn usage_prefix(&self, wide: bool) -> [Option<Span<'static>>; 3] {
        let t = theme();
        let accounting = &self.active.info.accounting;
        let context = (accounting.context_tokens > 0).then(|| {
            let Some(budget) = accounting.context_budget else {
                return Span::styled(
                    format!("~{}", compact_tokens(accounting.context_tokens)),
                    t.style(Ink::Primary),
                );
            };
            let used = u128::from(accounting.context_tokens) * 100;
            let threshold = u128::from(budget.compaction_threshold());
            let color = if used >= threshold * 95 {
                t.color(Ink::Error)
            } else if used >= threshold * 80 {
                t.color(Ink::Literal)
            } else {
                t.color(Ink::Success)
            };
            let style = if used >= threshold * 80 {
                Style::new().fg(color).bold()
            } else {
                Style::new().fg(color)
            };
            let label = if wide {
                format!(
                    "{}/{}",
                    compact_tokens(accounting.context_tokens),
                    compact_tokens(budget.window())
                )
            } else {
                let window = u128::from(budget.window());
                let percent = (used + window / 2) / window;
                format!("ctx {percent}%")
            };
            Span::styled(label, style)
        });
        let cost = accounting
            .usage
            .cost
            .filter(|cost| cost.usd().is_finite() && cost.usd() >= 0.0)
            .map(|cost| Span::styled(format_cost(cost), t.style(Ink::Literal)));
        let confinement = self
            .active
            .info
            .confinement
            .filter(|mode| mode.jailed())
            .map(|mode| Span::styled(mode.label(), t.style(Ink::Success).bold()));
        [confinement, context, cost]
    }

    fn usage_details(&self) -> impl Iterator<Item = Span<'static>> + '_ {
        let t = theme();
        let usage = &self.active.info.accounting.usage;
        let cache = usage.last.and_then(|last| {
            let cached = u128::from(last.cache_read_tokens?.min(last.input_tokens));
            let percent = (cached * 100).checked_div(u128::from(last.input_tokens))?;
            Some(Span::styled(
                format!("{percent}% cached"),
                t.style(Ink::Success),
            ))
        });
        let output = usage.output_tokens.map(|tokens| {
            Span::styled(
                format!("{} out", compact_tokens(tokens)),
                t.style(Ink::Secondary),
            )
        });
        let limits = self
            .active
            .info
            .limits
            .iter()
            .flat_map(|limits| [limits.short, limits.long])
            .flatten()
            .filter(|window| window.minutes != Some(0))
            .map(move |window| {
                let span = match window.minutes {
                    Some(10_080) => "week".to_owned(),
                    Some(minutes) if minutes % 1440 == 0 => format!("{}d", minutes / 1440),
                    Some(minutes) if minutes % 60 == 0 => format!("{}h", minutes / 60),
                    Some(minutes) => format!("{minutes}m"),
                    None => "limit".to_owned(),
                };
                let color = if window.used_percent >= 90.0 {
                    t.color(Ink::Error)
                } else if window.used_percent >= 70.0 {
                    t.color(Ink::Literal)
                } else {
                    t.color(Ink::Secondary)
                };
                Span::styled(
                    format!("{span} {:.0}% used", window.used_percent),
                    Style::new().fg(color),
                )
            });
        cache.into_iter().chain(output).chain(limits)
    }
}

fn top_bar_right(
    model: &str,
    effort: Option<&str>,
    t: crate::tui::palette::Theme,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    if !model.is_empty() {
        spans.push(Span::styled(model.to_owned(), t.style(Ink::Primary)));
    }
    if let Some(effort) = effort {
        if !spans.is_empty() {
            spans.push(Span::styled(" · ", t.style(Ink::Decoration)));
        }
        spans.push(Span::styled(effort.to_owned(), t.style(Ink::Secondary)));
    }
    spans.push(Span::raw(" "));
    spans
}

fn joined_status_width(widths: impl Iterator<Item = usize>) -> usize {
    let separator = text_width(STATUS_SEPARATOR);
    widths
        .reduce(|total, width| total + separator + width)
        .unwrap_or(0)
}

fn usage_line(
    items: impl Iterator<Item = Span<'static>>,
    room: usize,
    t: crate::tui::palette::Theme,
) -> Line<'static> {
    let separator = Span::styled(STATUS_SEPARATOR, t.style(Ink::Decoration));
    let mut spans = Vec::new();
    let mut remaining = room;
    for item in items {
        let gap = if spans.is_empty() {
            0
        } else {
            separator.width()
        };
        let Some(rest) = remaining.checked_sub(gap + item.width()) else {
            break;
        };
        remaining = rest;
        if gap > 0 {
            spans.push(separator.clone());
        }
        spans.push(item);
    }
    Line::from(spans)
}

fn compact_tokens(tokens: u64) -> String {
    fn tenths(value: u64, suffix: char) -> String {
        let whole = value / 10;
        let tenth = value % 10;
        if tenth == 0 {
            format!("{whole}{suffix}")
        } else {
            format!("{whole}.{tenth}{suffix}")
        }
    }

    match tokens {
        0..1_000 => tokens.to_string(),
        1_000..10_000 => tenths((tokens + 50) / 100, 'k'),
        10_000..999_500 => format!("{}k", (tokens + 500) / 1_000),
        _ => tenths(
            tokens / 100_000 + u64::from(tokens % 100_000 >= 50_000),
            'M',
        ),
    }
}

fn format_cost(amount: crate::history::Cost) -> String {
    let prefix = if amount.is_estimated() { "~" } else { "" };
    let cost = amount.usd().abs();
    if cost > 0.0 && cost < 0.0005 {
        format!("{prefix}<$0.001")
    } else {
        let decimals = if cost > 0.0 && cost < 0.01 { 3 } else { 2 };
        format!("{prefix}${cost:.decimals$}")
    }
}

mod composer;
use composer::draw_composer;

#[cfg(test)]
mod tests;
