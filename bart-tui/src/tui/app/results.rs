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
                if let Some(Surface::Picker(picker)) = &mut self.surface
                    && let Some(models) = picker.model_picker()
                    && models.set_login_url(login.url())
                {
                    self.start_task(Task::FinishLogin(self.shared.clone(), login));
                }
            }
            TaskResult::SignedIn(result) => {
                if let Some(Surface::Picker(picker)) = &mut self.surface {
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
                if let Some(pane) = &mut self.agents {
                    match result {
                        Ok(view) => {
                            pane.receive(view);
                            if let Some(Surface::Viewer { live, .. }) = &mut self.surface {
                                live.clone_from(&pane.view.live);
                            }
                        }
                        Err(error) => pane.error = Some(error),
                    }
                    self.sync_agents(0);
                }
            }
            TaskResult::Closed => {}
            TaskResult::Copied(what) => self.set_status(StatusKind::Info, format!("copied {what}")),
            TaskResult::CopyToTerminal { text, what } => {
                self.effects.push(Effect::CopyToTerminal { text, what });
            }
            TaskResult::Failed(error) if ticket.kind == Kind::Preferences => {
                self.preferred(ticket, Err(error));
            }
            TaskResult::Failed(error) => self.set_status(StatusKind::Error, error),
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
                Ok(resumed) => {
                    self.open(resumed.settings, OpenFrom::Resume(Box::new(resumed.record)))
                }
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
                        } else if let Some(Surface::Picker(picker)) = &mut self.surface {
                            picker.route(route, entries);
                        }
                    } else {
                        self.set_picker(Some(Picker::providers(entries, self.session.is_some())));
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
                    self.drafts.files = None;
                    self.set_status(StatusKind::Error, error);
                }
            },
            TaskResult::SkillsLoaded(skills) => self.skills_loaded(skills),
            TaskResult::McpToggled(name, result) => self.mcp_done(&name, result),
            TaskResult::Deleted(id, result) => self.deleted(&id, result),
        }
    }

    pub(super) fn attach_session(&mut self, opened: crate::tui::tasks::Opened) {
        let crate::tui::tasks::Opened {
            mut session,
            id,
            next_paste,
            transcript,
            recent_inputs,
            delete_previous,
        } = opened;
        if self.session.is_some() {
            for kind in [
                Kind::Catalog,
                Kind::Providers,
                Kind::Sessions,
                Kind::Resume,
                Kind::Image,
                Kind::Files,
                Kind::Prepare,
                Kind::Validate,
                Kind::Open,
            ] {
                self.cancel_task(kind);
            }
            let skills = std::mem::take(&mut self.drafts.skills);
            let mut work = std::mem::take(&mut self.work);
            work.preferences = None;
            let effects = std::mem::take(&mut self.effects);
            *self = Self::new(
                session.settings().clone(),
                session.preferences(),
                self.shared.clone(),
                self.geometry.size,
                self.first_run,
            );
            self.drafts.skills = skills;
            self.work = work;
            self.effects = effects;
        }

        self.info.settings = session.settings().clone();
        self.info.name = session.journal().name().map(Clean::new);
        self.info.recording_stopped = session.journal().recording_warning().is_some();
        self.info.confinement = Some(session.tool_context().confinement());
        self.drafts.pastes = Some(session.tool_context().artifacts());
        match next_paste.and_then(|next| {
            self.drafts
                .composer
                .number_pastes(next)
                .map_err(String::from)
        }) {
            Ok(next) => self.drafts.next_paste = next,
            Err(error) => {
                self.drafts.next_paste = usize::MAX;
                self.work.on_open = None;
                self.set_status(StatusKind::Error, error);
            }
        }
        for text in recent_inputs {
            self.remember_input(text);
        }
        self.agents = None;
        self.cancel_task(Kind::Inspect);
        session.interactive();
        self.info.accounting = session.accounting();
        self.replace_transcript(transcript);
        let settings = session.live_settings();
        self.info.preferences = settings.current();
        let context = session.tool_context();
        self.session = Some(SessionView {
            settings,
            id: id.clone(),
            inbox: session.inbox(),
            live: session.live(),
            context,
            jobs: session.jobs(),
        });
        if self.first_run {
            self.first_run = false;
            self.set_picker(Some(Picker::first_run(
                self.info.preferences.effective.clone(),
            )));
            self.load_context();
        }
        self.start_task(Task::Remember(
            self.shared.state.clone(),
            self.info.settings.clone(),
        ));
        let close = self.work.ticket(Kind::Close(self.work.next_ticket));
        self.effects.push(Effect::Open {
            next: Box::new((session, id)),
            close,
            delete_previous,
        });
        if let Some(key) = self.work.on_open.take() {
            self.input(Event::Key(key));
        }
    }

    pub(super) fn models_loaded(
        &mut self,
        purpose: CatalogUse,
        name: String,
        result: Result<Vec<Model>, String>,
    ) {
        match purpose {
            CatalogUse::Settings => {
                if name == self.info.settings.provider.name() {
                    match result {
                        Ok(models) => {
                            if let Some(Surface::Picker(picker)) = &mut self.surface {
                                let model = models
                                    .into_iter()
                                    .find(|m| m.id == self.info.settings.model);
                                picker.context_loaded(
                                    &self.info.settings.provider,
                                    self.info.settings.model.clone(),
                                    model,
                                );
                            }
                        }
                        Err(error) => {
                            if let Some(Surface::Picker(picker)) = &mut self.surface {
                                picker.context_loaded(
                                    &self.info.settings.provider,
                                    self.info.settings.model.clone(),
                                    None,
                                );
                            }
                            self.set_status(
                                StatusKind::Error,
                                format!("cannot list models: {error}"),
                            );
                        }
                    }
                }
                return;
            }
            CatalogUse::Picker => {
                let error = result.as_ref().err().cloned();
                if let Some(Surface::Picker(picker)) = &mut self.surface
                    && picker.models_loaded(&name, result)
                    && let Some(error) = error
                {
                    self.transcript.ui_notice(
                        StatusKind::Error,
                        &Clean::new(&format!("cannot list models for {name}: {error}")),
                    );
                }
                return;
            }
            CatalogUse::Effort | CatalogUse::Step { .. }
                if name != self.info.settings.provider.name() =>
            {
                return;
            }
            CatalogUse::Effort | CatalogUse::Step { .. } => {}
        }
        let current = &self.info.settings;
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
        if let Some(Surface::Picker(Picker::Sessions(picker))) = &self.surface
            && let Some(scope) = picker.missing_scope()
            && !self.active_task(Kind::Sessions)
        {
            self.status.clear();
            self.start_task(Task::Sessions(self.shared.sessions.clone(), scope));
        }
    }

    fn sessions_loaded(
        &mut self,
        scope: picker::Scope,
        result: Result<Vec<crate::record::Summary>, String>,
    ) {
        let Some(Surface::Picker(Picker::Sessions(picker))) = &mut self.surface else {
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
        self.status.clear();
        match result {
            Ok(()) => {
                match &mut self.surface {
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

    pub(super) fn mcp_done(&mut self, name: &str, result: Result<(bool, Option<String>), String>) {
        match result {
            Ok((enabled, warning)) => {
                let state = if enabled {
                    "enabled; it is starting"
                } else {
                    "disabled in this session and future sessions"
                };
                self.status.clear();
                if let Some(warning) = warning {
                    self.set_status(StatusKind::Warning, format!("{name} {state}; {warning}"));
                }
            }
            Err(error) => self.set_status(StatusKind::Error, error),
        }
    }

    pub(super) fn select_session(&mut self, id: String, cwd: PathBuf) {
        if self.active_task(Kind::Mcp) {
            self.set_status(StatusKind::Info, "wait for the MCP change to finish saving");
            return;
        }
        if cwd == self.shared.cwd {
            self.start_task(Task::Resume(self.shared.clone(), id));
        } else if cwd.is_dir() {
            self.effects.push(Effect::Exec(crate::relaunch::Plan::new(
                cwd,
                &id,
                self.shared.executable.clone(),
                &self.info.settings,
                &self.info.preferences.effective,
            )));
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
        let mut preferences = Box::new(self.info.preferences.as_ref().clone());
        if self.session.is_some() {
            preferences.effective.service_tier = None;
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

    pub(super) fn load_context(&mut self) {
        self.load_models(self.info.settings.provider.clone(), CatalogUse::Settings);
    }

    pub(super) fn load_providers(&mut self, route: Option<picker::Route>) {
        if self.work.preferences.is_some() {
            self.set_status(StatusKind::Info, "wait for settings to finish saving");
            return;
        }
        self.cancel_picker_tasks();
        self.start_task(Task::Providers(self.shared.clone(), route));
    }

    fn step_effort(&mut self, model: &crate::provider::Model, up: bool) {
        let current = &self.info.settings;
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
        if self.session.is_none() {
            self.open(settings, OpenFrom::New);
        } else {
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
        if let Some(session) = &self.session {
            self.start_task(Task::Mcp {
                name,
                config: self.shared.store.config_dir().to_owned(),
                registry: session.context.mcp(),
            });
        }
    }

    pub(super) fn delete(&mut self, id: &str) {
        if self.active_task(Kind::Delete) {
            self.set_status(StatusKind::Info, "session deletion is still running");
            return;
        }
        if self.session.as_ref().is_some_and(|s| s.id == id) {
            if self.turn.is_some() {
                self.set_status(StatusKind::Info, "finish or interrupt the turn first");
                return;
            }
            self.set_status(StatusKind::Info, "opening a replacement session…");
            self.open(
                self.info.settings.clone(),
                OpenFrom::DeleteCurrent(id.to_owned()),
            );
            return;
        }
        self.set_status(
            StatusKind::Info,
            "deleting session… deletion may finish after you leave",
        );
        self.start_task(Task::Delete(self.shared.sessions.clone(), id.to_owned()));
    }

    pub(super) fn prefer(&mut self, change: Change) {
        if !change.live() && (self.turn.is_some() || self.active_task(Kind::Mcp)) {
            self.set_status(
                StatusKind::Info,
                "finish the turn or MCP change before changing settings",
            );
            return;
        }
        if self.work.preferences.is_some() {
            self.set_status(StatusKind::Info, "wait for settings to finish saving");
            return;
        }
        let Some(session) = &self.session else {
            self.set_status(StatusKind::Info, "open a session to change settings");
            return;
        };
        let ticket = self.work.ticket(Kind::Preferences);
        self.work.preferences = Some((ticket, change.clone()));
        if let Some(Surface::Picker(picker)) = &mut self.surface {
            picker.preference_accepted(&change, ticket);
        }
        if change.live() {
            self.spawn_task(ticket, Task::Prefer(session.settings.clone(), change));
        } else {
            self.send_command(Command::Prefer(change, ticket));
        }
    }
}
