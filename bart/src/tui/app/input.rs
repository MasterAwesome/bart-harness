use super::*;

impl App {
    pub(super) fn attachment_path(&self) -> Option<&str> {
        self.active
            .drafts
            .composer
            .text()
            .rsplit('\n')
            .next()?
            .strip_prefix("/attach ")
            .map(str::trim)
            .filter(|path| !path.is_empty())
    }

    pub(super) fn prepare_or_commit(&mut self, delivery: Delivery) {
        if self.active.switching == Switching::Cancelling {
            self.set_status(
                StatusKind::Info,
                "cancelling model switch; press Enter again when ready",
            );
            return;
        }
        if self.opening() {
            self.set_status(StatusKind::Info, "session opening is still running");
            return;
        }
        if !self.active.drafts.composer.has_meaningful_input() {
            return;
        }
        if self.draft_room(None).is_none() {
            self.set_status(StatusKind::Info, INPUT_FULL);
            return;
        }
        if let Some(path) = self.attachment_path().map(PathBuf::from) {
            self.active.drafts.composer.remove_last_line();
            self.start_task(Task::Attach(path));
            return;
        }
        if self.active.drafts.composer.text().starts_with('/')
            || paste::references(self.active.drafts.composer.text())
                .next()
                .is_some()
        {
            return self.prepare_input(delivery);
        }
        let Some(text) = self.active.drafts.composer.draft().ready() else {
            return self.prepare_input(delivery);
        };
        self.commit_prepared_input(
            PreparedInput {
                text,
                skills: Vec::new(),
            },
            delivery,
        );
    }

    fn prepare_input(&mut self, delivery: Delivery) {
        if self.active_task(Kind::Prepare) {
            self.set_status(StatusKind::Info, "input is still being prepared");
            return;
        }
        if let Some(session) = &self.active.view {
            self.start_task(Task::Prepare {
                draft: self.active.drafts.composer.draft().clone(),
                artifacts: session.artifacts(),
                delivery,
            });
        }
    }

    pub(super) fn input_prepared(&mut self, preparation: Preparation) {
        if !self.active.drafts.composer.prepared(preparation.draft) {
            self.set_status(
                StatusKind::Info,
                "draft changed while preparing; press Enter to send",
            );
            return;
        }
        if matches!(&preparation.result, Ok(prepared) if prepared.text.trim().is_empty()) {
            return;
        }
        self.active
            .transcript
            .add_paste_previews(preparation.previews);
        match preparation.result {
            Ok(prepared)
                if !matches!(self.active.surface, Some(Surface::Picker(_)))
                    && !matches!(self.active.surface, Some(Surface::Approval(_))) =>
            {
                self.commit_prepared_input(prepared, preparation.delivery);
            }
            Ok(_) => self.set_status(StatusKind::Info, "input ready; press Enter to send"),
            Err(error) => self.set_status(StatusKind::Error, error),
        }
    }

    fn commit_prepared_input(&mut self, prepared: PreparedInput, delivery: Delivery) {
        if prepared.text.trim().is_empty() {
            return;
        }
        let mut input = Input {
            text: prepared.text,
            media: self.active.drafts.media.clone(),
            pasted_bytes: self.active.drafts.composer.pasted_bytes(),
            skills: prepared.skills,
        };
        if InputSize::default()
            .remaining(self.active.drafts.inputs().chain([&input]))
            .is_none()
        {
            self.set_status(StatusKind::Info, INPUT_FULL);
            return;
        }
        self.active.status.clear();
        self.cancel_task(Kind::Image);
        self.active.drafts.composer.clear();
        self.active.drafts.browsing = None;
        self.remember_input(input.text.clone());
        self.active.drafts.media.clear();
        input
            .media
            .retain(|image| input.text.contains(&image.label));
        input.media.sort_by_key(|file| input.text.find(&file.label));
        let pending = self.active.drafts.pending(input);
        let delivery = match delivery {
            Delivery::Queue if self.active.turn.is_some() => Dispatch::FollowUp,
            Delivery::Send if self.active.turn.is_some() => Dispatch::Steer,
            Delivery::Send | Delivery::Queue => {
                self.cancel_picker_tasks();
                self.active.turn = Some(Turn::new());
                Dispatch::Send
            }
        };
        self.effects.push(Effect::Enqueue { pending, delivery });
    }

    pub(super) fn interrupt(&mut self, resend: bool) {
        if self.active.turn.is_some() || self.active.switching == Switching::Idle {
            self.effects.push(Effect::Interrupt { resend });
        } else if self.active.switching == Switching::Pending
            && self.active.drafts.submitted.is_empty()
        {
            self.active.switching = Switching::Cancelling;
            self.cancel_task(Kind::Prepare);
            self.effects.push(Effect::CancelSwitch);
        }
    }

