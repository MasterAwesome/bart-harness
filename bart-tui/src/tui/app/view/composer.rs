use crate::tui::palette::Ink;
use crate::tui::{composer::Composer, selection, theme};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    symbols,
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
};

#[derive(Clone, Copy)]
pub(super) enum ComposerMode {
    Prompt,
    Busy,
    Command,
    Mention,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_composer(
    frame: &mut Frame,
    composer: Rect,
    draft: &mut Composer,
    lead: u16,
    decorated: bool,
    name: Option<&str>,
    focused: bool,
    mode: ComposerMode,
) {
    let t = theme();
    let accent = match mode {
        ComposerMode::Prompt => t.color(Ink::Brand),
        ComposerMode::Busy => t.color(Ink::Accent),
        ComposerMode::Command => t.color(Ink::Literal),
        ComposerMode::Mention => t.color(Ink::Success),
    };
    let border_color = if focused {
        accent
    } else {
        t.color(Ink::Decoration)
    };

    let selected = draft.selected_range();
    let room = usize::from(composer.width.saturating_sub(lead + 1)).max(1);
    let (rows, (row, column)) = draft.layout(room);
    let visible = usize::from(composer.height.saturating_sub(u16::from(decorated) * 2));
    let first = (row + 1).saturating_sub(visible);
    let lines: Vec<Line> = rows
        .iter()
        .enumerate()
        .skip(first)
        .take(visible)
        .map(|(index, text)| {
            let mut spans = if index == 0 {
                let prompt_style = if focused {
                    Style::new().fg(accent).add_modifier(Modifier::BOLD)
                } else {
                    t.style(Ink::Secondary)
                };
                vec![Span::styled("❯ ", prompt_style)]
            } else {
                vec![Span::raw(" ".repeat(usize::from(lead)))]
            };
            let line = if let Some(range) = selected {
                selection::highlight(text, range)
            } else {
                selection::borrowed(text.line())
            };
            if focused {
                spans.extend(line.spans);
            } else {
                spans.extend(line.spans.into_iter().map(|span| {
                    Span::styled(span.content, span.style.fg(t.color(Ink::Secondary)))
                }));
            }
            Line::from(spans)
        })
        .collect();

    let paragraph = Paragraph::new(lines);
    let paragraph = if decorated {
        paragraph.block(
            Block::new()
                .borders(Borders::TOP | Borders::BOTTOM)
                .border_set(symbols::border::PLAIN)
                .border_style(Style::new().fg(border_color)),
        )
    } else {
        paragraph
    };
    frame.render_widget(paragraph, composer);

    if decorated
        && let Some(name) = name
        && composer.width >= 6
    {
        let max_name = usize::from(composer.width).saturating_sub(4);
        if max_name >= 3 {
            let name = crate::tui::text::clip_end(name, max_name);
            let title = Line::from(vec![
                Span::styled(format!(" {name} "), t.style(Ink::Secondary)),
                Span::styled("─", Style::new().fg(border_color)),
            ]);
            let area = Rect {
                height: 1,
                ..composer
            };
            frame.render_widget(Paragraph::new(title).right_aligned(), area);
        }
    }

    let content = Rect {
        x: composer.x.saturating_add(lead.min(composer.width)),
        y: composer.y + u16::from(decorated),
        width: composer.width.saturating_sub(lead),
        height: visible as u16,
    };
    draft.painted(content, first);
    if !focused || visible == 0 || composer.width == 0 {
        return;
    }
    let x = (composer.x + lead + u16::try_from(column).unwrap_or(0))
        .min(composer.right().saturating_sub(1));
    let y = composer.y + u16::from(decorated) + u16::try_from(row - first).unwrap_or(0);
    frame.set_cursor_position((x, y));
}
