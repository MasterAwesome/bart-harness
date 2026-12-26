use super::*;
use crate::tui::palette::Ink;
use crate::{
    agent::Session,
    history::{Content, Entry, Message},
};

pub(in crate::tui) fn project(transcript: &mut Transcript, session: &Session, width: u16) {
    project_entries(
        transcript,
        session.journal().entries(),
        session.journal().reviews(),
        width,
        true,
        Projection::Replay,
    );
}

#[derive(Clone, Copy)]
pub(in crate::tui) enum Projection {
    Replay,
    Append { protected: Option<(u64, u64)> },
}

pub(in crate::tui) fn project_entries<'a>(
    transcript: &mut Transcript,
    entries: impl Iterator<Item = Entry<'a>>,
    reviews: &std::collections::VecDeque<crate::history::Review>,
    width: u16,
    finished: bool,
    projection: Projection,
) -> Vec<u64> {
    let protected = match projection {
        Projection::Replay => None,
        Projection::Append { protected } => protected,
    };
    let mut evicted = Vec::new();
    for entry in entries {
        let blocks = transcript.project(entry, reviews, width, projection);
        evicted.extend(transcript.append(blocks, protected));
    }
    if finished {
        let end = transcript.end(None, width);
        evicted.extend(transcript.append(end, protected));
    }
    if !finished || !transcript.tail().is_empty() {
        transcript.sync_tail(width);
    }
    evicted
}

pub(in crate::tui) async fn project_rewind(snapshot: &bart_core::session::Snapshot) -> Transcript {
    let output = snapshot.output.clone();
    let previews = tokio::task::spawn_blocking(move || super::super::paste::previews(&output))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let mut transcript = Transcript::with_pastes(previews);
    transcript.configure(snapshot.live.clone(), &snapshot.preferences.effective);
    for entry in snapshot.entries() {
        let blocks = transcript.project(entry, snapshot.reviews(), 120, Projection::Replay);
        transcript.append(blocks, None);
        tokio::task::yield_now().await;
    }
    let end = transcript.end(None, 120);
    transcript.append(end, None);
    transcript
}

impl Transcript {
    fn project(
        &mut self,
        entry: Entry<'_>,
        reviews: &std::collections::VecDeque<crate::history::Review>,
        width: u16,
        projection: Projection,
    ) -> Vec<Block> {
        let mut done = Vec::new();
        let message = match entry {
            Entry::Compact(summary) => {
                self.flush_text(&mut done);
                let detail = self.compaction_note(summary);
                done.push(self.compaction_block(detail));
                return done;
            }
            Entry::Message(message) => message,
        };
        match message {
            Message::User(text) => {
                done.extend(self.end(None, width));
                done.push(self.user(text, &[], false));
            }
            Message::Assistant(assistant) => {
                for part in &assistant.parts {
                    match &part.content {
                        Content::Reasoning(text) => self.stream_reasoning(text, &mut done),
                        Content::Text(text) => {
                            self.flush_text(&mut done);
                            self.stream_text(text, &mut done);
                            self.flush_text(&mut done);
                        }
                        Content::ToolCall(call) => {
                            self.start_call(call, None, &mut done);
                            if let Some(review) = reviews
                                .iter()
                                .rev()
                                .find(|review| review.call_id() == call.id)
                            {
                                self.review(review);
                            }
                        }
                        Content::Media(media) => {
                            self.media(media, &mut done);
                        }
                        Content::Other => {}
                    }
                }
                self.responded();
            }
            Message::ToolResult(result) => {
                self.finish_call(result, &mut done, width);
                for file in &result.generated {
                    self.media(file, &mut done);
                }
            }
            Message::Notification(note) => {
                self.notify(
                    note,
                    &mut done,
                    width,
                    matches!(projection, Projection::Append { .. }),
                );
            }
            Message::Media(image) => {
                if !matches!(
                    self.blocks.back().map(|entry| &entry.block.kind),
                    Some(Kind::User)
                ) {
                    self.media(image, &mut done);
                }
            }
            Message::Instruction(text) => {
                self.note("Archived context", text);
                done.push(self.notice(Text::from(Clean::new(text))));
            }
            Message::Swarm(text) => self.skill(&crate::history::Skill::swarm(text.clone())),
            Message::Skill(skill) => self.skill(skill),
            Message::UserSource(_) | Message::Checkpoint(_) => {}
        }
        done
    }

