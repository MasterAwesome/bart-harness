use super::*;

impl Transcript {
    pub(super) fn latest_order_hint(&self) -> Option<u64> {
        self.details.iter().rev().find_map(|d| d.order_hint)
    }

    pub(super) fn start_compaction(&mut self) {
        self.compaction = Some(self.push_note(
            DetailKind::Compaction { running: true },
            Clean::literal("Compaction · waiting"),
            Clean::default(),
        ));
        let mut held: usize = self.details.iter().map(Detail::bytes).sum();
        let mut removed = 0;
        while removed + 1 < self.details.len()
            && (self.details.len() - removed > MAX_DETAILS
                || held + crate::detail_excerpt::OUTPUT_BYTES > MAX_DETAIL_BYTES)
        {
            held -= self.details[removed].bytes();
            removed += 1;
        }
        self.details.drain(..removed);
    }

    pub(super) fn compaction_detail(&mut self) -> Option<&mut Detail> {
        self.compaction?.find_mut(&mut self.details)
    }

    pub(super) fn finish_compaction(&mut self, status: &str) -> Option<DetailSequence> {
        let sequence = self.compaction.take()?;
        if let Some(detail) = sequence.find_mut(&mut self.details) {
            detail.title = if status == "completed" {
                Clean::literal("Compaction summary")
            } else {
                Clean::new(&format!("Compaction · {status}"))
            };
            if let DetailKind::Compaction { running, .. } = &mut detail.kind {
                *running = false;
            }
        }
        Some(sequence)
    }

    pub(in crate::tui) fn compaction_note(&mut self, output: &str) -> DetailSequence {
        let sequence = self.push_note(
            DetailKind::Compaction { running: false },
            Clean::literal("Compaction summary"),
            Clean::new(output),
        );
        self.bound_details();
        sequence
    }

    pub(in crate::tui) fn note(&mut self, title: &str, output: &str) -> DetailSequence {
        let sequence = self.push_note(DetailKind::Note, Clean::new(title), Clean::new(output));
        self.bound_details();
        sequence
    }

    fn push_note(&mut self, kind: DetailKind, title: Clean, output: Clean) -> DetailSequence {
        let sequence = self.next_detail.take_next();
        self.details.push(Detail {
            kind,
            sequence,
            live_run_id: None,
            order_hint: self.latest_order_hint(),
            title,
            review: None,
            code: Clean::default(),
            output,
            highlights: Vec::new(),
        });
        sequence
    }

    pub(in crate::tui) fn ui_notice(&mut self, kind: StatusKind, body: &Clean) {
        const LIMIT: usize = 8192;
        const TRUNCATED: &str = "\n… notice body truncated";
        let truncated = body.len() > LIMIT;
        let output = if truncated {
            Clean::new(&format!(
                "{}{TRUNCATED}",
                &body[..body.floor_char_boundary(LIMIT - TRUNCATED.len())]
            ))
        } else {
            body.clone()
        };
        if let Some(detail) = self.details.last_mut()
            && let DetailKind::UiNotice {
                kind: previous,
                repeats,
                truncated: false,
                ..
            } = &mut detail.kind
            && *previous == kind
            && !truncated
            && detail.output == output
        {
            *repeats = repeats.saturating_add(1);
            detail.refresh_ui_title();
            self.label_ui_omission();
            return;
        }
        if self
            .details
            .iter()
            .filter(|d| matches!(d.kind, DetailKind::UiNotice { .. }))
            .count()
            >= 32
            && let Some(index) = self
                .details
                .iter()
                .position(|d| matches!(d.kind, DetailKind::UiNotice { .. }))
        {
            self.details.remove(index);
            self.ui_notices_omitted = true;
        }
        self.push_note(
            DetailKind::UiNotice {
                kind,
                repeats: 1,
                truncated,
                older_omitted: false,
            },
            Clean::literal("UI notice"),
            output,
        );
        self.bound_details();
        self.label_ui_omission();
    }

    fn label_ui_omission(&mut self) {
        if self.ui_notices_omitted
            && let Some(detail) = self
                .details
                .iter_mut()
                .find(|d| matches!(d.kind, DetailKind::UiNotice { .. }))
            && let DetailKind::UiNotice { older_omitted, .. } = &mut detail.kind
        {
            *older_omitted = true;
            detail.refresh_ui_title();
        }
    }

    pub(super) fn bound_details(&mut self) {
        let mut held: usize = self.details.iter().map(Detail::bytes).sum();
        let mut removed = 0;
        while self.details.len() - removed > MAX_DETAILS || held > MAX_DETAIL_BYTES {
            held -= self.details[removed].bytes();
            removed += 1;
        }
        if removed > 0 {
            self.ui_notices_omitted |= self.details[..removed]
                .iter()
                .any(|d| matches!(d.kind, DetailKind::UiNotice { .. }));
            self.details.drain(..removed);
            self.details.shrink_to_fit();
            self.label_ui_omission();
        }
    }
}
