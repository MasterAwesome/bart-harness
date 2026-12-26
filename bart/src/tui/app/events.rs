use super::*;

impl App {
    pub(super) fn agent_event(
        &mut self,
        update: UiEvent,
        width: u16,
    ) -> Vec<crate::tui::transcript::Block> {
        let mut done = Vec::new();
        if matches!(update, UiEvent::Switched(_)) {
            self.active.switching = Switching::Idle;
        }
        match update {
            UiEvent::RegistryReplaced => self.effects.push(Effect::RebindRegistry),
            UiEvent::Accounting(accounting) => self.active.info.accounting = accounting,
            UiEvent::Limits(limits) => self.active.info.limits = Some(limits),
            UiEvent::Switched(Ok(settings)) => {
                if let Some(session) = &self.active.view {
                    self.active.info.preferences = session.preferences();
                }
                self.start_task(Task::Remember(
                    self.shared.state().to_owned(),
                    settings.clone(),
                ));
                self.active.info.settings = settings;
                self.active.info.limits = None;
                self.cancel_task(Kind::SettingsModel);
                if let Some(
                    Surface::Picker(Picker::Settings(picker))
                    | Surface::Viewer {
                        picker: Some(Picker::Settings(picker)),
                        ..
                    },
                ) = &mut self.active.surface
                {
                    picker.switched(&self.active.info.preferences.effective);
                    self.load_settings_model();
                }
            }
            UiEvent::Switched(Err(error)) | UiEvent::Rewound(Err(error)) => {
                self.set_status(StatusKind::Error, error)
            }
            UiEvent::Notice(message) => {
                done.extend(
                    self.active
                        .transcript
                        .apply(UiEvent::MessageBoundary, width),
                );
                done.push(
                    self.active
                        .transcript
                        .notice(Text::from(Clean::new(&format!("  {message}")))),
                );
            }
            UiEvent::Started(input) => {
                if let Some(id) = input {
                    self.active.drafts.take_submission(&id);
                }
                self.active.turn = Some(Turn::new());
                if let Some(Surface::Picker(Picker::Settings(settings))) = &mut self.active.surface
                {
                    settings.set_running(true);
                }
            }
            UiEvent::Renamed(name) => self.active.info.name = Some(Clean::new(&name)),
            UiEvent::Ended { error, rejected } => {
                let unknown = matches!(error, Some(crate::agent::Error::UnknownWindow(_)));
                let error = error.map(|error| format!("bart: {error}"));
                done.extend(self.active.transcript.end(error.as_deref(), width));
                self.active.status.clear();
                if error.is_some() || !rejected.is_empty() {
                    self.cancel_task(Kind::Prepare);
                    self.restore_steers(rejected);
                }
                if unknown {
                    self.set_picker(Some(Picker::window(
                        self.active.info.preferences.effective.clone(),
                        self.active.info.mcp_retry.clone(),
                    )));
                }
                self.end_turn();
            }
            UiEvent::Interrupted { resend, rejected } => {
                self.end_turn();
                self.active.status.clear();
                done.extend(self.active.transcript.end(Some("interrupted"), width));
                if !resend {
                    self.cancel_task(Kind::Prepare);
                }
                if !resend || !rejected.is_empty() {
                    self.restore_steers(rejected);
                }
            }
            UiEvent::Delivering { text, skills } => {
                done.push(self.active.transcript.user(&text, &skills, false));
            }
            UiEvent::Messages(messages) if messages.is_empty() => {
                self.set_status(StatusKind::Info, "no message to rewind to")
            }
            UiEvent::Messages(messages) => self.set_picker(Some(Picker::messages(messages))),
            UiEvent::Rewound(Ok((text, snapshot, accounting))) => {
                self.start_task(Task::Rewind(text, snapshot, accounting));
            }
            event => return self.activity(event, width),
        }
        done
    }

    fn end_turn(&mut self) {
        self.active.turn = None;
        match &mut self.active.surface {
            Some(Surface::Approval(approval)) if !approval.delegated => self.active.surface = None,
            Some(Surface::Picker(Picker::Settings(settings))) => {
                settings.set_running(false);
                self.load_settings_model();
            }
            _ => {}
        }
    }

