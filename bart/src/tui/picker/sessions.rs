use super::{Choice, Purpose};
use crate::tui::widgets::confirm::FrameStamp;
use crate::{
    record::Summary,
    tui::{
        text::Clean,
        widgets::{
            confirm::{Actions, Confirm},
            menu::{Hint, Menu, Section, row},
        },
    },
};
use ratatui::style::Style;
use std::time::{Duration, SystemTime};
use termina::event::{KeyCode, KeyEvent, Modifiers};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum Scope {
    Here,
    All,
}

enum Inventory {
    Loading,
    Here(Vec<Summary>),
    All(Vec<Summary>),
}

pub(in crate::tui) struct SessionPicker {
    purpose: Purpose,
    inventory: Inventory,
    current: Option<String>,
    scope: Scope,
    menu: Menu,
    pub(super) confirm: Option<(String, Confirm)>,
}
impl SessionPicker {
    pub(super) fn new(purpose: Purpose, current: Option<String>) -> Self {
        let mut picker = Self {
            purpose,
            inventory: Inventory::Loading,
            current,
            scope: Scope::Here,
            menu: Menu::default(),
            confirm: None,
        };
        picker.refresh();
        picker
    }

    pub(in crate::tui) fn loaded(&mut self, scope: Scope, mut sessions: Vec<Summary>) {
        if matches!((&self.inventory, scope), (Inventory::All(_), Scope::Here)) {
            return;
        }
        sessions.retain(|s| {
            Some(&s.id) != self.current.as_ref() || (self.purpose == Purpose::Delete && s.here)
        });
        let selected = self.menu.selected_key().map(str::to_owned);
        self.inventory = match scope {
            Scope::Here => Inventory::Here(sessions),
            Scope::All => Inventory::All(sessions),
        };
        self.refresh();
        if let Some(key) = selected {
            self.menu.select_key(&key);
        }
    }

    pub(in crate::tui) fn missing_scope(&self) -> Option<Scope> {
        match (&self.inventory, self.scope) {
            (Inventory::Loading, _) => Some(Scope::Here),
            (Inventory::Here(_), Scope::All) => Some(Scope::All),
            _ => None,
        }
    }

    fn sessions(&self) -> &[Summary] {
        match &self.inventory {
            Inventory::Loading => &[],
            Inventory::Here(sessions) | Inventory::All(sessions) => sessions,
        }
    }

    pub(in crate::tui) fn show_here(&mut self) {
        self.scope = Scope::Here;
        self.refresh();
    }

