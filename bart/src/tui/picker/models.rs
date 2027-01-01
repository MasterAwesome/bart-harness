use crate::tui::text::Clean;
use crate::tui::widgets::menu::{Hint, Menu, Row, Section, row};
use ratatui::style::Style;
use termina::event::KeyEvent;

use super::{Choice, DEFAULT_EFFORT, Entry, Route};
use crate::preferences::Change;
use crate::provider::{
    Generation, GenerationMethod, GenerationSupport, Generator, Model, Provider, Visibility,
};

#[derive(Clone)]
struct Renderer {
    kind: Generation,
    provider: Provider,
    model: String,
    choices: Vec<GenerationMethod>,
    voices: Vec<String>,
}

impl Renderer {
    fn select(&self, method: GenerationMethod, voice: Option<String>) -> Choice {
        Choice::Prefer(Change::Generator(
            self.kind,
            Some(Generator::Model {
                provider: self.provider.name().into(),
                model: self.model.clone(),
                method,
                voice,
            }),
        ))
    }
}

#[derive(Default)]
struct ModelList {
    listed: Vec<Model>,
    unverified: Vec<Model>,
    manual: bool,
}

impl ModelList {
    fn new(models: Vec<Model>, provider: &Provider, route: Option<Route>) -> Self {
        let include_hidden = matches!(route, Some(Route::Reviewer | Route::Search));
        let visible = models.into_iter().filter(|model| {
            !model.id.trim().is_empty()
                && (include_hidden || model.visibility == Visibility::Listed)
        });
        let Some(Route::Generator(kind)) = route else {
            return Self {
                listed: visible.collect(),
                ..Self::default()
            };
        };
        let mut choices = Self::default();
        for model in visible {
            match provider.generation_support(&model, kind) {
                GenerationSupport::Advertised => choices.listed.push(model),
                GenerationSupport::Unverified => choices.unverified.push(model),
                GenerationSupport::Unsupported => {}
            }
        }
        choices
    }

    fn visible(&self) -> &[Model] {
        if self.manual {
            &self.unverified
        } else {
            &self.listed
        }
    }

    fn rows(&self) -> Vec<Row> {
        let mut rows = self
            .visible()
            .iter()
            .map(|model| row(&model.id, model.name.as_deref().unwrap_or_default(), true))
            .collect::<Vec<_>>();
        if !self.manual && !self.unverified.is_empty() {
            rows.push(Row {
                label: Clean::literal("Choose manually…"),
                ..row("", "Output support unverified", true)
            });
        }
        rows
    }
}

enum Models {
    Loading,
    Ready(ModelList),
    Failed(Clean),
}

enum Stage {
    Providers,
    SigningIn(Provider, Option<reqwest::Url>),
    Models { provider: Provider, models: Models },
    Efforts { provider: Provider, model: Model },
    Methods(Renderer),
    Voices(Renderer, GenerationMethod),
}

pub(in crate::tui) struct ModelPicker {
    entries: Vec<Entry>,
    stage: Stage,
    menu: Menu,
    pub(super) route: Option<Route>,
    cancellable: bool,
}

impl ModelPicker {
    pub(super) fn providers(
        mut entries: Vec<Entry>,
        cancellable: bool,
        route: Option<Route>,
    ) -> Self {
        entries.sort_by_key(|entry| !entry.ready);
        let mut picker = Self {
            entries,
            stage: Stage::Providers,
            menu: Menu::default(),
            route,
            cancellable,
        };
        picker.refresh();
        picker
    }

    pub(super) fn efforts(provider: Provider, model: Model, current: Option<&str>) -> Self {
        let selected = current
            .and_then(|effort| {
                model
                    .effort_choices()
                    .iter()
                    .position(|known| *known == effort)
            })
            .map_or(0, |index| index + 1);
        let mut picker = Self {
            entries: Vec::new(),
            stage: Stage::Efforts { provider, model },
            menu: Menu::default(),
            route: None,
            cancellable: true,
        };
        picker.menu.selected = selected;
        picker.refresh();
        picker
    }

    pub(super) fn cancellable(&self) -> bool {
        self.cancellable
    }

    pub(in crate::tui) fn set_login_url(&mut self, url: &reqwest::Url) -> bool {
        let Stage::SigningIn(_, link) = &mut self.stage else {
            return false;
        };
        *link = Some(url.clone());
        self.refresh();
        true
    }

