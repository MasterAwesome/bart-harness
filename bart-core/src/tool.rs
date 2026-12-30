use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::preferences::InputMode;

pub(crate) use crate::confinement::Place;
pub use crate::confinement::{Confinement, Escape, Network, check as check_confinement};
pub(crate) use crate::history::ToolDefinition as Definition;
pub use crate::history::{Activities, ActivityState as LiveState, Diff};

mod jobs;
mod live;
pub(crate) use live::Run;
pub use live::{Live, Snapshot, Summary as LiveSummary};
mod output;
mod process;
pub(crate) use output::runs::{
    DATABASE as RUN_DATABASE, JOURNAL as RUN_JOURNAL, snapshot as snapshot_runs,
};
pub(crate) use process::copy_job_result;

mod execution;
mod python;
mod web;

pub(crate) use jobs::Cleanup;
pub use jobs::Jobs;
pub use output::thousands;
pub(crate) use web::Route as WebRoute;

type Generators =
    std::collections::BTreeMap<crate::provider::Generation, Arc<crate::provider::GeneratorRoute>>;

pub(crate) struct Freeform {
    pub(crate) instructions: &'static str,
    pub(crate) arguments: fn(&str) -> Value,
}

impl InputMode {
    pub(crate) fn freeform(self, name: &str) -> Option<Freeform> {
        match (self, name) {
            (Self::Custom, python::NAME) => Some(python::FREEFORM),
            _ => None,
        }
    }
}

pub(crate) const EMPTY_CELL_REFUSAL: &str = "No code was sent; nothing ran.";

pub(crate) const OUTPUT_BUDGET_BYTES: usize = 48 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackgroundJobs {
    Stop,
    Keep,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TurnMode {
    #[default]
    Session,
    Prompt(BackgroundJobs),
    Subagent,
}

impl TurnMode {
    #[must_use]
    pub fn autonomous(self) -> bool {
        !matches!(self, Self::Session)
    }
}

pub struct Context {
    pub cwd: PathBuf,
    pub executable: PathBuf,
    spill_dir: PathBuf,
    roots: Option<Arc<crate::confinement::Roots>>,
    artifacts: Arc<output::Storage>,
    output_budget: usize,
    cell_timeout: std::time::Duration,
    configuration: Mutex<Configuration>,
    pub(crate) preferences: crate::preferences::State,
    turn_mode: Mutex<TurnMode>,
    pub(crate) environment: Arc<Environment>,
    pub(crate) jobs: Arc<Jobs>,
    pub(crate) supervisor: Option<Arc<crate::agent::supervisor::AgentSupervisor>>,
    pub(crate) peer: std::sync::OnceLock<crate::agent::supervisor::swarm::Peer>,
    pub live: Arc<Live>,
    pub(crate) diagnostics: Option<Arc<crate::diagnostics::Log>>,
    pub(crate) sink: crate::diagnostics::Sink,
    interpreter: python::Interpreter,
}

#[derive(Default)]
struct Configuration {
    identity: Option<Identity>,
    modalities: crate::provider::Modalities,
    python: crate::preferences::Python,
    web: Option<Arc<WebRoute>>,
    generators: Generators,
}

pub(crate) struct Environment(Mutex<EnvironmentState>);

impl Environment {
    fn lock(&self) -> MutexGuard<'_, EnvironmentState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn confinement(&self) -> Confinement {
        self.lock().confinement
    }

    pub(crate) fn mcp_pending(&self) -> bool {
        self.lock().mcp_pending
    }

    pub(crate) fn mcp(&self) -> Arc<crate::mcp::Registry> {
        Arc::clone(&self.lock().mcp)
    }
}

struct EnvironmentState {
    confinement: Confinement,
    mcp: Arc<crate::mcp::Registry>,
    mcp_pending: bool,
}

#[derive(serde::Serialize)]
struct Identity {
    provider: String,
    model: String,
    reasoning_effort: Option<String>,
}

