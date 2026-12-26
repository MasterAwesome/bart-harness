use super::*;

impl App {
    pub(super) fn task_done(&mut self, done: Done) {
        // Closing a previous session has no current picker or request to supersede it.
        if matches!(done.ticket.kind, Kind::Close(_))
            || self.work.take_current(done.ticket).is_some()
        {
            self.complete(done.ticket, done.result);
        }
    }

    fn complete(&mut self, ticket: Ticket, result: TaskResult) {
        match result {
            TaskResult::Preferred(result) => self.preferred(ticket, result),
            TaskResult::Remembered(result) => {
                if let Err(warning) = result {
                    self.set_status(StatusKind::Warning, warning);
                }
            }
            TaskResult::LoginStarted(login) => {
                if let Some(Surface::Picker(picker)) = &mut self.active.surface
                    && let Some(models) = picker.model_picker()
                    && models.set_login_url(login.url())
                {
                    self.start_task(Task::FinishLogin(self.shared.clone(), login));
                }
            }
            TaskResult::SignedIn(result) => {
                if let Some(Surface::Picker(picker)) = &mut self.active.surface {
                    match picker.finish_sign_in(result.is_ok()) {
                        picker::Choice::Load(provider) => {
                            self.load_models(provider, CatalogUse::Picker);
                        }
                        picker::Choice::Prefer(change) => self.prefer(change),
                        _ => {}
                    }
                }
                if let Err(error) = result {
                    self.set_status(StatusKind::Error, format!("Sign-in failed. {error}"));
                }
            }
            TaskResult::Inspected(result) => {
                if let Some(pane) = &mut self.active.agents {
                    match result {
                        Ok(view) => pane.receive(view),
                        Err(error) => pane.error = Some(error),
                    }
                    self.sync_agents(0);
                }
            }
            TaskResult::Rewound(text, transcript, accounting) => {
                self.rewound(&text, *transcript, accounting);
            }
            TaskResult::Closed => {}
            TaskResult::Copied(what) => self.set_status(StatusKind::Info, format!("copied {what}")),
            TaskResult::CopyToTerminal { text, what } => {
                self.effects
                    .push(Effect::Host(HostEffect::CopyToTerminal { text, what }));
            }
            TaskResult::Failed(error) if ticket.kind == Kind::Preferences => {
                self.preferred(ticket, Err(error));
            }
            TaskResult::Failed(error) if ticket.kind == Kind::SettingsModel => {
                self.settings_model_loaded(Err(error));
            }
            TaskResult::Failed(error) => self.set_status(StatusKind::Error, error),
            TaskResult::SettingsModel(result) => self.settings_model_loaded(result),
            TaskResult::Catalog {
                purpose,
                name,
                result,
            } => self.models_loaded(purpose, name, result),
            TaskResult::Validated(opening) => self.start_task(Task::Open(opening)),
            TaskResult::Opened(result) => match result {
                Ok(next) => self.attach_session(*next),
                Err(error) => self.set_status(StatusKind::Error, error),
            },
            TaskResult::InputPrepared(preparation) => self.input_prepared(*preparation),
            TaskResult::Resumed(result) => match result {
                Ok(resumed) => self.open(resumed.settings, OpenFrom::Start(resumed.source)),
                Err(error) => self.set_status(StatusKind::Error, error),
            },
            TaskResult::Sessions(scope, result) => self.sessions_loaded(scope, result),
            TaskResult::Providers(route, result) => match result {
                Ok(mut entries) => {
                    if let Some(route) = route {
                        entries.retain(|entry| match route {
                            picker::Route::Reviewer => true,
                            picker::Route::Search => {
                                entry.ready && entry.provider.capabilities().web_search
                            }
                            picker::Route::Generator(kind) => {
                                !entry.provider.generation_methods(kind).is_empty()
                            }
                        });
                        if entries.is_empty() {
                            self.set_status(
                                StatusKind::Info,
                                match route {
                                    picker::Route::Search => {
                                        "no signed-in provider offers web search"
                                    }
                                    _ => "no provider offers this operation",
                                },
                            );
                        } else if let Some(Surface::Picker(picker)) = &mut self.active.surface {
                            picker.route(route, entries);
                        }
                    } else {
                        self.set_picker(Some(Picker::providers(
                            entries,
                            self.active.view.is_some(),
                        )));
                    }
                }
                Err(error) => self.set_status(StatusKind::Error, error),
            },
            TaskResult::ImageRead(result) => match result {
                Ok(Some(image)) => self.attach(image),
                Ok(None) => self.set_status(StatusKind::Info, "no image in the clipboard"),
                Err(error) => self.set_status(StatusKind::Error, error),
            },
            TaskResult::FilesIndexed(result) => match result {
                Ok(index) => self.files_indexed(index),
                Err(error) => {
                    self.active.drafts.files = None;
                    self.set_status(StatusKind::Error, error);
                }
            },
            TaskResult::SkillsLoaded(skills) => self.skills_loaded(skills),
            TaskResult::McpToggled(_, result) => match result {
                Ok(warning) => {
                    self.active.status.clear();
                    if let Some(warning) = warning {
                        self.set_status(StatusKind::Warning, warning);
                    }
                }
                Err(error) => self.set_status(StatusKind::Error, error),
            },
            TaskResult::Deleted(id, result) => self.deleted(&id, result),
        }
    }