    fn skill(&mut self, skill: &crate::history::Skill) {
        if let Some(
            block @ Block {
                kind: Kind::User, ..
            },
        ) = self.blocks.back_mut().map(|entry| &mut entry.block)
        {
            let before = block.bytes();
            Arc::make_mut(&mut block.rows).push(RenderRow::literal(Line::styled(
                Clean::new(&format!("  {}", skill.label())),
                muted(Style::new()),
            )));
            self.bytes += block.bytes() - before;
            self.rows += 1;
        }
    }

    pub(super) fn compaction_block(&mut self, detail: DetailSequence) -> Block {
        let text = self
            .spacing
            .render(
                &Kind::Notice,
                vec![RenderRow::detail(
                    Line::styled(
                        "  Context compacted · Ctrl+O summary",
                        crate::tui::theme().style(Ink::Secondary),
                    ),
                    detail,
                )]
                .into(),
            )
            .unwrap_or_default();
        Block::new(Kind::Compaction, text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{Assistant, Part, Protocol};
    use std::collections::VecDeque;

    const WIDTH: u16 = 80;
    const EARLIER: &str = "\n    code\n";

    fn feed(transcript: &mut Transcript, events: impl IntoIterator<Item = UiEvent>) {
        for event in events {
            let blocks = transcript.apply(event, WIDTH);
            transcript.append(blocks, None);
        }
    }

    #[test]
    fn replay_shows_oneoffs_and_stops_without_reusable_successes() {
        let messages = ["a", "b", "solo", "c"].map(|name| {
            Message::Notification(Notification {
                text: "result".into(),
                kind: NotificationKind::AgentEvent {
                    woke: name != "solo",
                    oneoff: name == "solo",
                    name: name.into(),
                    generation: "gen".into(),
                    task_id: 1,
                    state: if name == "c" {
                        AgentOutcome::Stopped
                    } else {
                        AgentOutcome::Completed
                    },
                    usage: None,
                },
            })
        });
        let mut transcript = Transcript::default();
        project_entries(
            &mut transcript,
            messages.iter().map(Entry::Message),
            &VecDeque::new(),
            WIDTH,
            true,
            Projection::Replay,
        );
        let rows = rendered(&transcript);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], "✓ agent solo");
        assert!(rows[1].contains("agent c") && rows[1].contains("stopped"));
    }

    fn live_with_earlier_answer() -> Transcript {
        let mut transcript = Transcript::default();
        feed(
            &mut transcript,
            [UiEvent::Text(EARLIER.into()), UiEvent::Responded(None)],
        );
        transcript
    }

    fn replay(protocol: Protocol, parts: Vec<Content>) -> Transcript {
        let mut transcript = Transcript::default();
        for parts in [vec![Content::Text(EARLIER.into())], parts] {
            let assistant = Message::Assistant(Assistant {
                protocol,
                provider: "fixture".into(),
                model: "fixture".into(),
                parts: parts
                    .into_iter()
                    .map(|content| Part {
                        content,
                        replay: None,
                    })
                    .collect(),
                usage: None,
                continues: false,
                refused: false,
                served_model: None,
            });
            let blocks = transcript.project(
                Entry::Message(&assistant),
                &VecDeque::new(),
                WIDTH,
                Projection::Replay,
            );
            transcript.append(blocks, None);
        }
        finish(&mut transcript, None);
        transcript
    }

    fn finish(transcript: &mut Transcript, note: Option<&str>) {
        let blocks = transcript.end(note, WIDTH);
        transcript.append(blocks, None);
    }

    fn assert_answers(transcript: &Transcript, latest: &str) {
        assert_eq!(
            transcript.answer(0).map(str::as_bytes),
            Ok(latest.as_bytes())
        );
        assert_eq!(
            transcript.answer(1).map(str::as_bytes),
            Ok(EARLIER.as_bytes())
        );
        assert_eq!(transcript.answer(2), Err(AnswerLookupError::OutOfRange(2)));
    }