    fn refresh(&mut self) {
        let all = self.scope == Scope::All;
        self.menu.clip_note_start = all;
        self.menu.title = format!(
            "{} a session · {}",
            if self.purpose == Purpose::Resume {
                "resume"
            } else {
                "delete"
            },
            if all {
                "all directories"
            } else {
                "this directory"
            }
        );
        self.menu.hints = &[
            Hint::Rows("Enter", "choose"),
            Hint::Back("close"),
            Hint::Always("Tab", "scope"),
            Hint::Rows("↑↓", "move"),
            Hint::Always("Type", "filter"),
        ];
        if self.missing_scope().is_some() {
            self.menu.feedback = "Loading sessions…".into();
            self.menu.set_sections(Vec::new());
            return;
        }
        self.menu.feedback.clear();
        let rows = self
            .sessions()
            .iter()
            .filter(|s| all || s.here)
            .map(|session| {
                let (preview, note) = session.description.as_ref().map_or_else(
                    |_| (session.id.as_str(), "unreadable · Ctrl+O".into()),
                    |d| {
                        (
                            if d.preview.is_empty() {
                                "(no messages)"
                            } else {
                                &d.preview
                            },
                            if all {
                                d.meta.cwd.display().to_string()
                            } else {
                                format!("{} · {}", d.meta.provider, d.meta.model)
                            },
                        )
                    },
                );
                let current = Some(&session.id) == self.current.as_ref();
                let mut r = row(
                    &session.id,
                    &format!(
                        "{note}{}",
                        if session.in_use && !current {
                            " · open or inaccessible"
                        } else {
                            ""
                        }
                    ),
                    current
                        || !session.in_use
                            && (self.purpose == Purpose::Delete || session.description.is_ok()),
                );
                if all
                    && (!session.in_use || current)
                    && let Ok(description) = &session.description
                {
                    r.note_style = crate::tui::links::style(
                        Style::new(),
                        crate::tui::links::file(&description.meta.cwd),
                    );
                }
                let marker = if current { "[current session] " } else { "" };
                r.label = Clean::new(&format!("{marker}{}  {preview}", age(session.modified)));
                r
            })
            .collect();
        self.menu.set_sections(vec![Section {
            title: Clean::default(),
            rows,
        }]);
    }
    pub(super) fn remove(&mut self, id: &str) -> bool {
        let selected = self
            .menu
            .selected_key()
            .filter(|key| *key != id)
            .map(str::to_owned);
        let keep = match &mut self.inventory {
            Inventory::Loading => return true,
            Inventory::Here(sessions) => {
                sessions.retain(|s| s.id != id);
                true
            }
            Inventory::All(sessions) => {
                sessions.retain(|s| s.id != id);
                !sessions.is_empty()
            }
        };
        self.refresh();
        if let Some(key) = selected {
            self.menu.select_key(&key);
        }
        keep
    }
    pub(super) fn menu(&self) -> &Menu {
        &self.menu
    }
    pub(super) fn paste(&mut self, text: &str) -> Result<(), &'static str> {
        if self.confirm.is_some() {
            Err("paste refused during confirmation")
        } else {
            self.menu.paste(text)
        }
    }
    pub(super) fn key(&mut self, key: KeyEvent, frame: Option<FrameStamp>) -> Choice {
        if let Some(choice) = super::confirmation(&mut self.confirm, key, frame, Choice::Delete) {
            return choice;
        }
        if key.code == KeyCode::Tab {
            self.scope = match self.scope {
                Scope::Here => Scope::All,
                Scope::All => Scope::Here,
            };
            self.menu.selected = 0;
            self.refresh();
            return Choice::SessionScope;
        }
        if key.code == KeyCode::Char('o') && key.modifiers.contains(Modifiers::CONTROL) {
            let selected = self.menu.selected_key();
            return self
                .sessions()
                .iter()
                .find(|s| Some(s.id.as_str()) == selected)
                .and_then(|s| s.description.as_ref().err())
                .map_or(Choice::Stay, |e| Choice::Details(e.clone()));
        }
        match self.menu.key(key).into() {
            Choice::Back => Choice::Cancelled,
            Choice::Activate(id) => {
                let Some(session) = self.sessions().iter().find(|s| s.id == id) else {
                    return Choice::Stay;
                };
                let current = Some(&id) == self.current.as_ref();
                if session.in_use && !current {
                    return Choice::Stay;
                }
                if self.purpose == Purpose::Resume {
                    return session
                        .description
                        .as_ref()
                        .map_or(Choice::Stay, |d| Choice::Resume(id, d.meta.cwd.clone()));
                }
                let (preview, directory) = session.description.as_ref().map_or_else(
                    |_| {
                        (
                            "unreadable (Ctrl+O for details)".into(),
                            "unreadable".into(),
                        )
                    },
                    |d| {
                        (
                            crate::tui::text::clip_end(&d.preview, 80),
                            d.meta.cwd.display().to_string(),
                        )
                    },
                );
                let replacement = if current {
                    "Current session: a fresh session will open before deletion.\n"
                } else {
                    ""
                };
                let confirm = Confirm::new(
                    &Clean::new(&format!(
                        "{replacement}Delete session ID: {id}\nDirectory: {directory}\nPreview: {preview}\nSession record and output are permanently deleted. External files and effects are not undone."
                    )),
                    Actions::Accept("delete"),
                );
                self.confirm = Some((id, confirm));
                Choice::Stay
            }
            other => other,
        }
    }
}
fn age(then: SystemTime) -> String {
    let seconds = SystemTime::now()
        .duration_since(then)
        .unwrap_or(Duration::ZERO)
        .as_secs();
    match seconds {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", seconds / 60),
        3600..86400 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_delete_exception_does_not_unlock_other_rows_or_change_resume_scope() {
        let summary = |id: &str, here, in_use| Summary {
            id: id.to_owned(),
            here,
            in_use,
            modified: SystemTime::now(),
            description: Err("unreadable".into()),
        };
        let list = vec![
            summary("active", true, true),
            summary("locked", true, true),
            summary("away", false, false),
        ];
        let key = |code| KeyEvent::new(code, Modifiers::NONE);
        let mut resume = SessionPicker::new(Purpose::Resume, Some("active".into()));
        resume.loaded(Scope::All, list.clone());
        resume.paste("active").unwrap();
        assert_eq!(resume.menu().selected_key(), None);
        let mut delete = SessionPicker::new(Purpose::Delete, Some("active".into()));
        delete.loaded(Scope::All, list);
        delete.paste("locked").unwrap();
        assert_eq!(delete.menu().selected_key(), Some("locked"));
        delete.key(key(KeyCode::Enter), None);
        assert!(delete.confirm.is_none());
        delete.key(key(KeyCode::Escape), None);
        delete.paste("away").unwrap();
        assert_eq!(delete.menu().selected_key(), None);
        delete.key(key(KeyCode::Tab), None);
        delete.key(key(KeyCode::Enter), None);
        assert!(matches!(delete.confirm, Some((ref id, _)) if id == "away"));
    }

    #[test]
    fn lazy_scope_loading_and_removal_preserve_open_picker_and_selection() {
        let summary = |id: &str, here| Summary {
            id: id.to_owned(),
            here,
            in_use: false,
            modified: SystemTime::now(),
            description: Ok(crate::record::Description {
                meta: crate::record::Meta {
                    cwd: if here { "/here".into() } else { "/away".into() },
                    provider: "p".into(),
                    model: "m".into(),
                    effort: None,
                },
                preview: id.into(),
            }),
        };
        let key = |code| KeyEvent::new(code, Modifiers::NONE);
        let mut picker = SessionPicker::new(Purpose::Delete, None);
        assert_eq!(picker.missing_scope(), Some(Scope::Here));
        picker.paste("abc").unwrap();
        let backend = ratatui::backend::TestBackend::new(60, 12);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| picker.menu().draw(frame, frame.area(), None))
            .unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(rendered.contains("Loading sessions…"));
        assert!(!rendered.contains("No matches"));
        assert!(picker.remove("earlier"));

        picker.key(key(KeyCode::Escape), None);
        picker.loaded(Scope::Here, vec![summary("h1", true), summary("h2", true)]);
        assert_eq!(picker.missing_scope(), None);
        picker.key(key(KeyCode::Down), None);
        assert_eq!(picker.menu().selected_key(), Some("h2"));

        picker.loaded(
            Scope::All,
            vec![
                summary("h1", true),
                summary("h2", true),
                summary("a1", false),
            ],
        );
        assert_eq!(picker.menu().selected_key(), Some("h2"));
        assert_eq!(picker.missing_scope(), None);

        let mut here_only = SessionPicker::new(Purpose::Delete, None);
        here_only.loaded(Scope::Here, vec![summary("only-here", true)]);
        assert!(here_only.remove("only-here"));
        here_only.key(key(KeyCode::Tab), None);
        assert_eq!(here_only.missing_scope(), Some(Scope::All));
        here_only.loaded(Scope::All, vec![summary("a1", false)]);
        assert!(!here_only.remove("a1"));
    }
}