    pub(super) fn rewound(
        &mut self,
        text: &str,
        transcript: Transcript,
        accounting: crate::agent::Accounting,
    ) {
        self.cancel_picker_tasks();
        self.active.surface = None;
        self.active.info.accounting = accounting;
        self.replace_transcript(transcript);
        self.cancel_task(Kind::Image);
        if self.active.drafts.composer.is_empty() {
            self.restore_draft(text);
        }
    }

    pub(super) fn attach_session(&mut self, opened: crate::tui::tasks::Opened) {
        let crate::tui::tasks::Opened {
            session,
            next_paste,
            transcript,
            recent_inputs,
            delete_previous,
        } = opened;
        let view = session.view();
        if self.active.view.is_some() {
            self.cancel_picker_tasks();
            for kind in [
                Kind::Image,
                Kind::Files,
                Kind::Prepare,
                Kind::Validate,
                Kind::Rewind,
                Kind::Open,
            ] {
                self.cancel_task(kind);
            }
            self.active = Active::new(session.settings().clone(), view.preferences());
        } else {
            self.active.info.settings = session.settings().clone();
            self.active.info.preferences = view.preferences();
        }

        self.active.info.name = session.journal().name().map(Clean::new);
        self.active.info.recording_stopped = session.journal().recording_warning().is_some();
        self.active.info.confinement = Some(view.confinement());
        self.active.drafts.pastes = Some(view.artifacts());
        match next_paste.and_then(|next| {
            self.active
                .drafts
                .composer
                .number_pastes(next)
                .map_err(String::from)
        }) {
            Ok(next) => self.active.drafts.next_paste = next,
            Err(error) => {
                self.active.drafts.next_paste = usize::MAX;
                self.work.on_open = None;
                self.set_status(StatusKind::Error, error);
            }
        }
        for text in recent_inputs {
            self.remember_input(text);
        }
        self.active.agents = None;
        self.cancel_task(Kind::Inspect);
        self.active.info.accounting = session.accounting();
        self.replace_transcript(transcript);
        self.active.view = Some(view);
        if self.first_run {
            self.first_run = false;
            self.set_picker(Some(Picker::first_run(
                self.active.info.preferences.effective.clone(),
            )));
        }
        self.start_task(Task::Remember(
            self.shared.state().to_owned(),
            self.active.info.settings.clone(),
        ));
        let close = self.work.ticket(Kind::Close(self.work.next_ticket));
        self.effects.push(Effect::Open {
            next: Box::new(session),
            close,
            delete_previous,
        });
        if let Some(key) = self.work.on_open.take() {
            self.input(Event::Key(key));
        }
    }

    fn settings_model_loaded(&mut self, result: Result<Option<Model>, String>) {
        let Some(Surface::Picker(Picker::Settings(picker))) = &mut self.active.surface else {
            return;
        };
        let current = &self.active.info.settings;
        let (model, error) = match result {
            Ok(model) => (model, None),
            Err(error) => (None, Some(error)),
        };
        picker.context_loaded(&current.provider, current.model.clone(), model);
        if let Some(error) = error {
            self.set_status(StatusKind::Error, format!("cannot load model: {error}"));
        }
    }

