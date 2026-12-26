use super::*;
use crate::tui::palette::Ink;
use crate::{
    agent::{Accounting, ContextBudget},
    history::Usage,
    provider::{Limits, Window},
    tool::test_support::TempDir,
    tui::{UiEvent, app::tests::attached_fixture},
};
use bart_core::agent::UsageSummary;
use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::Cell,
    style::{Color, Modifier},
};
use std::num::NonZeroU64;

fn paint_status(app: &mut App, width: u16, left: &str, right: &str) -> Vec<Cell> {
    let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
    terminal
        .draw(|frame| {
            app.draw_frame(frame, Background::default());
        })
        .unwrap();
    let (row, text) = terminal
        .backend()
        .buffer()
        .content
        .chunks_exact(usize::from(width))
        .map(|row| (row, row.iter().map(Cell::symbol).collect::<String>()))
        .find(|(_, text)| text.starts_with(left))
        .expect("status row");
    let offset = usize::from(width) - right.chars().count();
    assert_eq!(
        text,
        format!(
            "{left}{:gap$}{right}",
            "",
            gap = offset - left.chars().count()
        )
    );
    row.to_vec()
}

fn assert_usage_styles(row: &[Cell], expected: &str, context: Option<(&str, Color, bool)>) {
    let t = theme();
    let mut offset = row.len() - expected.chars().count();
    for (index, part) in expected
        .split(STATUS_SEPARATOR)
        .filter(|part| !part.is_empty())
        .enumerate()
    {
        if index > 0 {
            let end = offset + text_width(STATUS_SEPARATOR);
            for cell in &row[offset..end] {
                assert_eq!(cell.fg, t.color(Ink::Decoration));
                assert!(!cell.modifier.contains(Modifier::BOLD));
            }
            offset = end;
        }
        let end = offset + text_width(part);
        if let Some((_, color, bold)) = context.filter(|(label, ..)| *label == part) {
            for cell in &row[offset..end] {
                assert_eq!(cell.fg, color, "{part}");
                assert_eq!(cell.modifier.contains(Modifier::BOLD), bold, "{part}");
            }
        } else if part.starts_with("sandbox on") {
            for cell in &row[offset..end] {
                assert_eq!(cell.fg, t.color(Ink::Success), "{part}");
                assert!(cell.modifier.contains(Modifier::BOLD), "{part}");
            }
        }
        offset = end;
    }
}

#[tokio::test]
async fn narrow_footer_keeps_jobs_and_agents_distinct_idle_and_busy() {
    let dir = TempDir::new("tui-footer-counts");
    let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
    let (mut app, _) = attached_fixture(dir.path(), provider).await;
    app.active.info.confinement = None;
    app.active.info.accounting = Accounting::default();
    let background = Background {
        running_jobs: 2,
        agents: 1,
        active_agents: 1,
    };
    for (width, busy) in [(16, false), (26, true), (80, true)] {
        if busy && app.active.turn.is_none() {
            app.agent_event(UiEvent::Started(None), width);
        }
        let mut terminal = Terminal::new(TestBackend::new(width, 1)).unwrap();
        terminal
            .draw(|frame| {
                let area = frame.area();
                app.draw_status(frame, area, background, 0);
            })
            .unwrap();
        let footer = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(Cell::symbol)
            .collect::<String>();
        assert_eq!(footer.matches("2 jobs").count(), 1, "{footer}");
        assert_eq!(footer.matches("1 agent").count(), 1, "{footer}");
        assert!(!footer.contains("Ctrl+S"), "{footer}");
        if busy {
            assert!(footer.contains("wait"), "{footer}");
        }
    }
}