    pub(super) fn preferred(&mut self, ticket: Ticket, result: Result<Option<String>, String>) {
        let Some((_, applied_change)) = self
            .active
            .pending_change
            .take_if(|(pending, _)| *pending == ticket)
        else {
            return;
        };
        let Some(session) = &self.active.view else {
            return;
        };
        match result {
            Ok(warning) => {
                let preferences = session.preferences();
                let selected_python = matches!(
                    applied_change,
                    Change::Python(crate::preferences::Python::Custom(_))
                );
                self.active.info.confinement = Some(session.confinement());
                self.active.info.mcp_retry = if session.mcp_pending() {
                    Some(applied_change)
                        .filter(|change| matches!(change, Change::Sandbox(_) | Change::Network(_)))
                        .or_else(|| self.active.info.mcp_retry.clone())
                        .or(Some(Change::Sandbox(
                            preferences.effective.permissions.sandbox.enabled,
                        )))
                } else {
                    None
                };
                let (prompted, unsaved_edit) = match &mut self.active.surface {
                    Some(Surface::Picker(picker)) => picker.preferences_saved(
                        &preferences.effective,
                        self.active.info.mcp_retry.clone(),
                        ticket,
                    ),
                    _ => (false, false),
                };
                self.active
                    .transcript
                    .set_display(preferences.effective.reasoning_summaries);
                self.active.info.preferences = preferences;
                if prompted {
                    self.set_picker(None);
                }
                self.active.status.clear();
                if warning.is_some() || unsaved_edit {
                    let mut notice = warning.unwrap_or_default();
                    if self.active.info.mcp_retry.is_some() && !notice.is_empty() {
                        notice.push_str("; retry via MCP restart in /settings");
                    }
                    if unsaved_edit {
                        if !notice.is_empty() {
                            notice.push_str("; ");
                        }
                        notice.push_str("current context edit is unsaved");
                    }
                    self.set_status(StatusKind::Warning, notice);
                } else if selected_python {
                    self.set_status(StatusKind::Info, "Custom Python interpreter selected.");
                } else if prompted {
                    self.set_status(
                        StatusKind::Info,
                        "context window saved; send your message again",
                    );
                }
            }
            Err(error) => {
                if let Some(Surface::Picker(picker)) = &mut self.active.surface {
                    picker.preference_failed();
                }
                self.set_status(StatusKind::Error, error);
            }
        }
    }

    fn activity(&mut self, activity: UiEvent, width: u16) -> Vec<crate::tui::transcript::Block> {
        match &activity {
            UiEvent::CompactionNoop => self.set_status(StatusKind::Info, "Context unchanged."),
            UiEvent::WaitingForReset { message, .. } => self.set_status(
                StatusKind::Info,
                format!("{message} · waiting for reset · Esc cancels"),
            ),
            UiEvent::Retrying {
                message,
                delay,
                discarded,
            } => self.active.status.set(
                StatusKind::Warning,
                Clean::new(&format!(
                    "{}retrying in {:.1}s · {message}",
                    if *discarded {
                        "response discarded · "
                    } else {
                        ""
                    },
                    delay.as_secs_f64()
                )),
                Some(*delay),
            ),
            UiEvent::RecordingStopped(message) => {
                self.active.info.recording_stopped = true;
                self.set_status(StatusKind::Warning, message);
            }
            UiEvent::Steered(input) => {
                self.active.drafts.take_submission(&input.id());
            }
            UiEvent::Approval(answer) if answer.pending() => {
                if matches!(
                    self.active.surface,
                    Some(Surface::Picker(Picker::Settings(_)))
                ) && let Some(turn) = &mut self.active.turn
                {
                    turn.waiting = Some(answer.clone());
                    self.set_status(StatusKind::Info, "approval waiting · Esc to review");
                } else {
                    self.set_picker(None);
                    self.set_approval(answer.clone(), None);
                }
            }
            _ => {}
        }
        if let Some(turn) = &mut self.active.turn {
            turn.progress.activity(&activity);
        }
        self.active.transcript.apply(activity, width)
    }
}
