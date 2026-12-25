use std::{collections::BTreeMap, sync::Arc, time::Duration};

use serde_json::{Value, json};

use super::{
    CANCELLED, CellReview, INTERRUPTED, PROGRAM_OUTPUT_BYTES,
    capture::Effects,
    escape,
    protocol::{Helper, HostMessage, McpRequest, PythonMessage},
    transport::{Channel, Transition, transition},
};
use crate::{
    history::InlineMedia,
    mcp::{CallFailure, CallStatus, Outcome},
    tool::{
        Context, Network,
        live::Progress,
        output::{CommandName, CommandOutput},
        process::Launch,
        web,
    },
};

const HELPER_WATCHDOG_GRACE: Duration = crate::supervise::CLEANUP
    .saturating_mul(2)
    .saturating_add(Duration::from_secs(5));

pub(super) enum Work {
    Resume(ProgramTask),
    Program(crate::tool::execution::Request, CommandName),
    Outside(crate::tool::execution::Request, CommandName),
    JobWait { id: u32, timeout: Duration },
    Background(Value),
    Other(Helper),
}

impl Work {
    pub(super) fn watchdog(&self) -> Option<Duration> {
        let bound = match self {
            Self::Resume(process) => Some(process.timeout),
            Self::Program(request, _) | Self::Outside(request, _) => Some(request.timeout),
            Self::JobWait { timeout, .. } => Some(*timeout),
            Self::Other(Helper::Generate(request)) => Some(request.timeout()),
            Self::Background(_) | Self::Other(_) => None,
        }?;
        Some(bound.saturating_add(HELPER_WATCHDOG_GRACE))
    }

    fn run(
        self,
        process: &mut Option<ProgramTask>,
        review: &mut CellReview<'_, '_>,
        live: &Progress,
    ) -> impl Future<Output = Result<Helped, String>> + Send {
        let context = review.context;
        async move {
            match self {
                Self::Resume(task) => task.wait(process).await,
                Self::Program(request, name) => {
                    let task = start_program(&request, name, context, live).await?;
                    task.wait(process).await
                }
                Self::Outside(request, name) => {
                    Box::pin(outside_program(request, name, review, live))
                        .await
                        .map(|result| Helped::Program(name, Box::new(result)))
                }
                Self::JobWait { id, timeout } => context
                    .jobs
                    .wait(id, timeout, context)
                    .await
                    .map(|value| Helped::JobWaited(id, value)),
                Self::Background(arguments) => job(arguments, review).await,
                Self::Other(call) => helper(call, context, live).await,
            }
        }
    }
}

pub(super) async fn prepare(
    message: PythonMessage,
    channel: &mut Channel,
    effects: &mut Effects,
    cell: u64,
    review: &mut CellReview<'_, '_>,
    live: &Progress,
    room: usize,
) -> std::io::Result<Option<Work>> {
    let helper = match transition(message, channel, effects).await? {
        Transition::Continue => {
            channel.send().await?;
            return Ok(None);
        }
        Transition::Activity(activity) => {
            let value = match activity {
                super::protocol::Activity::Start { title } => json!(live.activity(&title)),
                super::protocol::Activity::Finish { id, outcome } => {
                    use super::protocol::ActivityOutcome;
                    let state = match outcome {
                        ActivityOutcome::Completed => crate::history::ActivityState::Finished,
                        ActivityOutcome::Failed => crate::history::ActivityState::Failed,
                        ActivityOutcome::Interrupted => crate::history::ActivityState::Interrupted,
                    };
                    live.finish_activity(id, state);
                    Value::Null
                }
            };
            channel.reply(&HostMessage::Result(value)).await?;
            return Ok(None);
        }
        Transition::Call(helper) => helper,
    };
    if channel.exchange.cancelled {
        channel.reply(&HostMessage::Error(CANCELLED)).await?;
        return Ok(None);
    }
    let work = match helper {
        Helper::Run(arguments) => {
            match crate::tool::execution::Request::parse(arguments, review.context.escape()) {
                Ok(request) => {
                    effects.processes += 1;
                    let name = CommandName::Process {
                        cell,
                        call: effects.processes,
                    };
                    if request.outside.is_some() {
                        Work::Outside(request, name)
                    } else {
                        Work::Program(request, name)
                    }
                }
                Err(error) => {
                    channel.reply(&HostMessage::Error(&error)).await?;
                    return Ok(None);
                }
            }
        }
        Helper::JobWait { id, timeout } => {
            if !review.context.turn_mode().autonomous() {
                channel
                    .reply(&HostMessage::Error(
                        "job wait is only available in autonomous sessions",
                    ))
                    .await?;
                return Ok(None);
            }
            match crate::tool::execution::parse_timeout(timeout) {
                Ok(timeout) => Work::JobWait { id, timeout },
                Err(error) => {
                    channel.reply(&HostMessage::Error(&error)).await?;
                    return Ok(None);
                }
            }
        }
        Helper::Displayed { .. } => {
            channel.reply(&HostMessage::Result(Value::Null)).await?;
            return Ok(None);
        }
        Helper::Remaining { cell, .. } => {
            match review.context.artifacts.remaining(cell, room).await {
                Ok(page) => channel.reply(&HostMessage::Result(json!(page))).await?,
                Err(error) => channel.reply(&HostMessage::Error(&error)).await?,
            }
            return Ok(None);
        }
        Helper::Background(arguments) => Work::Background(arguments),
        other => Work::Other(other),
    };
    Ok(Some(work))
}