    pub(in crate::tui) fn finish_sign_in(&mut self, success: bool) -> Choice {
        let Stage::SigningIn(provider, _) = &self.stage else {
            return Choice::Stay;
        };
        let provider = provider.clone();
        self.stage = Stage::Providers;
        let next = if success {
            if let Some(entry) = self.entries.iter_mut().find(|e| e.provider == provider) {
                entry.ready = true;
            }
            self.select_provider(provider.clone())
        } else {
            Choice::Stay
        };
        self.refresh();
        if !success {
            self.menu.select_key(provider.name());
        }
        next
    }

    fn select_provider(&mut self, provider: Provider) -> Choice {
        self.menu.reset();
        if let Some(Route::Generator(kind)) = self.route
            && provider.hosted_only(kind)
        {
            let generator = Generator::Hosted {
                provider: provider.name().into(),
            };
            return Choice::Prefer(Change::Generator(kind, Some(generator)));
        }
        self.stage = Stage::Models {
            provider: provider.clone(),
            models: Models::Loading,
        };
        Choice::Load(provider)
    }

    pub(super) fn models_loaded(&mut self, name: &str, result: Result<Vec<Model>, String>) -> bool {
        if let Stage::Models { provider, models } = &mut self.stage
            && provider.name() == name
            && matches!(models, Models::Loading)
        {
            *models = match result {
                Ok(list) if list.is_empty() && matches!(self.route, Some(Route::Generator(_))) => {
                    Models::Failed(Clean::literal("No models listed"))
                }
                Ok(list) => Models::Ready(ModelList::new(list, provider, self.route)),
                Err(error) => Models::Failed(Clean::new(&error)),
            };
            self.menu.selected = 0;
            self.refresh();
            return true;
        }
        false
    }

    fn rows(&self) -> Vec<Row> {
        match &self.stage {
            Stage::Providers => self
                .entries
                .iter()
                .map(|entry| {
                    let hosted = matches!(self.route, Some(Route::Generator(kind)) if entry.provider.hosted_only(kind));
                    let note = if !entry.ready {
                        if entry.provider.auth() == crate::provider::Auth::Chatgpt {
                            "· Enter to sign in".into()
                        } else {
                            format!("not logged in · {}", entry.provider.login_hint())
                        }
                    } else if hosted {
                        GenerationMethod::Hosted.label().into()
                    } else {
                        entry
                            .provider
                            .endpoint()
                            .map_or_else(|| "claude -p provider".into(), ToString::to_string)
                    };
                    Row {
                        label: Clean::new(
                            if entry.provider.auth() == crate::provider::Auth::Chatgpt {
                                "ChatGPT"
                            } else {
                                entry.provider.label()
                            },
                        ),
                        note_style: crate::tui::links::style(
                            Style::new(),
                            entry.provider.endpoint().filter(|_| entry.ready && !hosted).cloned(),
                        ),
                        ..row(
                            entry.provider.name(),
                            &note,
                            entry.ready || entry.provider.auth() == crate::provider::Auth::Chatgpt,
                        )
                    }
                })
                .collect(),
            Stage::Models {
                models: Models::Ready(list),
                ..
            } => list.rows(),
            Stage::Models {
                models: Models::Failed(_),
                ..
            } => {
                let id = &self.menu.filter;
                if matches!(self.route, Some(Route::Generator(_))) && !id.trim().is_empty() {
                    vec![row(id, "model ID", true)]
                } else {
                    vec![row("Retry", "", true)]
                }
            }
            Stage::Models { .. } | Stage::SigningIn(..) => Vec::new(),
            Stage::Voices(renderer, _) if renderer.voices.is_empty() => {
                let id = self.menu.filter.trim();
                vec![row(
                    if id.is_empty() {
                        "Use provider default"
                    } else {
                        id
                    },
                    "",
                    true,
                )]
            }
            Stage::Voices(renderer, _) => {
                renderer.voices.iter().map(|id| row(id, "", true)).collect()
            }
            Stage::Methods(renderer) => renderer
                .choices
                .iter()
                .map(|method| row(method.label(), "", true))
                .collect(),
            Stage::Efforts { model, .. } => std::iter::once(DEFAULT_EFFORT)
                .chain(model.effort_choices())
                .map(|effort| {
                    let default = model.default_effort.as_deref() == Some(effort);
                    let note = if effort == crate::provider::PERSISTENT {
                        "extended task mode · may use more time and tokens"
                    } else if default {
                        "default"
                    } else {
                        ""
                    };
                    row(effort, note, true)
                })
                .collect(),
        }
    }