    fn rendered_blocks(transcript: &Transcript) -> Vec<Vec<Line<'static>>> {
        transcript
            .blocks()
            .iter()
            .map(|entry| {
                entry
                    .block
                    .rows
                    .iter()
                    .flat_map(|row| row.project(WIDTH))
                    .collect()
            })
            .collect()
    }

    fn rendered(transcript: &Transcript) -> Vec<String> {
        rendered_blocks(transcript)
            .into_iter()
            .flatten()
            .map(|line| line.to_string().trim().to_owned())
            .filter(|line| !line.is_empty())
            .collect()
    }

    #[test]
    fn retry_discards_copy_draft_without_joining_the_displayed_attempts() {
        let mut live = live_with_earlier_answer();
        feed(&mut live, [UiEvent::Text("half".into())]);
        assert_answers(&live, "half");
        feed(
            &mut live,
            [UiEvent::Retrying {
                message: "connection lost".into(),
                delay: std::time::Duration::ZERO,
                discarded: true,
            }],
        );
        assert_eq!(live.answer(0), Ok(EARLIER));
        assert_eq!(live.answer(1), Err(AnswerLookupError::OutOfRange(1)));
        feed(
            &mut live,
            [UiEvent::Text("whole".into()), UiEvent::Responded(None)],
        );
        finish(&mut live, None);
        let replayed = replay(Protocol::Chat, vec![Content::Text("whole".into())]);
        assert_answers(&live, "whole");
        assert_answers(&replayed, "whole");
        assert_eq!(rendered(&live), ["code", "half", "whole"]);
        assert_eq!(rendered(&replayed), ["code", "whole"]);
    }

    #[test]
    fn interleaved_reasoning_only_splits_live_display() {
        let mut live = live_with_earlier_answer();
        feed(
            &mut live,
            [
                UiEvent::Text("A".into()),
                UiEvent::Reasoning("r".into()),
                UiEvent::Text("B".into()),
                UiEvent::Responded(None),
            ],
        );
        finish(&mut live, None);
        let replayed = replay(
            Protocol::Chat,
            vec![Content::Reasoning("r".into()), Content::Text("AB".into())],
        );
        assert_answers(&live, "AB");
        assert_answers(&replayed, "AB");
        assert_eq!(rendered(&live), ["code", "A", "◈ r", "B"]);
        assert_eq!(rendered(&replayed), ["code", "◈ r", "AB"]);
    }

    #[test]
    fn empty_text_deltas_do_not_split_reasoning_tokens() {
        let mut live = live_with_earlier_answer();
        feed(
            &mut live,
            [
                UiEvent::Reasoning("Let".into()),
                UiEvent::Text(String::new()),
                UiEvent::Reasoning(" me".into()),
                UiEvent::Text(String::new()),
                UiEvent::Reasoning(" check.".into()),
                UiEvent::Text("Done.".into()),
                UiEvent::Responded(None),
            ],
        );
        finish(&mut live, None);
        assert_eq!(rendered(&live), ["code", "◈ Let me check.", "Done."]);
    }

    #[test]
    fn separate_response_items_render_separately_but_copy_as_one_answer() {
        let mut live = live_with_earlier_answer();
        feed(
            &mut live,
            [
                UiEvent::Text("First.".into()),
                UiEvent::MessageBoundary,
                UiEvent::Text("# Next".into()),
                UiEvent::Responded(None),
            ],
        );
        finish(&mut live, None);
        let replayed = replay(
            Protocol::Responses,
            vec![
                Content::Text("First.".into()),
                Content::Text("# Next".into()),
            ],
        );
        for transcript in [&live, &replayed] {
            assert_answers(transcript, "First.# Next");
            assert_eq!(rendered(transcript), ["code", "First.", "Next"]);
        }
        assert_eq!(rendered_blocks(&live), rendered_blocks(&replayed));
    }

    #[test]
    fn interrupted_response_retains_its_partial_markdown_as_one_answer() {
        let mut live = live_with_earlier_answer();
        feed(
            &mut live,
            [
                UiEvent::Text("partial ".into()),
                UiEvent::MessageBoundary,
                UiEvent::Text("answer\n".into()),
            ],
        );
        finish(&mut live, Some("interrupted"));
        feed(
            &mut live,
            [
                UiEvent::Text("next answer".into()),
                UiEvent::Responded(None),
            ],
        );
        assert_eq!(live.answer(0), Ok("next answer"));
        assert_eq!(live.answer(1), Ok("partial answer\n"));
        assert_eq!(live.answer(2), Ok(EARLIER));
        assert_eq!(live.answer(3), Err(AnswerLookupError::OutOfRange(3)));
    }
}