#[tokio::test]
async fn status_paints_live_compaction_pressure_and_drops_low_priority_items_first() {
    let dir = TempDir::new("tui-context-budget");
    let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
    let (mut app, _) = attached_fixture(dir.path(), provider).await;
    let accounting = Accounting {
        context_tokens: 32_400,
        context_budget: Some(ContextBudget::new(
            NonZeroU64::new(200_000).unwrap(),
            crate::preferences::CompactionThreshold::new(80).unwrap(),
        )),
        usage: UsageSummary {
            cost: Some(crate::history::Cost::Reported(0.082)),
            last: Some(Usage {
                input_tokens: 100,
                cache_read_tokens: Some(85),
                cache_write_tokens: None,
                output_tokens: 0,
                reasoning_tokens: None,
                cost: None,
            }),
            output_tokens: Some(1_200),
        },
    };
    app.agent_event(
        UiEvent::Limits(Limits {
            short: Some(Window {
                minutes: Some(300),
                used_percent: 12.0,
            }),
            long: None,
        }),
        80,
    );
    for (tokens, wide_label, narrow_label, color, bold) in [
        (
            32_400,
            "32k/200k",
            "ctx 16%",
            theme().color(Ink::Success),
            false,
        ),
        (
            127_999,
            "128k/200k",
            "ctx 64%",
            theme().color(Ink::Success),
            false,
        ),
        (
            128_000,
            "128k/200k",
            "ctx 64%",
            theme().color(Ink::Literal),
            true,
        ),
        (
            151_999,
            "152k/200k",
            "ctx 76%",
            theme().color(Ink::Literal),
            true,
        ),
        (
            152_000,
            "152k/200k",
            "ctx 76%",
            theme().color(Ink::Error),
            true,
        ),
    ] {
        app.agent_event(
            UiEvent::Accounting(Accounting {
                context_tokens: tokens,
                ..accounting
            }),
            120,
        );
        let wide_expected = format!("{wide_label} · $0.08 · 85% cached · 1.2k out · 5h 12% used");
        let row = paint_status(&mut app, 120, "● ready", &wide_expected);
        assert_usage_styles(&row, &wide_expected, Some((wide_label, color, bold)));

        let narrow_expected = format!("{narrow_label} · $0.08");
        let row = paint_status(&mut app, 80, "● ready", &narrow_expected);
        assert_usage_styles(&row, &narrow_expected, Some((narrow_label, color, bold)));
    }
    for (width, expected, context) in [
        (
            100,
            "152k/200k · $0.08 · 85% cached · 1.2k out · 5h 12% used",
            "152k/200k",
        ),
        (99, "ctx 76% · $0.08", "ctx 76%"),
        (23, "ctx 76% · $0.08", "ctx 76%"),
        (22, "ctx 76%", "ctx 76%"),
        (15, "ctx 76%", "ctx 76%"),
        (14, "", "ctx 76%"),
    ] {
        let row = paint_status(&mut app, width, "● ready", expected);
        assert_usage_styles(
            &row,
            expected,
            Some((context, theme().color(Ink::Error), true)),
        );
    }
}

#[tokio::test]
async fn status_handles_unknown_budget_and_cost_without_output_tokens() {
    let dir = TempDir::new("tui-context-and-cost");
    let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
    let (mut app, _) = attached_fixture(dir.path(), provider).await;
    for (tokens, cost, estimate, expected) in [
        (540, Some(0.004), true, "~540 · ~$0.004"),
        (1_500, Some(0.0001), false, "~1.5k · <$0.001"),
        (2_000, Some(-1.0), false, "~2k"),
        (999_500, Some(f64::NAN), false, "~1M"),
        (1_200_000, Some(f64::INFINITY), false, "~1.2M"),
        (u64::MAX, None, false, "~18446744073709.6M"),
        (0, Some(-0.0), false, "$0.00"),
        (0, None, false, ""),
    ] {
        app.agent_event(
            UiEvent::Accounting(Accounting {
                context_tokens: tokens,
                context_budget: None,
                usage: UsageSummary {
                    cost: cost.map(if estimate {
                        crate::history::Cost::Estimated
                    } else {
                        crate::history::Cost::Reported
                    }),
                    ..UsageSummary::default()
                },
            }),
            80,
        );
        let row = paint_status(&mut app, 80, "● ready", expected);
        assert_usage_styles(&row, expected, None);
    }
}

#[tokio::test]
async fn busy_composer_changes_color_without_a_steer_badge() {
    let dir = TempDir::new("tui-busy-composer");
    let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
    let (mut app, _) = attached_fixture(dir.path(), provider).await;
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let mut paint = |app: &mut App| {
        terminal
            .draw(|frame| {
                app.draw_frame(frame, Background::default());
            })
            .unwrap();
        let (rows, _) = terminal.backend().buffer().content.as_chunks::<80>();
        let [bar, prompt] = rows
            .array_windows()
            .find(|rows| rows[1][0].symbol() == "❯")
            .expect("composer prompt and its top border");
        (
            bar.iter().map(Cell::symbol).collect::<String>(),
            bar[0].fg,
            prompt[0].fg,
        )
    };
    let (bar, border_color, prompt_color) = paint(&mut app);
    let t = theme();
    assert_eq!(
        (border_color, prompt_color),
        (t.color(Ink::Brand), t.color(Ink::Brand))
    );

    app.agent_event(UiEvent::Started(None), 80);
    assert_eq!(
        paint(&mut app),
        (bar, t.color(Ink::Accent), t.color(Ink::Accent))
    );
}

