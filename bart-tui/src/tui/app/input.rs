use super::*;

impl App {
    pub(super) fn prepare_or_commit(&mut self, delivery: Delivery) {
        if self.opening() {
            self.set_status(StatusKind::Info, "session opening is still running");
            return;
        }
        if !self.drafts.composer.has_meaningful_input() {
            return;
        }
        if self.draft_room(None).is_none() {
            self.set_status(StatusKind::Info, INPUT_FULL);
            return;
        }
        if let Some(path) = self
            .drafts
            .composer
            .text()
            .rsplit('\n')
            .next()
            .and_then(|line| line.strip_prefix("/attach "))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
        {
            self.drafts.composer.remove_last_line();
            self.start_task(Task::Attach(path));
            return;
        }
        if let Some(command) = self.drafts.composer.text().strip_prefix('!') {
            let command = command.trim().to_owned();
            return self.run_shell(command);
        }
        if self.drafts.composer.text().starts_with('/')
            || paste::references(self.drafts.composer.text())
                .next()
                .is_some()
        {
            return self.prepare_input(delivery);
        }
        let Some(text) = self.drafts.composer.draft().ready() else {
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

    /// `!command`: run it locally and show the output in the transcript. The model never sees it.
    fn run_shell(&mut self, command: String) {
        if command.is_empty() {
            self.set_status(StatusKind::Info, "type a command after !");
        } else if self.turn.is_some() {
            self.set_status(StatusKind::Info, "finish or interrupt the turn first");
        } else if self.active_task(Kind::Shell) {
            self.set_status(StatusKind::Info, "a shell command is still running");
        } else {
            self.status.clear();
            self.drafts.composer.clear();
            self.drafts.browsing = None;
            self.remember_input(format!("!{command}"));
            self.set_status(StatusKind::Info, format!("running: {command}"));
            self.start_task(Task::Shell {
                command,
                cwd: self.shared.cwd.clone(),
            });
        }
    }

    fn prepare_input(&mut self, delivery: Delivery) {
        if self.active_task(Kind::Prepare) {
            self.set_status(StatusKind::Info, "input is still being prepared");
            return;
        }
        if let Some(session) = &self.session {
            self.start_task(Task::Prepare {
                draft: self.drafts.composer.draft().clone(),
                artifacts: session.context.artifacts(),
                delivery,
            });
        }
    }

    pub(super) fn input_prepared(&mut self, preparation: Preparation) {
        if !self.drafts.composer.prepared(preparation.draft) {
            self.set_status(
                StatusKind::Info,
                "draft changed while preparing; press Enter to send",
            );
            return;
        }
        if matches!(&preparation.result, Ok(prepared) if prepared.text.trim().is_empty()) {
            return;
        }
        self.transcript.add_paste_previews(preparation.previews);
        match preparation.result {
            Ok(prepared)
                if !matches!(self.surface, Some(Surface::Picker(_)))
                    && !matches!(self.surface, Some(Surface::Approval(_))) =>
            {
                self.commit_prepared_input(prepared, preparation.delivery);
            }
            Ok(_) => self.set_status(StatusKind::Info, "input ready; press Enter to send"),
            Err(error) => self.set_status(StatusKind::Error, error),
        }
    }

    pub(super) fn commit_prepared_input(&mut self, prepared: PreparedInput, delivery: Delivery) {
        if prepared.text.trim().is_empty() {
            return;
        }
        let mut input = Input {
            text: prepared.text,
            media: self.drafts.media.clone(),
            pasted_bytes: self.drafts.composer.pasted_bytes(),
            skills: prepared.skills,
        };
        if InputSize::default()
            .remaining(self.drafts.inputs().chain([&input]))
            .is_none()
        {
            self.set_status(StatusKind::Info, INPUT_FULL);
            return;
        }
        self.status.clear();
        self.cancel_task(Kind::Image);
        self.drafts.composer.clear();
        self.drafts.browsing = None;
        self.remember_input(input.text.clone());
        self.drafts.media.clear();
        input
            .media
            .retain(|image| input.text.contains(&image.label));
        input.media.sort_by_key(|file| input.text.find(&file.label));
        let pending = self.drafts.pending(input);
        match delivery {
            Delivery::Queue if self.turn.is_some() => {
                self.drafts.queued.push(pending);
            }
            Delivery::Send if self.turn.is_some() => self.effects.push(Effect::Enqueue {
                pending,
                start: false,
            }),
            Delivery::Send | Delivery::Queue => self.submit_input(pending),
        }
    }

    pub(super) fn submit_input(&mut self, pending: PendingInput) {
        self.cancel_picker_tasks();
        self.effects.push(Effect::Enqueue {
            pending,
            start: true,
        });
        self.turn = Some(Turn::new());
    }

    pub(super) fn interrupt(&mut self, resend: bool) {
        self.effects.push(Effect::Interrupt { resend });
    }

    pub(super) fn restore_steers(&mut self, unsent: Vec<Input>) {
        self.drafts.steers.clear();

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
        match self.drafts.restored_composer(&text) {
            Ok(mut restored) => {
                let append = &self.drafts.composer;
                if restored.content_bytes()
                    + append.content_bytes()
                    + usize::from(!append.is_empty())
                    <= MAX_DRAFT_BYTES
                    && (append.is_empty() || restored.insert("\n"))
                {
                    if !append.is_empty() {
                        restored.append(std::mem::take(&mut self.drafts.composer));
                    }
                    self.set_restored_composer(restored);
                    self.drafts
                        .media
                        .extend(unsent.into_iter().flat_map(|input| input.media));
                    return;
                }
                self.set_status(StatusKind::Info, "refused steers returned to the queue; together they exceed the 1 MiB draft limit");
            }
            Err(error) => self.set_status(
                StatusKind::Error,
                format!("steers returned to the queue; cannot restore draft: {error}"),
            ),
        }
        let pending: Vec<_> = unsent
            .into_iter()
            .map(|input| self.drafts.pending(input))
            .collect();
        self.drafts.queued.splice(0..0, pending);
    }

    pub(super) fn restore_draft(&mut self, text: &str) -> bool {
        match self.drafts.restored_composer(text) {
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
        self.transcript
            .add_paste_previews(composer.draft().paste_previews());
        self.drafts.composer = composer;
    }

    pub(super) fn recall_pending(&mut self) {
        let queued = self.drafts.queued.last();
        let steer = self
            .drafts
            .steers
            .last()
            .filter(|steer| queued.is_none_or(|queued| steer.order > queued.order));
        let Some(input) = steer
            .map(|item| &*item.input)
            .or_else(|| queued.map(|item| &item.input))
        else {
            return;
        };
        let composer = match self.drafts.restored_composer(&input.text) {
            Ok(composer) => composer,
            Err(error) => {
                self.set_status(StatusKind::Error, format!("cannot restore draft: {error}"));
                return;
            }
        };
        if let Some(steer) = steer {
            self.effects.push(Effect::RecallSteer {
                id: steer.input.id(),
                composer,
            });
        } else if let Some(pending) = self.drafts.queued.pop() {
            self.restore_pending(composer, pending.input.media);
        }
    }

    pub(super) fn restore_pending(&mut self, composer: Composer, media: Vec<InlineMedia>) {
        self.set_restored_composer(composer);
        self.drafts.media = media;
        self.drafts.browsing = None;
    }

    pub(super) fn recall(&mut self, older: bool) {
        let index = match (&self.drafts.browsing, older) {
            (None, true) if !self.drafts.sent.is_empty() => self.drafts.sent.len() - 1,
            (Some((index, _)), true) => index.saturating_sub(1),
            (Some((index, _)), false) if index + 1 < self.drafts.sent.len() => index + 1,
            (Some(_), false) => {
                if let Some((_, draft)) = self.drafts.browsing.take() {
                    self.drafts.composer = draft;
                    self.cancel_task(Kind::Image);
                }
                return;
            }
            _ => return,
        };
        match self.drafts.restored_composer(&self.drafts.sent[index]) {
            Ok(composer) => {
                let draft = match self.drafts.browsing.take() {
                    Some((_, draft)) => draft,
                    None => std::mem::take(&mut self.drafts.composer),
                };
                self.set_restored_composer(composer);
                self.drafts.browsing = Some((index, draft));
            }
            Err(error) => {
                self.set_status(StatusKind::Error, format!("cannot restore draft: {error}"));
            }
        }
    }

    pub(super) fn paste_visible(&mut self, text: &str) {
        self.clear_picker_feedback();
        if let Some(Surface::Picker(picker)) = &mut self.surface {
            if let Err(reason) = picker.paste(text) {
                self.set_status(StatusKind::Info, reason);
            }
        } else if let Some(Surface::Approval(approval)) = &mut self.surface {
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
            .drafts
            .composer
            .paste(text, self.drafts.next_paste, room)
        {
            Ok(true) => self.drafts.next_paste += 1,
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
        image.label = format!("[{kind} {}]", self.drafts.next_image);
        if self
            .draft_room(Some(&image))
            .is_none_or(|room| image.label.len() > room)
        {
            self.set_status(StatusKind::Info, INPUT_FULL);
        } else if !self.drafts.composer.insert(&image.label) {
            self.set_status(StatusKind::Info, "draft limit is 1 MiB; attachment refused");
        } else {
            self.drafts.next_image += 1;
            self.drafts.media.push(image);
        }
    }

    pub(super) fn paste_image(&mut self) {
        if self.surface.is_some() {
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
        if !self.drafts.composer.insert(text) {
            self.set_status(StatusKind::Info, "draft limit is 1 MiB; insertion refused");
        }
    }

    fn draft_room(&self, extra: Option<&InlineMedia>) -> Option<usize> {
        InputSize::draft(
            self.drafts.composer.text(),
            self.drafts.media.iter().chain(extra),
        )
        .with_pastes(self.drafts.composer.pasted_bytes())
        .remaining(self.drafts.inputs())
    }

    pub(super) fn remember_input(&mut self, text: String) {
        if text.trim().is_empty() || self.drafts.sent.last() == Some(&text) {
            return;
        }
        self.drafts.sent.push(text);
        if self.drafts.sent.len() > 64 {
            self.drafts.sent.remove(0);
        }
    }

    pub(super) fn mentions(&self) -> Vec<crate::tui::mention::Found> {
        if !self.drafts.mention_closed
            && !matches!(self.surface, Some(Surface::Picker(_)))
            && let Some(files) = &self.drafts.files
            && let Some(query) = self.drafts.composer.mention()
        {
            return files.matches(query);
        }
        Vec::new()
    }

    pub(super) fn wants_files(&mut self) -> bool {
        if self.drafts.composer.mention().is_none() {
            self.drafts.files = None;
            self.drafts.mention_closed = false;
            return false;
        }
        self.drafts.files.is_none()
    }

    pub(super) fn files_indexed(&mut self, files: crate::tui::mention::Index) {
        if files.truncated {
            self.set_status(
                StatusKind::Info,
                "file suggestions cover the first 200,000 files",
            );
        }
        if self.drafts.composer.mention().is_some() {
            self.drafts.files = Some(files);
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
        self.drafts.skills = skills;
    }
}