pub(super) async fn finish(
    work: Work,
    channel: &mut Channel,
    effects: &mut Effects,
    review: &mut CellReview<'_, '_>,
    live: &Progress,
) -> std::io::Result<()> {
    let Channel {
        process, replies, ..
    } = channel;
    let helped = tokio::select! {
        result = work.run(process, review, live) => result,
        message = replies.peek() => {
            process.take();
            match message? {
                None => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                Some(PythonMessage::Interrupt {}) => {
                    replies.consume();
                    Err(INTERRUPTED.into())
                }
                Some(_) => return Err(std::io::Error::other("invalid helper interrupt")),
            }
        }
    };
    let answer = match helped {
        Ok(Helped::Value(value)) => Ok(value),
        Ok(Helped::JobWaited(id, value)) => {
            if !effects.waited_jobs.contains(&id) {
                effects.waited_jobs.push(id);
                if value["returncode"] != 0
                    && let Some(attributes) = value["attributes"].as_str()
                {
                    effects
                        .process_summaries
                        .note(CommandName::Job(id), attributes, None);
                }
            }
            Ok(value)
        }
        Ok(Helped::Program(name, result)) => {
            effects.jobs.extend(result.adopted);
            let mut summary = json!({"process": effects.processes, "returncode": result.code});
            if !matches!(result.outcome, crate::history::JobOutcome::Exit(_)) {
                summary["outcome"] = json!(result.outcome);
            }
            if result.timed_out {
                summary["timed_out"] = json!(true);
            }
            if result.cleanup_error.is_some() {
                summary["cleanup_error"] = json!(result.cleanup_error);
            }
            if let Some(reason) = &result.stdout_file.incomplete {
                summary["stdout_file_incomplete"] = json!(reason);
            }
            if let Some(reason) = &result.stderr_file.incomplete {
                summary["stderr_file_incomplete"] = json!(reason);
            }
            if result.adopted.is_some() {
                summary["retained_job"] = json!(result.adopted);
            }
            effects.process_summaries.push(summary, name, &result);
            Ok(result.payload(name))
        }
        Ok(Helped::Job(job)) => {
            effects.jobs.push(job.id);
            effects.launched.push(job.id);
            Ok(json!(job))
        }
        Ok(Helped::Media(file)) => effects.attach(file).map(|()| Value::Null),
        Ok(Helped::Generated(files, text)) => {
            let ids = files.iter().map(|file| file.number).collect::<Vec<_>>();
            effects.generated.extend(files);
            Ok(json!({"ids":ids,"text":text}))
        }
        Ok(Helped::Mcp(mut outcome, label)) => {
            collect_mcp_media(effects, &mut outcome, &label);
            Ok(match outcome.result {
                Ok(value) => json!({"value": value, "notes": outcome.notes}),
                Err(error) => json!({"error": error, "notes": outcome.notes}),
            })
        }
        Ok(Helped::McpBatch(rows)) => Ok(Value::Array(
            rows.into_iter().map(|row| row.deliver(effects)).collect(),
        )),
        Err(error) => Err(error),
    };
    match answer {
        Ok(value) => channel.reply(&HostMessage::Result(value)).await,
        Err(error) => channel.reply(&HostMessage::Error(&error)).await,
    }
}

fn decode(data: &str, mime: Option<&str>, label: String) -> Result<InlineMedia, String> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let bytes = STANDARD
        .decode(data)
        .map_err(|_| "invalid media base64".to_owned())?;
    InlineMedia::new(bytes, mime, label)
}