#[tokio::test]
async fn busy_jailed_status_keeps_recording_and_compaction_warnings() {
    use crate::confinement::{Confinement, Network};

    let dir = TempDir::new("tui-busy-jailed-status");
    let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
    let (mut app, _) = attached_fixture(dir.path(), provider).await;
    app.active.info.confinement = Some(Confinement::Jailed(Network::Off));
    for event in [
        UiEvent::Started(None),
        UiEvent::RecordingStopped("fixture".into()),
        UiEvent::ToolBytes(5_000),
        UiEvent::Accounting(Accounting {
            context_tokens: 170_000,
            context_budget: Some(ContextBudget::new(
                NonZeroU64::new(200_000).unwrap(),
                crate::preferences::CompactionThreshold::DEFAULT,
            )),
            usage: UsageSummary {
                cost: Some(crate::history::Cost::Reported(0.08)),
                ..UsageSummary::default()
            },
        }),
    ] {
        app.agent_event(event, 80);
    }
    let left = format!("REC OFF · {} tool", SPIN[app.animation().tick % SPIN.len()]);
    let right = "sandbox on, network off · ctx 85% · $0.08";
    let row = paint_status(&mut app, 80, &left, right);
    for cell in &row[.."REC OFF".len()] {
        assert_eq!(cell.fg, theme().color(Ink::Error));
        assert!(cell.modifier.contains(Modifier::BOLD));
    }
    assert_usage_styles(
        &row,
        right,
        Some(("ctx 85%", theme().color(Ink::Error), true)),
    );
}

mod cell_click_and_hover {
    use super::*;
    use crate::{
        history::{Completeness, JobOutcome, Notification, NotificationKind, SavedArtifact},
        tui::{
            app::{Effect, Msg},
            input::ReadEvent,
            tasks::Task,
            transcript::MAX_DETAILS,
        },
    };
    use termina::event::{
        Event, KeyCode, KeyEvent, Modifiers, MouseButton, MouseEvent, MouseEventKind,
    };

    fn input(app: &mut App, event: Event) -> Vec<Effect> {
        app.update(Msg::Input(ReadEvent::Terminal(event)))
    }

    fn key(app: &mut App, code: KeyCode, modifiers: Modifiers) -> Vec<Effect> {
        input(app, Event::Key(KeyEvent::new(code, modifiers)))
    }