    fn models_loaded(
        &mut self,
        purpose: CatalogUse,
        name: String,
        result: Result<Vec<Model>, String>,
    ) {
        if matches!(purpose, CatalogUse::Picker) {
            let error = result.as_ref().err().cloned();
            if let Some(Surface::Picker(picker)) = &mut self.active.surface
                && picker.models_loaded(&name, result)
                && let Some(error) = error
            {
                self.active.transcript.ui_notice(
                    StatusKind::Error,
                    &Clean::new(&format!("cannot list models for {name}: {error}")),
                );
            }
            return;
        }
        let current = &self.active.info.settings;
        if name != current.provider.name() {
            return;
        }
        match result.map(|models| {
            models
                .into_iter()
                .find(|model| model.id == current.model)
                .unwrap_or_else(|| crate::provider::Model::unknown(&current.model))
        }) {
            Ok(model) if !model.effort_choices().is_empty() => match purpose {
                CatalogUse::Step { up } => self.step_effort(&model, up),
                _ => self.set_picker(Some(Picker::efforts(
                    current.provider.clone(),
                    model,
                    current.reasoning_effort.as_deref(),
                ))),
            },
            Ok(_) => self.set_status(
                StatusKind::Info,
                format!(
                    "{} lists no reasoning efforts for {}",
                    current.provider.name(),
                    current.model
                ),
            ),
            Err(error) => {
                self.set_status(StatusKind::Error, format!("cannot list models: {error}"))
            }
        }
    }

    pub(super) fn load_sessions(&mut self) {
        if let Some(Surface::Picker(Picker::Sessions(picker))) = &self.active.surface
            && let Some(scope) = picker.missing_scope()
            && !self.active_task(Kind::Sessions)
        {
            self.active.status.clear();
            self.start_task(Task::Sessions(self.shared.sessions().clone(), scope));
        }
    }

    fn sessions_loaded(
        &mut self,
        scope: picker::Scope,
        result: Result<Vec<crate::record::Summary>, String>,
    ) {
        let Some(Surface::Picker(Picker::Sessions(picker))) = &mut self.active.surface else {
            return;
        };
        match result {
            Ok(list) => {
                picker.loaded(scope, list);
                self.load_sessions();
            }
            Err(error) => {
                match scope {
                    picker::Scope::Here => self.set_picker(None),
                    picker::Scope::All => picker.show_here(),
                }
                self.set_status(StatusKind::Error, format!("cannot list sessions: {error}"));
            }
        }
    }

    pub(super) fn deleted(&mut self, id: &str, result: Result<(), String>) {
        self.active.status.clear();
        match result {
            Ok(()) => {
                match &mut self.active.surface {
                    Some(Surface::Picker(picker)) => {
                        if !picker.remove(id) {
                            self.set_picker(None);
                            return;
                        }
                    }
                    Some(Surface::Viewer {
                        picker: slot @ Some(_),
                        ..
                    }) => {
                        if let Some(picker) = slot
                            && !picker.remove(id)
                        {
                            *slot = None;
                        }
                    }
                    _ => {}
                }
                if self.active_task(Kind::Sessions) {
                    self.cancel_task(Kind::Sessions);
                    self.load_sessions();
                }
            }
            Err(error) => self.set_status(StatusKind::Error, format!("cannot delete: {error}")),
        }
    }

    pub(super) fn select_session(&mut self, id: String, cwd: PathBuf) {
        if self.active_task(Kind::Mcp) {
            self.set_status(StatusKind::Info, "wait for the MCP change to finish saving");
            return;
        }
        if cwd == self.shared.cwd() {
            self.start_task(Task::Resume(self.shared.clone(), id));
        } else if self.shared.is_temporary() {
            self.set_status(
                StatusKind::Error,
                "cannot switch directories in a temporary run",
            );
        } else if cwd.is_dir() {
            self.effects
                .push(Effect::Host(HostEffect::Exec(crate::relaunch::Plan::new(
                    cwd,
                    &id,
                    self.shared.services().executable().to_owned(),
                    &self.active.info.settings,
                    &self.active.info.preferences.effective,
                ))));
        } else {
            self.set_status(
                StatusKind::Error,
                format!(
                    "session directory no longer exists; run after restoring it: {}",
                    crate::relaunch::command(&cwd, &id)
                ),
            );
        }
    }

    pub(super) fn open(&mut self, settings: Settings, from: OpenFrom) {
        if self.active_task(Kind::Mcp) {
            self.set_status(StatusKind::Info, "wait for the MCP change to finish saving");
            return;
        }
        if self.opening() {
            self.set_status(StatusKind::Info, "session opening is still running");
            return;
        }
        let mut preferences = self.active.info.preferences.clone();
        if self.active.view.is_some() && preferences.effective.service_tier.is_some() {
            Arc::make_mut(&mut preferences).effective.service_tier = None;
        }
        self.start_task(Task::Validate {
            shared: self.shared.clone(),
            settings,
            preferences,
            from,
        });
    }