enum Helped {
    Value(Value),
    JobWaited(u32, Value),
    Program(CommandName, Box<crate::tool::process::ProgramResult>),
    Job(crate::tool::jobs::Started),
    Media(InlineMedia),
    Generated(Vec<crate::history::Media>, String),
    Mcp(Outcome, String),
    McpBatch(Vec<McpRow>),
}

pub(super) struct ProgramTask {
    name: CommandName,
    timeout: Duration,
    pub(super) task: tokio::task::JoinHandle<crate::tool::process::ProgramResult>,
    cancellation: Option<crate::tool::jobs::CommandCancellation>,
}

impl Drop for ProgramTask {
    fn drop(&mut self) {
        if let Some(cancellation) = self.cancellation.take() {
            cancellation.cancel();
        }
        self.task.abort();
    }
}

impl ProgramTask {
    async fn wait(self, pending: &mut Option<Self>) -> Result<Helped, String> {
        let name = self.name;
        let program = pending.insert(self);
        let result = (&mut program.task).await;
        if result.is_ok() {
            program.cancellation.take();
        }
        pending.take();
        result
            .map(|result| Helped::Program(name, Box::new(result)))
            .map_err(|error| format!("shell collection failed: {error}"))
    }
}

pub(super) async fn start_program(
    request: &crate::tool::execution::Request,
    name: CommandName,
    context: &Arc<Context>,
    live: &Progress,
) -> Result<ProgramTask, String> {
    let command = request.command.label();
    let timeout = request.timeout;
    let collector = CommandOutput::open_run(PROGRAM_OUTPUT_BYTES, &context.artifacts, name)
        .map_err(|e| format!("cannot collect program output: {e}"))?;
    live.push(format!("[run: {}]\n", command.lines().next().unwrap_or_default()).as_bytes());
    let launch = request.input.as_ref().map_or(Launch::Session, |bytes| {
        Launch::SessionInput(Arc::clone(bytes))
    });
    let process = crate::tool::process::Process::spawn(&request.command, context, launch).await?;
    let progress = live.clone();
    let cancellation = Some(process.cancellation());
    Ok(ProgramTask {
        name,
        timeout,
        cancellation,
        task: tokio::spawn(
            async move { process.finish_result(collector, &progress, timeout).await },
        ),
    })
}

async fn outside_program(
    request: crate::tool::execution::Request,
    name: CommandName,
    review: &mut CellReview<'_, '_>,
    live: &Progress,
) -> Result<crate::tool::process::ProgramResult, String> {
    let reason = request.outside.as_deref().unwrap_or_default();
    let outside = escape::approve(review, "run", &request.command.review_label(), reason).await?;
    let context = review.context;
    let collector = CommandOutput::open_run(PROGRAM_OUTPUT_BYTES, &context.artifacts, name)
        .map_err(|e| format!("cannot collect program output: {e}"))?;
    live.push(format!("[run outside the sandbox: {}]\n", request.command.label()).as_bytes());
    let process =
        crate::tool::process::Process::spawn(&request.command, context, Launch::Outside(outside))
            .await?;
    Ok(process
        .finish_result(collector, live, request.timeout)
        .await)
}

async fn job(arguments: Value, review: &mut CellReview<'_, '_>) -> Result<Helped, String> {
    let request = crate::tool::jobs::Request::parse(arguments, review.context.escape())?;
    let launch = match &request.outside {
        Some(reason) => Launch::Outside(
            escape::approve(review, "bg_run", &request.review_label(), reason).await?,
        ),
        None => Launch::Session,
    };
    let context = review.context;
    context
        .jobs
        .start_command(request, context, launch)
        .await
        .map(Helped::Job)
}