impl Context {
    pub(crate) fn turn_mode(&self) -> TurnMode {
        *self
            .turn_mode
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn set_turn_mode(&self, mode: TurnMode) {
        *self
            .turn_mode
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = mode;
    }

    fn configuration(&self) -> MutexGuard<'_, Configuration> {
        self.configuration
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn configure(
        &self,
        settings: &crate::agent::Settings,
        modalities: crate::provider::Modalities,
        python: &crate::preferences::Python,
        web: Option<WebRoute>,
        generators: Generators,
    ) {
        let next = Configuration {
            identity: Some(Identity {
                provider: settings.provider.name().to_owned(),
                model: settings.model.clone(),
                reasoning_effort: settings.reasoning_effort.clone(),
            }),
            modalities,
            python: python.clone(),
            web: web.map(Arc::new),
            generators,
        };
        let previous = std::mem::replace(&mut *self.configuration(), next);
        if previous.python != *python {
            self.reset_python();
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn new(
        cwd: PathBuf,
        executable: PathBuf,
        spill_dir: PathBuf,
        output_budget: usize,
        confinement: Confinement,
        mcp: Arc<crate::mcp::Registry>,
    ) -> std::io::Result<Self> {
        Self::open_at(
            Place {
                cwd,
                executable,
                spill_dir,
                roots: None,
                confinement,
            },
            output_budget,
            None,
            |_| mcp,
        )
    }

    pub(crate) fn open_at(
        place: Place,
        output_budget: usize,
        writer: Option<crate::record::WeakWriterHandle>,
        start: impl FnOnce(&Place) -> Arc<crate::mcp::Registry>,
    ) -> std::io::Result<Self> {
        let spill_dir = &place.spill_dir;
        std::fs::create_dir_all(spill_dir)?;
        std::fs::File::open(
            spill_dir
                .parent()
                .ok_or_else(|| std::io::Error::other("output directory has no parent"))?,
        )?
        .sync_all()?;
        let artifacts = output::Storage::open(spill_dir, writer)?;
        let highest_job = artifacts.highest_job();
        let mcp = start(&place);
        let Place {
            cwd,
            executable,
            spill_dir,
            roots,
            confinement,
        } = place;
        Ok(Self {
            cwd,
            executable,
            artifacts,
            spill_dir,
            roots,
            output_budget,
            cell_timeout: python::CELL_TIMEOUT,
            configuration: Mutex::new(Configuration {
                modalities: crate::provider::Modalities::vision(),
                ..Configuration::default()
            }),
            preferences: crate::preferences::Current::default().into(),
            turn_mode: Mutex::default(),
            environment: Arc::new(Environment(Mutex::new(EnvironmentState {
                confinement,
                mcp,
                mcp_pending: false,
            }))),
            jobs: Arc::new(Jobs::after(highest_job)),
            supervisor: None,
            peer: std::sync::OnceLock::new(),
            live: Arc::default(),
            diagnostics: None,
            sink: crate::diagnostics::Sink::default(),
            interpreter: python::Interpreter::default(),
        })
    }

    pub fn place(&self) -> Place {
        Place {
            cwd: self.cwd.clone(),
            executable: self.executable.clone(),
            spill_dir: self.spill_dir.clone(),
            roots: self.roots.clone(),
            confinement: self.confinement(),
        }
    }

    pub fn artifacts(&self) -> Artifacts {
        Artifacts(Arc::clone(&self.artifacts))
    }

    fn artifact_lease(&self) -> std::io::Result<Option<crate::record::WriterLease>> {
        self.artifacts.try_lease_writer()
    }

    async fn store_media<T: Send + 'static>(
        &self,
        work: impl FnOnce(Artifacts) -> std::io::Result<T> + Send + 'static,
    ) -> std::io::Result<T> {
        let artifacts = self.artifacts();
        let lease = self.artifact_lease()?;
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            work(artifacts)
        })
        .await
        .map_err(std::io::Error::other)?
    }

    pub async fn save_media(
        &self,
        file: crate::history::InlineMedia,
    ) -> std::io::Result<crate::history::Media> {
        self.store_media(move |artifacts| artifacts.save_media(file))
            .await
    }