    pub(super) fn paste(&mut self, text: &str) -> Result<(), &'static str> {
        if matches!(self.stage, Stage::SigningIn(..)) {
            return Err("Sign-in is already in progress");
        }
        self.menu.paste(text)?;
        self.refresh_entry();
        Ok(())
    }

    fn refresh_entry(&mut self) {
        if matches!(&self.stage, Stage::Voices(renderer, _) if renderer.voices.is_empty())
            || matches!(self.route, Some(Route::Generator(_)))
                && matches!(
                    self.stage,
                    Stage::Models {
                        models: Models::Failed(_),
                        ..
                    }
                )
        {
            self.refresh();
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Choice {
        if let Stage::SigningIn(_, Some(url)) = &self.stage
            && key.code == termina::event::KeyCode::Char('c')
            && key.modifiers.is_empty()
        {
            return Choice::CopyLoginLink(url.to_string());
        }
        if matches!(self.stage, Stage::SigningIn(..)) && key.code != termina::event::KeyCode::Escape
        {
            return Choice::Stay;
        }
        let outcome = self.menu.key(key).into();
        self.refresh_entry();
        match outcome {
            Choice::Back => {
                let choice = self.back();
                self.refresh();
                choice
            }
            Choice::Activate(value) => {
                let choice = self.choose(&value);
                self.refresh();
                match (self.route, choice) {
                    (Some(Route::Search), Choice::Chosen(s)) => {
                        Choice::Prefer(Change::Search(Some(s.choice())))
                    }
                    (Some(Route::Reviewer), Choice::Chosen(s)) => {
                        Choice::Prefer(Change::Reviewer(s.choice()))
                    }
                    (_, choice) => choice,
                }
            }
            other => other,
        }
    }

    fn back(&mut self) -> Choice {
        self.menu.reset();
        match &mut self.stage {
            Stage::SigningIn(..) => self.stage = Stage::Providers,
            Stage::Models {
                models: Models::Ready(list),
                ..
            } if list.manual => {
                list.manual = false;
            }
            Stage::Models { .. } if !self.entries.is_empty() => self.stage = Stage::Providers,
            Stage::Voices(renderer, _) if renderer.choices.len() > 1 => {
                self.stage = Stage::Methods(renderer.clone());
            }
            Stage::Efforts { provider, .. }
            | Stage::Methods(Renderer { provider, .. })
            | Stage::Voices(Renderer { provider, .. }, _)
                if !self.entries.is_empty() =>
            {
                let provider = provider.clone();
                self.stage = Stage::Models {
                    provider: provider.clone(),
                    models: Models::Loading,
                };
                return Choice::Load(provider);
            }
            _ if self.cancellable => return Choice::Cancelled,
            _ => {}
        }
        Choice::Back
    }

    fn renderer(&mut self, renderer: Renderer) -> Choice {
        self.menu.reset();
        if let [method] = renderer.choices.as_slice() {
            let method = *method;
            return self.method(renderer, method);
        }
        self.stage = Stage::Methods(renderer);
        Choice::Stay
    }

    fn method(&mut self, renderer: Renderer, method: GenerationMethod) -> Choice {
        if renderer.kind != Generation::Audio {
            return renderer.select(method, None);
        }
        self.menu.reset();
        self.stage = Stage::Voices(renderer, method);
        Choice::Stay
    }

    fn choose(&mut self, value: &str) -> Choice {
        match &mut self.stage {
            Stage::Providers => {
                let Some(entry) = self
                    .entries
                    .iter()
                    .find(|entry| entry.provider.name() == value)
                else {
                    return Choice::Stay;
                };
                if !entry.ready && entry.provider.auth() == crate::provider::Auth::Chatgpt {
                    self.menu.reset();
                    self.stage = Stage::SigningIn(entry.provider.clone(), None);
                    return Choice::SignIn;
                }
                if !entry.ready {
                    return Choice::NeedsLogin(entry.provider.login_hint());
                }
                self.select_provider(entry.provider.clone())
            }
            Stage::Models {
                provider,
                models: Models::Ready(list),
            } => {
                if value.is_empty() && !list.unverified.is_empty() {
                    list.manual = true;
                    self.menu.reset();
                    return Choice::Stay;
                }
                let Some(model) = list.visible().iter().find(|model| model.id == value) else {
                    return Choice::Stay;
                };
                let provider = provider.clone();
                if let Some(Route::Generator(kind)) = self.route {
                    let renderer = Renderer {
                        choices: provider.generation_options(model, kind).collect(),
                        provider,
                        kind,
                        model: model.id.clone(),
                        voices: model.voices.clone(),
                    };
                    return self.renderer(renderer);
                }
                if model.effort_choices().is_empty() {
                    return Choice::Chosen(crate::agent::Settings {
                        provider,
                        model: model.id.clone(),
                        reasoning_effort: None,
                    });
                }
                self.menu.reset();
                self.menu.selected = default_effort(model);
                self.stage = Stage::Efforts {
                    provider,
                    model: model.clone(),
                };
                Choice::Stay
            }
            Stage::Models {
                provider,
                models: Models::Failed(_),
            } => {
                let provider = provider.clone();
                if let Some(Route::Generator(kind)) = self.route
                    && !self.menu.filter.trim().is_empty()
                {
                    return self.renderer(Renderer {
                        choices: provider.generation_methods(kind).to_vec(),
                        provider,
                        kind,
                        model: value.trim().to_owned(),
                        voices: Vec::new(),
                    });
                }
                self.menu.selected = 0;
                self.stage = Stage::Models {
                    provider: provider.clone(),
                    models: Models::Loading,
                };
                Choice::Load(provider)
            }
            Stage::Models { .. } | Stage::SigningIn(..) => Choice::Stay,
            Stage::Methods(renderer) => {
                let Some(&method) = renderer.choices.iter().find(|m| m.label() == value) else {
                    return Choice::Stay;
                };
                let renderer = renderer.clone();
                self.method(renderer, method)
            }
            Stage::Voices(renderer, method) => {
                let id = if renderer.voices.is_empty() {
                    self.menu.filter.trim()
                } else {
                    value
                };
                renderer.select(*method, (!id.is_empty()).then(|| id.to_owned()))
            }
            Stage::Efforts { provider, model } => Choice::Chosen(crate::agent::Settings {
                provider: provider.clone(),
                model: model.id.clone(),
                reasoning_effort: (value != DEFAULT_EFFORT).then(|| value.to_owned()),
            }),
        }
    }

    fn title(&self) -> String {
        match &self.stage {
            Stage::SigningIn(..) => "ChatGPT › sign in".into(),
            Stage::Providers => "choose a provider".to_owned(),
            Stage::Models {
                provider,
                models: Models::Ready(list),
            } if list.manual => {
                format!("{} › unverified models", provider.label())
            }
            Stage::Models { provider, .. } => format!("{} › models", provider.label()),
            Stage::Methods(renderer) => format!("{} › choose an operation", renderer.model),
            Stage::Voices(renderer, _) => format!("{} › voice", renderer.model),
            Stage::Efforts { provider, model } => format!(
                "{} › {} › choose a reasoning effort",
                provider.label(),
                model.id
            ),
        }
    }

    pub(super) fn menu(&self) -> &Menu {
        &self.menu
    }
    fn refresh(&mut self) {
        self.menu.title = match self.route {
            Some(route) => format!("{} › {}", route.title(), self.title()),
            None => self.title(),
        };
        self.menu.body = match &self.stage {
            Stage::SigningIn(_, Some(url)) => Some(format!(
                "If your browser didn’t open, use this link:\n{url}"
            )),
            _ => None,
        };
        self.menu.feedback = match &self.stage {
            Stage::SigningIn(..) => "Waiting for sign-in in your browser…".into(),
            Stage::Voices(renderer, _) if renderer.voices.is_empty() => {
                "Type a voice ID if required, or leave blank for the provider default.".into()
            }
            Stage::Models {
                models: Models::Loading,
                ..
            } => "Loading models…".into(),
            Stage::Models {
                models: Models::Ready(models),
                ..
            } if models.manual => {
                "The catalog does not confirm support. Enter selects a model manually.".into()
            }
            Stage::Models {
                models: Models::Ready(models),
                ..
            } if models.listed.is_empty() && matches!(self.route, Some(Route::Generator(_))) => {
                if models.unverified.is_empty() {
                    "No listed model supports this operation. Esc to choose another provider."
                        .into()
                } else {
                    "The catalog does not advertise this output. Choose manually if you know the model supports it.".into()
                }
            }
            Stage::Models {
                models: Models::Failed(error),
                ..
            } if matches!(self.route, Some(Route::Generator(_))) => {
                format!("Type a model ID to configure manually. {error}")
            }
            Stage::Models {
                models: Models::Failed(error),
                ..
            } => error.to_string(),
            _ => String::new(),
        };
        self.menu.show_filter = false;
        self.menu.hints = match &self.stage {
            Stage::SigningIn(_, Some(_)) => &[
                Hint::Always("Esc", "cancel"),
                Hint::Always("c", "copy link"),
            ],
            Stage::SigningIn(_, None) => &[Hint::Always("Esc", "cancel")],
            Stage::Voices(renderer, _) if renderer.voices.is_empty() => {
                &[Hint::Back("back"), Hint::Always("Enter", "save")]
            }
            Stage::Models {
                models: Models::Failed(_),
                ..
            } if !self.menu.filter.is_empty()
                && matches!(self.route, Some(Route::Generator(_))) =>
            {
                &[Hint::Back("back"), Hint::Rows("Enter", "choose")]
            }
            Stage::Models {
                models: Models::Failed(_),
                ..
            } => &[Hint::Back("back"), Hint::Rows("Enter", "retry")],
            Stage::Models {
                models: Models::Loading,
                ..
            } => &[Hint::Back("back")],
            Stage::Models {
                models: Models::Ready(models),
                ..
            } if !models.manual && models.listed.is_empty() => {
                &[Hint::Back("back"), Hint::Rows("Enter", "choose")]
            }
            _ => {
                self.menu.show_filter = true;
                if matches!(self.stage, Stage::Providers) && !self.cancellable {
                    &[
                        Hint::Clear,
                        Hint::Rows("Enter", "choose"),
                        Hint::Rows("↑↓", "move"),
                    ]
                } else {
                    &[
                        Hint::Back("back"),
                        Hint::Rows("Enter", "choose"),
                        Hint::Rows("↑↓", "move"),
                    ]
                }
            }
        };
        self.menu.set_sections(vec![Section {
            title: Clean::default(),
            rows: self.rows(),
        }]);
    }
}

fn default_effort(model: &Model) -> usize {
    model
        .default_effort
        .as_deref()
        .and_then(|effort| {
            model
                .effort_choices()
                .iter()
                .position(|known| *known == effort)
        })
        .map_or(0, |index| index + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use termina::event::{KeyCode, Modifiers};

    fn model(id: &str) -> Model {
        Model {
            id: id.into(),
            name: None,
            context_window: Some(128_000),
            service_tiers: Vec::new(),
            max_context_window: None,
            max_output_tokens: None,
            media: crate::provider::Modalities::default(),
            voices: Vec::new(),
            efforts: None,
            default_effort: None,
            summaries: None,
            verbosity: crate::provider::Verbosity::Unknown,
            image_detail: None,
            visibility: Visibility::Listed,
        }
    }

    fn picker(protocol: crate::provider::HttpProtocol, route: Option<Route>) -> ModelPicker {
        let provider = Provider::custom(
            "fixture",
            &crate::provider::Custom {
                protocol,
                url: "https://fixture.invalid/v1".into(),
                key: false,
            },
        )
        .unwrap();
        ModelPicker::providers(
            vec![Entry {
                provider,
                ready: true,
            }],
            true,
            route,
        )
    }

    #[test]
    fn hosted_image_setup_finishes_on_provider_selection_or_sign_in() {
        for ready in [true, false] {
            let provider = Provider::named("chatgpt", std::path::Path::new("")).unwrap();
            let mut picker = ModelPicker::providers(
                vec![Entry { provider, ready }],
                true,
                Some(Route::Generator(Generation::Image)),
            );
            let choice = picker.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
            let saved = if ready {
                choice
            } else {
                assert_eq!(choice, Choice::SignIn);
                picker.finish_sign_in(true)
            };
            assert_eq!(
                saved,
                Choice::Prefer(Change::Generator(
                    Generation::Image,
                    Some(Generator::Hosted {
                        provider: "chatgpt".into()
                    })
                ))
            );
        }
    }

    #[test]
    fn image_setup_separates_unverified_models_and_excludes_other_outputs() {
        use crate::provider::{Capability::ImageOutput, HttpProtocol};
        let mut picker = picker(
            HttpProtocol::Gemini,
            Some(Route::Generator(Generation::Image)),
        );
        let key = |code| KeyEvent::new(code, Modifiers::NONE);
        picker.key(key(KeyCode::Enter));
        let mut hidden = model("hidden");
        hidden.visibility = Visibility::Unlisted;
        hidden.media.set(ImageOutput, true);
        let mut audio = model("audio");
        audio.media.set(ImageOutput, false);
        let mut image = model("image");
        image.media.set(ImageOutput, true);
        picker.models_loaded("fixture", Ok(vec![hidden, audio, model("unknown"), image]));
        assert_eq!(picker.menu().selected_key(), Some("image"));
        picker.paste("manual").unwrap();
        picker.key(key(KeyCode::Enter));
        assert_eq!(picker.menu().selected_key(), Some("unknown"));
        picker.key(key(KeyCode::Escape));
        assert_eq!(picker.menu().selected_key(), Some("image"));
        picker.paste("manual").unwrap();
        picker.key(key(KeyCode::Enter));
        assert_eq!(
            picker.key(key(KeyCode::Enter)),
            Choice::Prefer(Change::Generator(
                Generation::Image,
                Some(Generator::Model {
                    provider: "fixture".into(),
                    model: "unknown".into(),
                    method: GenerationMethod::Content,
                    voice: None,
                })
            ))
        );
    }

    #[test]
    fn advancing_from_filtered_models_to_efforts_clears_filter() {
        let mut picker = picker(crate::provider::HttpProtocol::Chat, None);
        picker.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        picker.models_loaded(
            "fixture",
            Ok(vec![Model {
                efforts: Some(vec!["low".into(), "high".into()]),
                default_effort: Some("high".into()),
                ..model("fixture-5.4")
            }]),
        );
        picker.paste("fixture-5").unwrap();
        picker.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE));
        assert!(
            picker.menu.selected_key().is_some(),
            "model filter must be cleared when entering efforts stage"
        );
    }

    #[test]
    fn unknown_catalog_efforts_offer_default_choices_while_explicit_empty_skips_efforts() {
        let key = |code| KeyEvent::new(code, Modifiers::NONE);
        let mut unknown = picker(crate::provider::HttpProtocol::Chat, None);
        unknown.key(key(KeyCode::Enter));
        unknown.models_loaded("fixture", Ok(vec![model("opaque")]));
        assert_eq!(unknown.key(key(KeyCode::Enter)), Choice::Stay);
        assert_eq!(unknown.menu().selected_key(), Some(DEFAULT_EFFORT));
        let keys: Vec<&str> = unknown
            .menu()
            .sections
            .iter()
            .flat_map(|section| &section.rows)
            .map(|row| row.key.as_str())
            .collect();
        let expected: Vec<&str> = std::iter::once(DEFAULT_EFFORT)
            .chain(crate::provider::DEFAULT_EFFORTS)
            .collect();
        assert_eq!(keys, expected);
        assert!(matches!(
            unknown.key(key(KeyCode::Enter)),
            Choice::Chosen(settings) if settings.model == "opaque" && settings.reasoning_effort.is_none()
        ));

        let mut none = picker(crate::provider::HttpProtocol::Chat, None);
        none.key(key(KeyCode::Enter));
        none.models_loaded(
            "fixture",
            Ok(vec![Model {
                efforts: Some(Vec::new()),
                ..model("non-reasoning")
            }]),
        );
        assert!(matches!(
            none.key(key(KeyCode::Enter)),
            Choice::Chosen(settings) if settings.model == "non-reasoning" && settings.reasoning_effort.is_none()
        ));
    }
}