    pub(super) fn restore_steers(&mut self, unsent: Vec<Input>) {
        self.active
            .drafts
            .submitted
            .retain(|item| item.input.delivery() == Dispatch::FollowUp);

        let text: std::borrow::Cow<'_, str> = match unsent.as_slice() {
            [] => return,
            [input] => input.text.as_str().into(),
            inputs => inputs
                .iter()
                .map(|input| input.text.as_str())
                .collect::<Vec<_>>()
                .join("\n")
                .into(),
        };
        match self.active.drafts.restored_composer(&text) {
            Ok(mut restored) => {
                let append = &self.active.drafts.composer;
                if restored.content_bytes()
                    + append.content_bytes()
                    + usize::from(!append.is_empty())
                    <= MAX_DRAFT_BYTES
                    && (append.is_empty() || restored.insert("\n"))
                {
                    if !append.is_empty() {
                        restored.append(std::mem::take(&mut self.active.drafts.composer));
                    }
                    self.set_restored_composer(restored);
                    self.active
                        .drafts
                        .media
                        .extend(unsent.into_iter().flat_map(|input| input.media));
                    return;
                }
                self.set_status(
                    StatusKind::Info,
                    "inputs saved for recall; together they exceed the 1 MiB draft limit",
                );
            }
            Err(error) => self.set_status(
                StatusKind::Error,
                format!("inputs saved for recall; cannot restore draft: {error}"),
            ),
        }
        let pending: Vec<_> = unsent
            .into_iter()
            .map(|input| self.active.drafts.pending(input))
            .collect();
        self.active.drafts.returned.splice(0..0, pending);
    }

    pub(super) fn restore_draft(&mut self, text: &str) -> bool {
        match self.active.drafts.restored_composer(text) {
            Ok(composer) => {
                self.set_restored_composer(composer);
                true
            }
            Err(error) => {
                self.set_status(StatusKind::Error, format!("cannot restore draft: {error}"));
                false
            }
        }
    }

    fn set_restored_composer(&mut self, composer: Composer) {
        self.cancel_task(Kind::Prepare);
        self.cancel_task(Kind::Image);
        self.active
            .transcript
            .add_paste_previews(composer.draft().paste_previews());
        self.active.drafts.composer = composer;
    }

    pub(super) fn recall_pending(&mut self) {
        let returned = self.active.drafts.returned.last();
        let submitted =
            self.active.drafts.submitted.last().filter(|submitted| {
                returned.is_none_or(|returned| submitted.order > returned.order)
            });
        let Some(input) = submitted
            .map(|item| &*item.input)
            .or_else(|| returned.map(|item| &item.input))
        else {
            return;
        };
        let composer = match self.active.drafts.restored_composer(&input.text) {
            Ok(composer) => composer,
            Err(error) => {
                self.set_status(StatusKind::Error, format!("cannot restore draft: {error}"));
                return;
            }
        };
        if let Some(submitted) = submitted {
            self.effects.push(Effect::Recall {
                id: submitted.input.id(),
                composer,
            });
        } else if let Some(pending) = self.active.drafts.returned.pop() {
            self.restore_pending(composer, pending.input.media);
        }
    }

    pub(super) fn restore_pending(&mut self, composer: Composer, media: Vec<InlineMedia>) {
        self.set_restored_composer(composer);
        self.active.drafts.media = media;
        self.active.drafts.browsing = None;
    }

    pub(super) fn recall(&mut self, older: bool) {
        let index = match (&self.active.drafts.browsing, older) {
            (None, true) if !self.active.drafts.sent.is_empty() => {
                self.active.drafts.sent.len() - 1
            }
            (Some((index, _)), true) => index.saturating_sub(1),
            (Some((index, _)), false) if index + 1 < self.active.drafts.sent.len() => index + 1,
            (Some(_), false) => {
                if let Some((_, draft)) = self.active.drafts.browsing.take() {
                    self.active.drafts.composer = draft;
                    self.cancel_task(Kind::Image);
                }
                return;
            }
            _ => return,
        };
        match self
            .active
            .drafts
            .restored_composer(&self.active.drafts.sent[index])
        {
            Ok(composer) => {
                let draft = match self.active.drafts.browsing.take() {
                    Some((_, draft)) => draft,
                    None => std::mem::take(&mut self.active.drafts.composer),
                };
                self.set_restored_composer(composer);
                self.active.drafts.browsing = Some((index, draft));
            }
            Err(error) => {
                self.set_status(StatusKind::Error, format!("cannot restore draft: {error}"));
            }
        }
    }

    pub(super) fn paste_visible(&mut self, text: &str) {
        self.clear_picker_feedback();
        if let Some(Surface::Picker(picker)) = &mut self.active.surface {
            if let Err(reason) = picker.paste(text) {
                self.set_status(StatusKind::Info, reason);
            }
        } else if let Some(Surface::Approval(approval)) = &mut self.active.surface {
            if text == SETTINGS_COMMAND {
                approval.command = Some(text.to_owned());
            } else {
                self.set_status(
                    StatusKind::Info,
                    "only /settings can be pasted during approval",
                );
            }
        } else {
            self.paste(text);
        }
    }

    fn paste(&mut self, text: &str) {
        let Some(room) = self.draft_room(None) else {
            self.set_status(StatusKind::Info, INPUT_FULL);
            return;
        };
        match self
            .active
            .drafts
            .composer
            .paste(text, self.active.drafts.next_paste, room)
        {
            Ok(true) => self.active.drafts.next_paste += 1,
            Ok(false) => {}
            Err(reason) => self.set_status(StatusKind::Info, reason),
        }
    }

    pub(super) fn attach(&mut self, mut image: InlineMedia) {
        let kind = image
            .media_type()
            .split_once('/')
            .map_or(
                "file",
                |(kind, _)| if kind == "application" { "file" } else { kind },
            );
        image.label = format!("[{kind} {}]", self.active.drafts.next_image);
        if self
            .draft_room(Some(&image))
            .is_none_or(|room| image.label.len() > room)
        {
            self.set_status(StatusKind::Info, INPUT_FULL);
        } else if !self.active.drafts.composer.insert(&image.label) {
            self.set_status(StatusKind::Info, "draft limit is 1 MiB; attachment refused");
        } else {
            self.active.drafts.next_image += 1;
            self.active.drafts.media.push(image);
        }
    }

    pub(super) fn paste_image(&mut self) {
        if self.active.surface.is_some() {
            self.set_status(
                StatusKind::Info,
                "clipboard image refused: composer is not visible",
            );
            return;
        }
        if self.active_task(Kind::Image) {
            return;
        }
        self.start_task(Task::Image);
    }

    pub(super) fn insert(&mut self, text: &str) {
        if !self.active.drafts.composer.insert(text) {
            self.set_status(StatusKind::Info, "draft limit is 1 MiB; insertion refused");
        }
    }

    fn draft_room(&self, extra: Option<&InlineMedia>) -> Option<usize> {
        InputSize::draft(
            self.active.drafts.composer.text(),
            self.active.drafts.media.iter().chain(extra),
        )
        .with_pastes(self.active.drafts.composer.pasted_bytes())
        .remaining(self.active.drafts.inputs())
    }

    pub(super) fn remember_input(&mut self, text: String) {
        if text.trim().is_empty() || self.active.drafts.sent.last() == Some(&text) {
            return;
        }
        self.active.drafts.sent.push(text);
        if self.active.drafts.sent.len() > 64 {
            self.active.drafts.sent.remove(0);
        }
    }

    pub(super) fn mentions(&self) -> &[mention::Found] {
        if !self.active.drafts.mention_closed
            && !matches!(self.active.surface, Some(Surface::Picker(_)))
            && let Some(index) = self
                .active
                .drafts
                .files
                .as_ref()
                .and_then(|files| files.index.as_ref())
            && self.active.drafts.composer.mention() == Some(index.query.as_str())
        {
            return &index.found;
        }
        &[]
    }

    pub(super) fn sync_file_completions(&mut self) {
        let Some(query) = self.active.drafts.composer.mention() else {
            self.active.drafts.mention_closed = false;
            if self.active.drafts.files.take().is_some() {
                self.cancel_task(Kind::Files);
            }
            return;
        };
        if self.active.drafts.mention_closed
            || matches!(self.active.surface, Some(Surface::Picker(_)))
        {
            return;
        }
        if let Some(files) = &mut self.active.drafts.files {
            if *files.query.borrow() != query {
                files.deferred.clear();
                files.query.send_replace(query.to_owned());
            }
            if let Some(index) = files.index.take_if(|index| index.query != query) {
                let latest = files.query.subscribe();
                self.start_task(Task::SearchFiles(index, latest));
            }
        } else if !self.active_task(Kind::Files) && self.active.view.is_some() {
            self.start_task(Task::Files(self.shared.cwd().to_owned()));
        }
    }

    pub(super) fn files_indexed(&mut self, index: Box<mention::Index>) {
        if let Some(files) = &mut self.active.drafts.files {
            files.index = Some(index);
        } else {
            if index.truncated {
                self.set_status(
                    StatusKind::Info,
                    "file suggestions cover the first 200,000 files",
                );
            }
            self.active.drafts.files = Some(FileMenu {
                index: Some(index),
                query: tokio::sync::watch::Sender::new(String::new()),
                deferred: Vec::new(),
            });
        }
        self.sync_file_completions();
        if let Some(files) = &mut self.active.drafts.files
            && files.index.is_some()
        {
            for event in std::mem::take(&mut files.deferred) {
                if self.active.surface.is_some() || self.active.scrollback.search().in_mode() {
                    break;
                }
                self.input(event);
            }
        }
    }

    pub(super) fn load_skills(&mut self) {
        self.start_task(Task::Skills);
    }

    pub(super) fn skills_loaded(&mut self, mut skills: Vec<crate::agent::SkillSummary>) {
        skills.retain(|skill| {
            !keys::COMMANDS
                .iter()
                .any(|(_, known, _)| *known == skill.name)
        });
        self.skills = skills;
    }
}