    pub(crate) async fn save_reply(
        &self,
        reply: crate::provider::Reply,
        route: [u8; 32],
    ) -> std::io::Result<crate::history::Assistant> {
        self.store_media(move |artifacts| {
            reply.map_media(|file| {
                let mut media = artifacts.save_media(file)?;
                media.route = Some(route);
                Ok(Arc::new(media))
            })
        })
        .await
    }

    pub(crate) fn record_diagnostics(&mut self) -> std::io::Result<()> {
        let dir = self
            .spill_dir
            .parent()
            .ok_or_else(|| std::io::Error::other("saved output has no session directory"))?;
        self.diagnostics = Some(Arc::new(crate::diagnostics::Log::open(
            dir,
            self.sink.clone(),
        )?));
        Ok(())
    }

    pub fn stop(&self) {
        self.mcp().stop();
        self.jobs.stop_all();
        self.interpreter.stop();
    }

    pub(crate) fn escape(&self) -> Escape {
        self.confinement().escape(
            self.preferences
                .snapshot()
                .effective
                .permissions
                .approval
                .mode(),
        )
    }

    pub fn confinement(&self) -> Confinement {
        self.environment.confinement()
    }

    pub fn mcp_pending(&self) -> bool {
        self.environment.mcp_pending()
    }

    pub fn mcp(&self) -> Arc<crate::mcp::Registry> {
        self.environment.mcp()
    }

    pub(crate) async fn reconfine(
        &self,
        confinement: Confinement,
        replacement: impl FnOnce() -> Arc<crate::mcp::Registry>,
    ) -> (Cleanup, Result<(), String>) {
        let (mcp_only, previous) = {
            let mut environment = self.environment.lock();
            let mcp_only = environment.confinement == confinement && environment.mcp_pending;
            environment.confinement = confinement;
            environment.mcp_pending = true;
            (mcp_only, Arc::clone(&environment.mcp))
        };
        previous.stop();
        if !mcp_only {
            self.jobs.stop_all();
            self.interpreter.reset();
        }
        let closed = previous.close().await;
        if closed.is_ok() {
            let mcp = replacement();
            let mut environment = self.environment.lock();
            environment.mcp = mcp;
            environment.mcp_pending = false;
        }
        if mcp_only {
            return (Cleanup::Settled, closed);
        }
        let cleanup = self.jobs.settled().await;
        (cleanup, closed)
    }

    pub fn python_inventory(&self) -> String {
        self.interpreter.inventory()
    }

    pub(crate) fn can_park(&self) -> bool {
        self.interpreter.unused() && !self.jobs.any()
    }

    pub(crate) fn python_snapshot(&self) -> String {
        self.interpreter.snapshot()
    }

    #[cfg(test)]
    fn set_python(&self, python: &crate::preferences::Python) {
        self.configuration().python.clone_from(python);
    }

    pub(crate) async fn validate_python(&self, path: &std::path::Path) -> Result<(), String> {
        python::validate_interpreter(self, path).await
    }

    fn reset_python(&self) {
        self.interpreter.reset();
    }

    pub(crate) async fn rewind_python(&self) {
        self.interpreter.clear().await;
    }

    pub(crate) fn set_modalities(&self, modes: crate::provider::Modalities) {
        self.configuration().modalities = modes;
    }

    pub fn modalities(&self) -> crate::provider::Modalities {
        self.configuration().modalities
    }

    pub fn agents(&self) -> Option<&Arc<crate::agent::supervisor::AgentSupervisor>> {
        self.supervisor.as_ref()
    }

    pub(crate) fn supports_delegation(&self) -> bool {
        self.supervisor.is_some() && self.turn_mode() == TurnMode::Session
    }

    pub(crate) fn advertises_subagents(&self) -> bool {
        self.supports_delegation() && self.preferences.snapshot().effective.subagents
    }

    pub(crate) fn can_delegate(&self) -> bool {
        self.supports_delegation()
            && (self.preferences.snapshot().effective.subagents
                || self
                    .agents()
                    .is_some_and(|agents| agents.swarm_delegation()))
    }