    fn mouse(app: &mut App, kind: MouseEventKind, (column, row): (u16, u16)) -> Vec<Effect> {
        input(
            app,
            Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: Modifiers::NONE,
            }),
        )
    }

    fn paint(app: &mut App) -> Terminal<TestBackend> {
        paint_height(app, 24)
    }

    fn paint_height(app: &mut App, height: u16) -> Terminal<TestBackend> {
        app.update(Msg::Size(ratatui::layout::Size::new(80, height)));
        app.active.paint.resized_at = None;
        app.update(Msg::PrepareFrame);
        let mut terminal = Terminal::new(TestBackend::new(80, height)).unwrap();
        let painted = app.render_frame(&mut terminal, 0).unwrap();
        app.update(Msg::Painted(Some(painted)));
        terminal
    }

    fn locate(terminal: &Terminal<TestBackend>, token: &str) -> (u16, u16) {
        let buf = terminal.backend().buffer();
        let width = usize::from(buf.area.width);
        let height = usize::from(buf.area.height);
        for y in 0..height {
            let text: String = buf.content[y * width..(y + 1) * width]
                .iter()
                .map(Cell::symbol)
                .collect();
            if let Some(byte) = text.find(token) {
                let col = text[..byte].chars().count();
                return (u16::try_from(col).unwrap(), u16::try_from(y).unwrap());
            }
        }
        panic!("token {token:?} not found");
    }

    mod transcript_search {
        use super::*;

        fn press(app: &mut App, code: KeyCode) -> Vec<Effect> {
            key(app, code, Modifiers::NONE)
        }

        fn open(app: &mut App) {
            key(app, KeyCode::Char('f'), Modifiers::CONTROL);
        }

        fn paste(app: &mut App, text: &str) {
            input(app, Event::Paste(text.into()));
        }

        fn painted(app: &mut App) -> String {
            frame_text(&paint(app))
        }

        fn frame_text(terminal: &Terminal<TestBackend>) -> String {
            terminal
                .backend()
                .buffer()
                .content
                .as_chunks::<80>()
                .0
                .iter()
                .map(|row| row.iter().map(Cell::symbol).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        }

        fn user(app: &mut App, text: &str) {
            app.update(Msg::Events(vec![UiEvent::Delivering {
                text: text.into(),
                skills: vec![],
            }]));
        }

        fn history(app: &mut App) {
            for i in 0..100 {
                if [10, 40, 70].contains(&i) {
                    user(app, &format!("needle {i}"));
                } else {
                    user(app, &format!("line {i}"));
                }
            }
        }

        #[tokio::test]
        async fn modal_find_mode_owns_navigation_with_nonempty_composer_draft() {
            let dir = TempDir::new("tui-transcript-search-input");
            let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
            let (mut app, _) = attached_fixture(dir.path(), provider).await;
            user(&mut app, "a needle and another NEEDLE");
            press(&mut app, KeyCode::Char('/'));
            assert!(painted(&mut app).contains("start a new session"));
            app.active.drafts.composer.clear();
            app.insert("unfinished draft");

            open(&mut app);
            for c in "NeX".chars() {
                press(&mut app, KeyCode::Char(c));
            }
            assert!(painted(&mut app).contains("0 matches /NeX"));
            press(&mut app, KeyCode::Backspace);
            paste(&mut app, "edle");
            let frame = painted(&mut app);
            assert!(frame.contains("2 matches /Needle"));
            assert!(frame.contains("Enter find") && frame.contains("Esc cancel"));
            for invalid in ["bad\nline".into(), "x".repeat(1025), "\x1b[2J".into()] {
                paste(&mut app, &invalid);
                let frame = painted(&mut app);
                assert!(
                    frame.contains("paste refused: search requires one line within 1024 bytes")
                );
                assert!(frame.contains("2 matches /Needle"));
            }

            press(&mut app, KeyCode::Enter);
            let frame = painted(&mut app);
            assert!(frame.contains("find /Needle [2/2]"));
            press(&mut app, KeyCode::Char('n'));
            assert!(painted(&mut app).contains("find /Needle [1/2]"));
            key(&mut app, KeyCode::Enter, Modifiers::SHIFT);
            assert!(painted(&mut app).contains("find /Needle [2/2]"));
            press(&mut app, KeyCode::Char('z'));
            paste(&mut app, "ignored paste");
            assert_eq!(app.active.drafts.composer.text(), "unfinished draft");

            key(&mut app, KeyCode::Char('c'), Modifiers::CONTROL);
            assert!(!app.active.scrollback.search().in_mode());
            assert_eq!(app.active.drafts.composer.text(), "unfinished draft");
            app.active.quit_armed = None;

            open(&mut app);
            paste(&mut app, "Needle");
            press(&mut app, KeyCode::Enter);
            let term = paint(&mut app);
            let stale_draft_pos = locate(&term, "unfinished");
            app.update(Msg::Input(ReadEvent::Resized));
            mouse(
                &mut app,
                MouseEventKind::Down(MouseButton::Left),
                stale_draft_pos,
            );
            mouse(
                &mut app,
                MouseEventKind::Up(MouseButton::Left),
                stale_draft_pos,
            );
            assert!(app.active.scrollback.search().in_mode());
            assert!(!app.active.drafts.composer.selecting());

            let term = paint(&mut app);
            let draft_pos = locate(&term, "unfinished");
            mouse(&mut app, MouseEventKind::Down(MouseButton::Left), draft_pos);
            mouse(&mut app, MouseEventKind::Up(MouseButton::Left), draft_pos);
            assert!(!app.active.scrollback.search().in_mode());
            press(&mut app, KeyCode::Char('!'));
            assert_eq!(app.active.drafts.composer.text(), "unfinished draft!");

            open(&mut app);
            paste(&mut app, "absent");
            press(&mut app, KeyCode::Enter);
            assert!(painted(&mut app).contains("No matches"));
            assert_eq!(app.active.drafts.composer.text(), "unfinished draft!");
        }

        #[tokio::test]
        async fn search_at_bottom_keeps_following_and_slash_opens_commands() {
            let dir = TempDir::new("tui-search-follow");
            let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
            let (mut app, _) = attached_fixture(dir.path(), provider).await;
            user(&mut app, "one needle");
            open(&mut app);
            paste(&mut app, "needle");
            press(&mut app, KeyCode::Enter);
            assert!(painted(&mut app).contains("find /needle [1/1]"));
            press(&mut app, KeyCode::Escape);
            press(&mut app, KeyCode::Char('/'));
            assert!(painted(&mut app).contains("start a new session"));
        }

        #[tokio::test]
        async fn scrolling_down_at_the_bottom_keeps_slash_commands() {
            let dir = TempDir::new("tui-scroll-down-follow");
            let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
            let (mut app, _) = attached_fixture(dir.path(), provider).await;
            user(&mut app, "latest message");
            assert!(painted(&mut app).contains("latest message"));
            mouse(&mut app, MouseEventKind::ScrollDown, (0, 3));
            press(&mut app, KeyCode::Char('/'));
            assert!(painted(&mut app).contains("start a new session"));
        }

        #[tokio::test]
        async fn page_up_during_streaming_uses_the_last_painted_page() {
            let dir = TempDir::new("tui-scroll-painted-origin");
            let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
            let (mut app, _) = attached_fixture(dir.path(), provider).await;
            history(&mut app);
            let initial = painted(&mut app);
            assert!(initial.contains("line 99") && !initial.contains("line 85"));

            press(&mut app, KeyCode::PageUp);
            for i in 0..40 {
                user(&mut app, &format!("stream message {i}"));
            }
            let scrolled = painted(&mut app);
            assert!(scrolled.contains("line 85") && !scrolled.contains("stream message"));

            press(&mut app, KeyCode::PageUp);
            key(&mut app, KeyCode::End, Modifiers::CONTROL);
            assert!(painted(&mut app).contains("stream message 39"));
        }

        #[tokio::test]
        async fn fast_search_steps_are_applied_before_the_first_paint() {
            let dir = TempDir::new("tui-search-fast-steps");
            let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
            let (mut app, _) = attached_fixture(dir.path(), provider).await;
            history(&mut app);
            for (direction, modifiers, token, position) in [
                ('n', Modifiers::NONE, "needle 10", "[1/3]"),
                ('N', Modifiers::SHIFT, "needle 40", "[2/3]"),
            ] {
                key(&mut app, KeyCode::End, Modifiers::CONTROL);
                open(&mut app);
                paste(&mut app, "needle");
                press(&mut app, KeyCode::Enter);
                key(&mut app, KeyCode::Char(direction), modifiers);
                assert!(app.active.drafts.composer.is_empty());
                let frame = painted(&mut app);
                assert!(frame.contains(token) && frame.contains(position));
            }
        }

        #[tokio::test]
        async fn search_and_latest_keys_respect_unpainted_scroll_order() {
            let dir = TempDir::new("tui-search-scroll-order");
            let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
            let (mut app, _) = attached_fixture(dir.path(), provider).await;
            history(&mut app);
            assert!(painted(&mut app).contains("line 99"));
            press(&mut app, KeyCode::PageUp);
            open(&mut app);
            paste(&mut app, "needle");
            press(&mut app, KeyCode::Enter);
            assert!(painted(&mut app).contains("needle 70"));

            open(&mut app);
            paste(&mut app, "needle");
            assert!(!painted(&mut app).contains("line 99"));
            key(&mut app, KeyCode::End, Modifiers::CONTROL);
            let frame = painted(&mut app);
            assert!(frame.contains("line 99") && frame.contains("3 matches /needle"));

            press(&mut app, KeyCode::Enter);
            press(&mut app, KeyCode::Char('N'));
            key(&mut app, KeyCode::End, Modifiers::CONTROL);
            let frame = painted(&mut app);
            assert!(frame.contains("line 99") && frame.contains("find /needle"));
        }

        #[tokio::test]
        async fn page_down_after_search_seek_shows_the_same_rows_with_or_without_a_paint() {
            let dir = TempDir::new("tui-search-page-down-order");
            let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
            let (mut app, _) = attached_fixture(dir.path(), provider).await;
            history(&mut app);
            let [separate, batched] = [true, false].map(|paint_between| {
                key(&mut app, KeyCode::End, Modifiers::CONTROL);
                assert!(painted(&mut app).contains("line 99"));
                open(&mut app);
                paste(&mut app, "needle");
                press(&mut app, KeyCode::Enter);
                if paint_between {
                    assert!(painted(&mut app).contains("needle 70"));
                }
                press(&mut app, KeyCode::PageDown);
                let frame = painted(&mut app);
                let area = app.active.paint.conversation;
                frame
                    .lines()
                    .skip(usize::from(area.y))
                    .take(usize::from(area.height))
                    .collect::<Vec<_>>()
                    .join("\n")
            });
            assert!(!separate.contains("needle 70"));
            assert_eq!(batched, separate);
        }

        #[tokio::test]
        async fn short_search_layout_keeps_a_transcript_row() {
            let dir = TempDir::new("tui-search-short-layout");
            let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
            let (mut app, mut runtime) = attached_fixture(dir.path(), provider).await;
            app.size = ratatui::layout::Size::new(80, 8);
            user(&mut app, "needle in the haystack");
            for draft in ["", "draft\nline two\nline three\nline four\nline five"] {
                app.active.drafts.composer.clear();
                if !draft.is_empty() {
                    app.update(Msg::Events(vec![UiEvent::Started(None)]));
                    for message in ["queued one", "queued two", "queued three"] {
                        app.insert(message);
                        let effects = press(&mut app, KeyCode::Tab);
                        crate::tui::app::tests::run_runtime_effects(
                            &mut app,
                            &mut runtime,
                            effects,
                        );
                    }
                    assert_eq!(runtime.running.as_ref().unwrap().handle.pending().len(), 3);
                }
                app.insert(draft);
                open(&mut app);
                paste(&mut app, "needle");
                let frame = frame_text(&paint_height(&mut app, 8));
                assert!(
                    frame.contains("needle in the haystack") && frame.contains("1 matches /needle")
                );
                press(&mut app, KeyCode::Enter);
                let frame = frame_text(&paint_height(&mut app, 8));
                assert!(
                    frame.contains("needle in the haystack")
                        && frame.contains("find /needle [1/1]")
                );
                assert_eq!(app.active.drafts.composer.text(), draft);
                press(&mut app, KeyCode::Escape);
            }
        }

        #[tokio::test]
        async fn search_wraps_through_history_and_keeps_manual_scrolling() {
            let dir = TempDir::new("tui-transcript-search-history");
            let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
            let (mut app, _) = attached_fixture(dir.path(), provider).await;
            history(&mut app);
            assert!(painted(&mut app).contains("line 99"));
            open(&mut app);
            paste(&mut app, "needle");
            press(&mut app, KeyCode::Enter);
            let frame = painted(&mut app);
            assert!(frame.contains("find /needle [3/3]"));
            assert!(frame.contains("needle 70"));
            assert!(frame.contains("line 69"));
            press(&mut app, KeyCode::Char('n'));
            let frame = painted(&mut app);
            assert!(frame.contains("needle 10"));
            assert!(frame.contains("find /needle [1/3]"));
            key(&mut app, KeyCode::Char('N'), Modifiers::SHIFT);
            assert!(painted(&mut app).contains("needle 70"));
            press(&mut app, KeyCode::Up);
            assert!(painted(&mut app).contains("needle 40"));
            press(&mut app, KeyCode::PageDown);
            assert!(!painted(&mut app).contains("needle 40"));
            press(&mut app, KeyCode::PageUp);
            let match_row = |frame: &str| frame.lines().position(|row| row.contains("needle 40"));
            let row = match_row(&painted(&mut app)).unwrap();
            mouse(&mut app, MouseEventKind::ScrollUp, (0, 3));
            assert_eq!(match_row(&painted(&mut app)), Some(row + 1));
            mouse(&mut app, MouseEventKind::ScrollDown, (0, 3));
            assert_eq!(match_row(&painted(&mut app)), Some(row));
            key(&mut app, KeyCode::End, Modifiers::CONTROL);
            let frame = painted(&mut app);
            assert!(frame.contains("line 99"));
            assert!(frame.contains("find /needle [2/3]"));
            press(&mut app, KeyCode::Char('/'));
            assert!(painted(&mut app).contains("0 matches /"));
            press(&mut app, KeyCode::Escape);
            press(&mut app, KeyCode::PageUp);
            paint(&mut app);
            press(&mut app, KeyCode::Char('/'));
            assert_eq!(app.active.drafts.composer.text(), "/");
            press(&mut app, KeyCode::Backspace);
            assert!(app.active.drafts.composer.is_empty());
            press(&mut app, KeyCode::Enter);
            assert!(!app.active.scrollback.in_history());
            press(&mut app, KeyCode::PageUp);
            paint(&mut app);
            open(&mut app);
            assert!(painted(&mut app).contains("0 matches /"));
        }

        #[tokio::test]
        async fn search_highlights_do_not_change_columns_or_drag_copy() {
            let dir = TempDir::new("tui-transcript-search-grapheme");
            let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
            let (mut app, _) = attached_fixture(dir.path(), provider).await;
            let value = "e\u{301}界Z";
            user(&mut app, value);
            let term = paint(&mut app);
            let at = locate(&term, "e\u{301}界");
            open(&mut app);
            paste(&mut app, "\u{301}");
            assert!(painted(&mut app).contains("1 matches /"));
            press(&mut app, KeyCode::Enter);
            let terminal = paint(&mut app);
            assert_eq!(locate(&terminal, "e\u{301}界"), at);
            let row = &terminal.backend().buffer().content.as_chunks::<80>().0[usize::from(at.1)];
            let cell = &row[usize::from(at.0)];
            assert_eq!(cell.symbol(), "e\u{301}");
            assert!(cell.modifier.contains(Modifier::BOLD | Modifier::REVERSED));
            assert_eq!(row[usize::from(at.0) + 1].symbol(), "界");
            assert!(
                !row[usize::from(at.0) + 1]
                    .modifier
                    .contains(Modifier::REVERSED)
            );
            let end = (at.0 + 3, at.1);
            mouse(&mut app, MouseEventKind::Down(MouseButton::Left), at);
            mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), end);
            let effects = mouse(&mut app, MouseEventKind::Up(MouseButton::Left), end);
            assert!(effects.iter().any(|effect| matches!(
                effect,
                Effect::Spawn(_, Task::Copy { text, .. }) if text == value
            )));
        }

        #[tokio::test]
        async fn switching_sessions_discards_the_active_search() {
            let dir = TempDir::new("tui-transcript-search-session");
            let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
            let (mut app, _) = attached_fixture(dir.path(), provider).await;
            user(&mut app, "needle");
            open(&mut app);
            paste(&mut app, "needle");
            press(&mut app, KeyCode::Enter);
            assert!(painted(&mut app).contains("find /needle [1/1]"));
            app.insert("old draft");
            assert_eq!(app.active.drafts.composer.text(), "old draft");
            let next = app
                .shared
                .open(
                    app.active.info.settings.clone(),
                    app.active.info.preferences.clone(),
                    crate::agent::SessionSource::New,
                )
                .await
                .unwrap();
            app.attach_session(*crate::tui::tasks::opened(next).await.unwrap());
            let frame = painted(&mut app);
            assert!(!frame.contains("find /") && !frame.contains("needle"));
            assert!(app.active.drafts.composer.text().is_empty());
        }

        #[tokio::test]
        async fn search_escape_does_not_interrupt_and_rewind_clears_it() {
            let dir = TempDir::new("tui-transcript-search-escape");
            let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
            let (mut app, _) = attached_fixture(dir.path(), provider).await;
            user(&mut app, "needle");
            app.update(Msg::Events(vec![UiEvent::Started(None)]));
            app.agent_event(
                UiEvent::WaitingForReset {
                    message: "wait".into(),
                    delay: std::time::Duration::from_secs(60),
                },
                80,
            );
            assert!(
                app.active
                    .turn
                    .as_ref()
                    .is_some_and(|turn| turn.progress.waiting_for_reset())
            );
            for submit in [false, true] {
                open(&mut app);
                paste(&mut app, "needle");
                if submit {
                    press(&mut app, KeyCode::Enter);
                    assert!(painted(&mut app).contains("find /needle"));
                }
                assert!(press(&mut app, KeyCode::Escape).is_empty());
                let frame = painted(&mut app);
                assert!(!frame.contains("find /") && !frame.contains("matches /"));
                assert!(
                    app.active
                        .turn
                        .as_ref()
                        .is_some_and(|turn| turn.progress.waiting_for_reset())
                );
            }
            open(&mut app);
            paste(&mut app, "needle");
            press(&mut app, KeyCode::Enter);
            assert!(painted(&mut app).contains("find /needle [1/1]"));
            app.update(Msg::Events(vec![UiEvent::Ended {
                error: None,
                rejected: vec![],
            }]));
            press(&mut app, KeyCode::Escape);
            paste(&mut app, "/rewind");
            assert!(
                press(&mut app, KeyCode::Enter)
                    .iter()
                    .any(|effect| matches!(
                        effect,
                        Effect::Send(crate::tui::session::Command::Messages)
                    ))
            );
            open(&mut app);
            paste(&mut app, "needle");
            app.rewound("restored", Default::default(), Accounting::default());
            let frame = painted(&mut app);
            assert!(!frame.contains("find /") && !frame.contains("needle"));
            assert_eq!(app.active.drafts.composer.text(), "restored");
        }
    }

    fn is_underlined(terminal: &Terminal<TestBackend>, token: &str) -> bool {
        let (col, row) = locate(terminal, token);
        let buf = terminal.backend().buffer();
        let start = usize::from(row) * usize::from(buf.area.width) + usize::from(col);
        let end = start + token.chars().count();
        buf.content[start..end]
            .iter()
            .all(|cell| cell.modifier.contains(Modifier::UNDERLINED))
    }

    fn assert_viewer_output(app: &mut App, wanted: &str) {
        assert!(matches!(app.active.surface, Some(Surface::Viewer { .. })));
        let _ = paint(app);
        let effects = key(app, KeyCode::Char('c'), Modifiers::NONE);
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                Effect::Spawn(_, Task::Copy { text, .. }) if text == wanted
            )),
            "expected viewer copy of {wanted:?}"
        );
        key(app, KeyCode::Escape, Modifiers::NONE);
        assert!(app.active.surface.is_none());
    }

    fn job_finished() -> UiEvent {
        UiEvent::Notification(Notification {
            text: "<job id=\"1\" exit=\"0\">\njob detail\n</job>".into(),
            kind: NotificationKind::JobFinished {
                id: 1,
                outcome: JobOutcome::Exit(0),
                command: "echo ok".into(),
                capture: SavedArtifact {
                    path: "job.log".into(),
                    completeness: Completeness::Complete,
                    chars: 0,
                    bytes: 0,
                },
            },
        })
    }

    #[tokio::test]
    async fn details_follow_a_selected_job_across_command_exit_and_completion() {
        let dir = TempDir::new("tui-job-detail");
        let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
        let (mut app, _runtime) = attached_fixture(dir.path(), provider).await;
        let live = app.active.transcript.live_tools.clone();
        let mut first = live.start("first", "echo ok", Some(1));
        first.result("still running\n");
        let mut second = live.start("second", "", Some(2));
        second.result("second running\n");
        app.insert("my draft");
        key(&mut app, KeyCode::Char('o'), Modifiers::CONTROL);
        locate(&paint(&mut app), "second running");
        key(&mut app, KeyCode::Left, Modifiers::NONE);
        app.update(Msg::Events(vec![UiEvent::Notification(Notification {
            text: "<job>\ncommand exited\n</job>".into(),
            kind: NotificationKind::JobCommandExited {
                id: 1,
                outcome: JobOutcome::Exit(0),
                command: "echo ok".into(),
            },
        })]));
        locate(&paint_height(&mut app, 14), "still running");
        first.finish(crate::tool::Status::Succeeded);
        app.update(Msg::Events(vec![job_finished()]));
        locate(&paint(&mut app), "job detail");
        key(&mut app, KeyCode::Left, Modifiers::NONE);
        locate(&paint(&mut app), "command exited");
        key(&mut app, KeyCode::Right, Modifiers::NONE);
        assert_viewer_output(&mut app, "job detail");
        assert_eq!(app.active.drafts.composer.text(), "my draft");
    }

    #[tokio::test]
    async fn hovering_underlines_clickable_cells_and_clicking_opens_them_without_breaking_drag() {
        let dir = TempDir::new("tui-cell-hover-click");
        let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
        let (mut app, _) = attached_fixture(dir.path(), provider).await;
        app.active
            .transcript
            .set_display(crate::preferences::ReasoningText::Inline);
        app.update(Msg::Events(vec![
            UiEvent::ToolStarted {
                call: crate::history::ToolCall {
                    id: "first".into(),
                    name: "first".into(),
                    arguments: serde_json::json!({"code": "read('a.rs')"}).into(),
                },
                live: 1,
            },
            UiEvent::ToolFinished(std::sync::Arc::new(crate::history::ToolResult {
                call_id: "first".into(),
                output: "first output".into(),
                is_error: false,
                ..Default::default()
            })),
            UiEvent::ToolStarted {
                call: crate::history::ToolCall {
                    id: "second".into(),
                    name: "second".into(),
                    arguments: serde_json::json!({"code": "run('test')"}).into(),
                },
                live: 2,
            },
            UiEvent::ToolFinished(std::sync::Arc::new(crate::history::ToolResult {
                call_id: "second".into(),
                output: "failure preview\nproblem".into(),
                is_error: true,
                ..Default::default()
            })),
            UiEvent::Compacted {
                report: String::new(),
                summary: "compaction body".into(),
            },
            UiEvent::Notification(Notification {
                text: "<agent>\nagent detail\n</agent>".into(),
                kind: NotificationKind::AgentEvent {
                    woke: true,
                    oneoff: true,
                    name: "review".into(),
                    generation: "gen".into(),
                    task_id: 7,
                    state: crate::history::AgentOutcome::Completed,
                    usage: None,
                },
            }),
            job_finished(),
        ]));

        let term = paint(&mut app);
        assert!(!is_underlined(&term, "first"));
        let first_pos = locate(&term, "first");

        mouse(&mut app, MouseEventKind::Moved, first_pos);
        let term = paint(&mut app);
        assert!(is_underlined(&term, "first"));
        assert!(!is_underlined(&term, "second"));

        let outside = (0, app.active.paint.conversation.bottom());
        mouse(&mut app, MouseEventKind::Moved, outside);
        let term = paint(&mut app);
        assert!(!is_underlined(&term, "first"));

        let drag_end = (first_pos.0 + 4, first_pos.1);
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), first_pos);
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), drag_end);
        let effects = mouse(&mut app, MouseEventKind::Up(MouseButton::Left), drag_end);
        assert!(app.active.surface.is_none());
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::Spawn(_, Task::Copy { text, .. }) if text == "first"
        )));

        for (token, expected) in [
            ("first", "first output"),
            ("second", "failure preview\nproblem"),
            ("Context compacted", "compaction body"),
            ("agent review", "agent detail"),
            ("bart.jobs[1] · echo ok", "job detail"),
        ] {
            let term = paint(&mut app);
            let pos = locate(&term, token);
            mouse(&mut app, MouseEventKind::Down(MouseButton::Left), pos);
            mouse(&mut app, MouseEventKind::Up(MouseButton::Left), pos);
            assert_viewer_output(&mut app, expected);
        }

        key(&mut app, KeyCode::Char('o'), Modifiers::CONTROL);
        assert_viewer_output(&mut app, "job detail");

        for _ in 0..MAX_DETAILS {
            app.active.transcript.note("filler", "filler");
        }
        let term = paint(&mut app);
        let pos = locate(&term, "first");
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), pos);
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), pos);
        assert!(app.active.surface.is_none());
        assert_eq!(
            app.active.status.text(),
            Some("detail is no longer retained")
        );

        app.update(Msg::Events(vec![
            UiEvent::Text("Before".into()),
            UiEvent::Responded(None),
        ]));
        let term = paint(&mut app);
        let prose_pos = locate(&term, "Before");
        let cell_pos = locate(&term, "1 line");
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), prose_pos);
        app.update(Msg::Size(ratatui::layout::Size::new(120, 24)));
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), cell_pos);
        let effects = mouse(&mut app, MouseEventKind::Up(MouseButton::Left), cell_pos);
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, Effect::Spawn(_, Task::Copy { .. })))
        );

        let term = paint(&mut app);
        let job_pos = locate(&term, "bart.jobs[1] · echo ok");
        mouse(&mut app, MouseEventKind::Moved, job_pos);
        let term = paint(&mut app);
        assert!(is_underlined(&term, "bart.jobs[1] · echo ok"));
        let filler = "row\n".repeat(12);
        app.update(Msg::Events(vec![
            UiEvent::Text(format!("```txt\n{filler}```")),
            UiEvent::Responded(None),
        ]));
        let term = paint(&mut app);
        assert!(locate(&term, "bart.jobs[1] · echo ok").1 < job_pos.1);
        assert!(!is_underlined(&term, "bart.jobs[1] · echo ok"));

        // Oversized compaction replay summary evicted by bound_details does not panic.
        let oversized = "x".repeat(33 * 1024 * 1024);
        app.update(Msg::Events(vec![UiEvent::Compacted {
            report: String::new(),
            summary: oversized,
        }]));
    }
}