async fn helper(call: Helper, context: &Arc<Context>, live: &Progress) -> Result<Helped, String> {
    match call {
        Helper::Whoami {} => {
            let identity = context
                .identity
                .lock()
                .map_err(|_| "model identity unavailable")?;
            let current = identity
                .as_ref()
                .ok_or("no model is attached to this workspace")?;
            serde_json::to_value(current)
                .map(Helped::Value)
                .map_err(|error| error.to_string())
        }
        Helper::Run(_)
        | Helper::Background(_)
        | Helper::JobWait { .. }
        | Helper::Displayed { .. }
        | Helper::Remaining { .. } => Err("commands require the interpreter exchange".into()),
        Helper::RunNumbers { cell, view } => {
            run_artifact(context, move |storage| {
                Ok(json!(storage.run_numbers(cell, view)?))
            })
            .await
        }
        Helper::RunRead {
            key,
            view,
            offset,
            count,
        } => {
            run_artifact(context, move |storage| {
                use base64::{Engine as _, engine::general_purpose::STANDARD};
                Ok(json!(
                    STANDARD.encode(storage.read_run(key, view, offset, count)?)
                ))
            })
            .await
        }
        Helper::RunExport { key, view } => {
            run_artifact(context, move |storage| {
                storage.export_run(key, view)?;
                Ok(Value::Null)
            })
            .await
        }
        Helper::Job { id } => context.jobs.snapshot(id, context).await.map(Helped::Value),
        Helper::Kill { job } => context
            .jobs
            .kill(job)
            .await
            .map(|text| Helped::Value(text.map_or(Value::Null, Value::String))),
        Helper::Media { label, data } => {
            let media = decode(&data, None, label)?;
            context
                .modalities()
                .require_input(media.media_type())
                .map_err(|reason| {
                    if media.label.is_empty() {
                        format!("{} cannot be shown. {reason}", media.media_type())
                    } else {
                        format!(
                            "{} is binary ({}). {reason}",
                            media.label,
                            media.media_type()
                        )
                    }
                })?;
            Ok(Helped::Media(media))
        }
        Helper::Generate(request) => Box::pin(generate(context, live, request)).await,
        Helper::WebSearch { queries } => {
            if queries.is_empty() {
                return Err("web_search requires at least one query".into());
            }
            if context.confinement().network() == Network::Off {
                return Err("web search is off: this session runs with --no-network".into());
            }
            let route = context
                .web_route()
                .ok_or("web search needs a provider that offers it")?;
            Ok(Helped::Value(
                web::search(&route, &queries, live).await.into(),
            ))
        }
        Helper::McpFind { scope, query } => context
            .mcp()
            .find(scope.as_deref(), query.as_deref())
            .await
            .map(|text| Helped::Value(Value::String(text))),
        Helper::McpBatch {
            calls,
            inline_media,
        } => Ok(Helped::McpBatch(
            mcp_batch(context, live, calls, inline_media).await,
        )),
        Helper::McpTool {
            server,
            tool,
            arguments,
            inline_media,
        } => {
            let mut outcome = context.mcp().call(&server, &tool, arguments).await?;
            let label = format!("{server}/{tool}");
            if !inline_media || !context.modalities().any_input() {
                save_mcp_media(context, &mut outcome, &label).await;
            }
            Ok(Helped::Mcp(outcome, label))
        }
        Helper::Swarm(value) => {
            let request: crate::agent::supervisor::swarm::Request =
                serde_json::from_value(value)
                    .map_err(|error| format!("invalid swarm request: {error}"))?;
            crate::agent::supervisor::swarm::call(context, request)
                .await
                .map(Helped::Value)
        }
        Helper::SubagentCreate {
            name,
            role,
            route,
            oneoff,
        } => {
            let info = agents(context)?.create(name, role, route, oneoff).await?;
            Ok(Helped::Value(json!(info)))
        }
        Helper::SubagentModels { query } => {
            Ok(Helped::Value(json!(agents(context)?.models(&query).await?)))
        }
        Helper::SubagentList { after, limit } => Ok(Helped::Value(json!(
            agents(context)?.page(after.as_deref(), limit)
        ))),
        Helper::SubagentGet { name } => Ok(Helped::Value(json!(agents(context)?.get(&name)))),
        Helper::SubagentAsk {
            name,
            generation,
            prompt,
        } => {
            let task = agents(context)?.ask(&name, &generation, prompt)?;
            Ok(Helped::Value(json!(task)))
        }
        Helper::SubagentStop {
            name,
            generation,
            task,
        } => {
            agents(context)?.stop(&name, &generation, task)?;
            Ok(Helped::Value(Value::Null))
        }
        Helper::SubagentClose { name, generation } => {
            agents(context)?.close(&name, &generation).await?;
            Ok(Helped::Value(Value::Null))
        }
    }
}

fn agents(
    context: &Context,
) -> Result<&std::sync::Arc<crate::agent::supervisor::AgentSupervisor>, String> {
    context
        .agents()
        .filter(|_| context.can_delegate())
        .ok_or_else(|| "subagents are disabled in this session".into())
}