    pub(crate) fn swarm_active(&self) -> bool {
        self.can_delegate() && self.agents().is_some_and(|agents| agents.swarm_active())
    }

    pub(crate) fn in_swarm(&self) -> bool {
        self.peer
            .get()
            .is_some_and(crate::agent::supervisor::swarm::Peer::enabled)
    }

    fn optional_helpers(&self) -> Vec<&'static str> {
        let member = self.in_swarm();
        let delegate = self.can_delegate();
        let swarm = self.swarm_active() || member;
        let config = self.configuration();
        config
            .web
            .is_some()
            .then_some("web_search")
            .into_iter()
            .chain(config.generators.keys().map(|kind| kind.helper()))
            .chain(delegate.then_some("subagents"))
            .chain(swarm.then_some("swarm"))
            .collect()
    }

    #[cfg(test)]
    fn route_web(&self, route: Option<WebRoute>) {
        let enabled = self.confinement().network() != Network::Off;
        self.configuration().web = route.filter(|_| enabled).map(Arc::new);
    }
}

#[must_use]
pub(crate) fn definitions(context: &Context) -> Vec<Definition> {
    let (modalities, web_search, generators) = {
        let config = context.configuration();
        if !config.modalities.functions() {
            return Vec::new();
        }
        let generators = config
            .generators
            .iter()
            .map(|(&kind, route)| (kind, route.target.method()))
            .collect();
        (config.modalities, config.web.is_some(), generators)
    };
    vec![python::definition(&python::Surface {
        escape: context.escape() == Escape::Offered,
        mcp: context.mcp().has_enabled(),
        web_search,
        generators,
        modalities,
        mode: context.turn_mode(),
        subagents: context.advertises_subagents(),
        swarm: context.in_swarm(),
    })]
}

pub(crate) async fn run(
    call: &crate::history::ToolCall,
    context: &Arc<Context>,
    live: &Run,
    gate: Option<&mut crate::approval::Gate<'_>>,
) -> Output {
    match call.name.as_str() {
        python::NAME => match call.arguments.json() {
            Some(arguments) => python::call(arguments, &call.id, context, live, gate).await,
            None => Output::error("<not-run>invalid arguments: not valid JSON</not-run>".into()),
        },
        other => Output::error(crate::xml::line(
            "not-run",
            format!("no tool named {other}"),
        )),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Output {
    pub notes: String,
    // Where captured output ends and Bart's notes begin. Never guess this from the text.
    prefix_len: Option<usize>,
    pub text: String,
    pub status: Status,
    pub jobs: Vec<u32>,
    pub waited_jobs: Vec<u32>,
    pub(crate) yield_swarm: bool,
    pub media: Vec<crate::history::InlineMedia>,
    pub(crate) generated: Vec<crate::history::Media>,
    pub saved: Option<crate::history::SavedArtifact>,
    pub cell: Option<u64>,
    pub diffs: Vec<Diff>,
    pub activities: Activities,
}

pub async fn deliver(output: &mut Output, context: &Context) -> Vec<crate::history::Media> {
    let prefix = match output.prefix_len {
        Some(end) => output.text[..end].to_owned(),
        None => std::mem::take(&mut output.text),
    };
    let modes = context.modalities();
    let mut media = Vec::new();
    for (index, image) in std::mem::take(&mut output.media).into_iter().enumerate() {
        let problem = if modes.any_input() {
            let allowed = modes.require_input(image.media_type());
            match context.save_media(image).await {
                Ok(file) => match allowed {
                    Ok(()) => {
                        media.push(file);
                        continue;
                    }
                    Err(reason) => format!("saved as bart.media[{}]; {reason}", file.number),
                },
                Err(error) => format!("not saved; {error}"),
            }
        } else {
            "this model cannot see media".to_owned()
        };
        if !output.notes.is_empty() && !output.notes.ends_with('\n') {
            output.notes.push('\n');
        }
        let _ = write!(
            output.notes,
            r#"<media attachment="{}" shown="false">{}</media>"#,
            index + 1,
            crate::xml::text(problem)
        );
    }
    let prefix = fit(
        prefix,
        context.output_budget,
        output.cell,
        output.saved.as_ref(),
        &context.artifacts,
        &mut output.notes,
    );
    output.prefix_len = Some(prefix.len());
    output.text = output::render(&prefix, &output.notes);
    media
}

fn fit(
    mut text: String,
    budget: usize,
    cell: Option<u64>,
    saved: Option<&crate::history::SavedArtifact>,
    storage: &output::Storage,
    notes: &mut String,
) -> String {
    if text.len() <= budget {
        return text;
    }
    let captured = text.len();
    output::truncate_prefix(&mut text, budget);
    let (shown, recovery) = saved.zip(cell).map_or(
        (text.len(), output::Recovery::Unsaved(cell)),
        |(saved, cell)| storage.remember(cell, saved, Some(text.len())),
    );
    notes.insert_str(
        0,
        &format!("{}\n", output::truncation(shown, captured, recovery)),
    );
    text
}

#[derive(Clone)]
pub struct Artifacts(Arc<output::Storage>);

pub(crate) struct HistoryArchive<'a> {
    storage: &'a Arc<output::Storage>,
    pub(crate) number: u64,
}

impl HistoryArchive<'_> {
    pub(crate) fn save(self, bytes: &[u8]) -> std::io::Result<u64> {
        output::save(self.storage, output::Name::History(self.number), bytes)?;
        Ok(self.number)
    }
}