    pub(super) fn load_models(&mut self, provider: Provider, purpose: CatalogUse) {
        self.start_task(Task::Catalog {
            shared: self.shared.clone(),
            provider,
            purpose,
        });
    }

    pub(super) fn load_providers(&mut self, route: Option<picker::Route>) {
        if self.active.pending_change.is_some() {
            self.set_status(StatusKind::Info, "wait for settings to finish saving");
            return;
        }
        if route.is_none() {
            self.cancel_picker_tasks();
        }
        self.start_task(Task::Providers(self.shared.clone(), route));
    }

    fn step_effort(&mut self, model: &crate::provider::Model, up: bool) {
        let current = &self.active.info.settings;
        if current.reasoning_effort.as_deref() == Some(crate::provider::PERSISTENT) {
            self.set_status(
                StatusKind::Info,
                "use /effort default to leave persistent mode",
            );
            return;
        }
        let choices = model.effort_choices();
        let mut efforts = choices
            .iter()
            .copied()
            .filter(|value| *value != crate::provider::PERSISTENT);
        let at = current
            .reasoning_effort
            .as_deref()
            .or(model.default_effort.as_deref())
            .and_then(|effort| efforts.clone().position(|known| known == effort));
        let next = match (at, up) {
            (None, _) => Some(0),
            (Some(at), true) => Some(at + 1),
            (Some(at), false) => at.checked_sub(1),
        };
        match next.and_then(|index| efforts.nth(index)) {
            Some(effort) => {
                let settings = Settings {
                    reasoning_effort: Some(effort.to_owned()),
                    ..current.clone()
                };
                self.switch(settings);
            }
            None => self.set_status(
                StatusKind::Info,
                if up {
                    "already at the highest effort"
                } else {
                    "already at the lowest effort"
                },
            ),
        }
    }

    pub(super) fn switch(&mut self, settings: Settings) {
        if self.active.view.is_none() {
            self.open(settings, OpenFrom::Start(SessionSource::New));
        } else if self.active.switching != Switching::Idle {
            self.set_status(StatusKind::Info, "wait for the pending model switch");
        } else {
            self.active.switching = Switching::Pending;
            self.send_command(Command::Switch(settings));
        }
    }

    pub(super) fn toggle_mcp(&mut self, name: String) {
        if self.opening() {
            self.set_status(StatusKind::Info, "wait for session opening to finish");
            return;
        }
        if self.active_task(Kind::Mcp) {
            self.set_status(StatusKind::Info, "MCP toggle is still running");
            return;
        }
        if let Some(session) = &self.active.view {
            self.start_task(Task::Mcp {
                name,
                config: self.shared.services().config_dir().to_owned(),
                registry: session.registry(),
            });
        }
    }

    pub(super) fn delete(&mut self, id: &str) {
        if self.active_task(Kind::Delete) {
            self.set_status(StatusKind::Info, "session deletion is still running");
            return;
        }
        if self.active.view.as_ref().is_some_and(|s| s.id() == id) {
            if self.active.turn.is_some() {
                self.set_status(StatusKind::Info, "finish or interrupt the turn first");
                return;
            }
            self.set_status(StatusKind::Info, "opening a replacement session…");
            self.open(
                self.active.info.settings.clone(),
                OpenFrom::DeleteCurrent(id.to_owned()),
            );
            return;
        }
        self.set_status(
            StatusKind::Info,
            "deleting session… deletion may finish after you leave",
        );
        self.start_task(Task::Delete(self.shared.sessions().clone(), id.to_owned()));
    }

    pub(super) fn prefer(&mut self, change: Change) {
        if !change.live() && (self.active.turn.is_some() || self.active_task(Kind::Mcp)) {
            self.set_status(
                StatusKind::Info,
                "finish the turn or MCP change before changing settings",
            );
            return;
        }
        if self.active.pending_change.is_some() {
            self.set_status(StatusKind::Info, "wait for settings to finish saving");
            return;
        }
        if self.active.view.is_none() {
            self.set_status(StatusKind::Info, "open a session to change settings");
            return;
        };
        let ticket = self.work.ticket(Kind::Preferences);
        self.active.pending_change = Some((ticket, change.clone()));
        if let Some(Surface::Picker(picker)) = &mut self.active.surface {
            picker.preference_accepted(&change, ticket);
        }
        self.spawn_task(ticket, Task::Prefer(change));
    }
}