async fn generate(
    context: &Context,
    live: &Progress,
    request: crate::provider::GenerationRequest,
) -> Result<Helped, String> {
    if context.confinement().network() == Network::Off {
        return Err("generation is unavailable with --no-network".into());
    }
    let route = context
        .generators()
        .get(&request.kind)
        .cloned()
        .ok_or_else(|| format!("Configure {} in /settings", request.kind.label()))?;
    let mut job = None;
    let output = route
        .generate(request, |id| {
            job = Some(live.scoped_activity(&format!(
                "Video job {id} · interrupt stops local polling only"
            )));
        })
        .await;
    if let Some(job) = job {
        job.finish(output.is_ok());
    }
    let output = output.map_err(|error| error.to_string())?;
    let mut files = Vec::with_capacity(output.files.len());
    for file in output.files {
        files.push(
            context
                .save_media(file)
                .await
                .map_err(|error| format!("cannot save generated media: {error}"))?,
        );
    }
    Ok(Helped::Generated(files, output.text))
}

fn collect_mcp_media(effects: &mut Effects, outcome: &mut Outcome, label: &str) {
    for (mime, data) in std::mem::take(&mut outcome.media) {
        if let Err(error) =
            decode(&data, Some(&mime), label.to_owned()).and_then(|file| effects.attach(file))
        {
            outcome.notes.push(format!(
                r#"<media type="{}" shown="false">{}</media>"#,
                crate::xml::attr(&mime),
                crate::xml::text(error)
            ));
        }
    }
}

pub(super) struct McpRow {
    target: String,
    label: String,
    result: Result<Outcome, CallFailure>,
}

impl McpRow {
    fn deliver(self, effects: &mut Effects) -> Value {
        let Self {
            target,
            label,
            result,
        } = self;
        match result {
            Ok(mut outcome) => {
                collect_mcp_media(effects, &mut outcome, &label);
                match outcome.result {
                    Ok(value) => {
                        json!({"target":target,"status":"ok","value":value,"notes":outcome.notes})
                    }
                    Err(error) => {
                        json!({"target":target,"status":CallStatus::ToolError,"error":error,"notes":outcome.notes})
                    }
                }
            }
            Err(error) => json!({"target":target,"status":error.status,"error":error.message}),
        }
    }
}

async fn mcp_batch(
    context: &Context,
    live: &Progress,
    calls: Vec<McpRequest>,
    inline_media: bool,
) -> Vec<McpRow> {
    use tokio::sync::Semaphore;

    let registry = context.mcp();
    let total = Semaphore::new(16);
    let by_server: BTreeMap<_, _> = calls
        .iter()
        .map(|call| (call.server.clone(), Semaphore::new(4)))
        .collect();
    let inline_media = inline_media && context.modalities().any_input();
    futures_util::future::join_all(calls.into_iter().map(|request| {
        let per_server = &by_server[request.server.as_str()];
        let total = &total;
        let registry = &registry;
        async move {
            let target = format!("{}/{}", request.server, request.tool);
            let label = format!("[{}] {target}", request.index);
            let mut result = {
                let _per_server = per_server.acquire().await.expect("batch permits stay open");
                let activity = live.scoped_activity(&format!("mcp({target})"));
                let result = registry
                    .dispatch(
                        &request.server,
                        &request.tool,
                        request.arguments,
                        Some(total),
                    )
                    .await;
                activity.finish(result.as_ref().is_ok_and(|outcome| outcome.result.is_ok()));
                result
            };
            if !inline_media && let Ok(outcome) = &mut result {
                save_mcp_media(context, outcome, &label).await;
            }
            McpRow {
                target,
                label,
                result,
            }
        }
    }))
    .await
}

async fn save_mcp_media(context: &Context, outcome: &mut Outcome, label: &str) {
    for (mime, data) in std::mem::take(&mut outcome.media) {
        let image = match decode(&data, Some(&mime), label.to_owned()) {
            Ok(image) => image,
            Err(error) => {
                outcome.notes.push(format!(
                    r#"<media type="{}" saved="false">{}</media>"#,
                    crate::xml::attr(&mime),
                    crate::xml::text(error)
                ));
                continue;
            }
        };
        outcome.notes.push(match context.save_media(image).await {
            Ok(artifact) => {
                format!(
                    r#"<media ref="bart.media[{}]" shown="false"/>"#,
                    artifact.number
                )
            }
            Err(error) => format!(
                r#"<media type="{}" saved="false">{}</media>"#,
                crate::xml::attr(&mime),
                crate::xml::text(error.to_string())
            ),
        });
    }
}

async fn run_artifact(
    context: &Context,
    operation: impl FnOnce(&crate::tool::output::Storage) -> std::io::Result<Value> + Send + 'static,
) -> Result<Helped, String> {
    let storage = Arc::clone(&context.artifacts);
    tokio::task::spawn_blocking(move || operation(&storage))
        .await
        .map_err(|error| error.to_string())?
        .map(Helped::Value)
        .map_err(|error| error.to_string())
}