impl Artifacts {
    fn save_media(
        &self,
        file: crate::history::InlineMedia,
    ) -> std::io::Result<crate::history::Media> {
        let number = self.0.next_media()?;
        let path = output::save(
            &self.0,
            output::Name::Media {
                number,
                format: file.format,
            },
            file.bytes(),
        )?;
        Ok(crate::history::Media {
            number,
            digest: file.digest(),
            route: None,
            call_id: None,
            path,
            media_type: file.media_type().into(),
            byte_len: file.bytes().len(),
            label: if file.label.is_empty() {
                format!(r#"<media ref="bart.media[{number}]"/>"#)
            } else {
                file.label
            },
        })
    }

    pub(crate) fn reserve_history(&self) -> std::io::Result<HistoryArchive<'_>> {
        Ok(HistoryArchive {
            storage: &self.0,
            number: self.0.next_history()?,
        })
    }

    pub fn save_paste(&self, id: u64, text: &str) -> std::io::Result<PathBuf> {
        output::save(&self.0, output::Name::Paste(id), text.as_bytes())
    }

    pub fn dir(&self) -> &Path {
        self.0.dir()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Succeeded,
    Failed,
}

impl Output {
    #[cfg(test)]
    #[must_use]
    fn success(text: String) -> Self {
        Self {
            notes: String::new(),
            prefix_len: None,
            text,
            status: Status::Succeeded,
            jobs: Vec::new(),
            waited_jobs: Vec::new(),
            yield_swarm: false,
            media: Vec::new(),
            generated: Vec::new(),
            saved: None,
            cell: None,
            diffs: Vec::new(),
            activities: Activities::default(),
        }
    }

    #[must_use]
    pub(crate) fn error(notes: String) -> Self {
        Self {
            text: output::render("", &notes),
            notes,
            prefix_len: Some(0),
            status: Status::Failed,
            jobs: Vec::new(),
            waited_jobs: Vec::new(),
            yield_swarm: false,
            media: Vec::new(),
            generated: Vec::new(),
            saved: None,
            cell: None,
            diffs: Vec::new(),
            activities: Activities::default(),
        }
    }

    #[must_use]
    pub fn is_error(&self) -> bool {
        self.status == Status::Failed
    }
}

fn parse_arguments<T: DeserializeOwned>(arguments: &Value) -> Result<T, String> {
    T::deserialize(arguments).map_err(|error| format!("invalid arguments: {error}"))
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(test)]
mod tests;

impl Drop for Context {
    fn drop(&mut self) {
        self.stop();
    }
}
