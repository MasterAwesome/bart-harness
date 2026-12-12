use std::{collections::BTreeMap, sync::Arc, time::Duration};

use serde_json::{Value, json};
use tokio::{io::BufReader, process::ChildStdout};

use super::{
    CANCELLED, CellReview, INTERRUPTED, MAX_FRAME_BYTES, PROGRAM_OUTPUT_BYTES,
    capture::Effects,
    escape,
    host::End,
    jsonl,
    protocol::{Helper, HostMessage, McpRequest, PythonMessage},
    transport::{Channel, Transition, transition},
};
use crate::{
    history::InlineMedia,
    mcp::{CallFailure, CallStatus, Outcome},
    tool::{
        Context, Network,
        live::Progress,
        output::{Collector, Name},
        process::Launch,
        web,
    },
};

const HELPER_WATCHDOG_GRACE: Duration = crate::supervise::CLEANUP
    .saturating_mul(2)
    .saturating_add(Duration::from_secs(5));

pub(super) enum Prepared {
    Handled,
    End(End),
    Work(Work),
}

pub(super) enum Work {
    Resume,
    Program(crate::tool::execution::Request, Name),
    Outside(crate::tool::execution::Request, Name),
    JobWait { id: u32, timeout: Duration },
    Background(Value),
    Other(Helper),
}

impl Work {
    pub(super) fn watchdog(&self, channel: &Channel) -> Option<Duration> {
        let bound = match self {
            Self::Resume => channel.process.as_ref().map(|process| process.timeout),
            Self::Program(request, _) | Self::Outside(request, _) => Some(request.timeout),
            Self::JobWait { timeout, .. } => Some(*timeout),
            Self::Background(_) | Self::Other(_) => None,
        }?;
        Some(bound.saturating_add(HELPER_WATCHDOG_GRACE))
    }
}

pub(super) async fn prepare(
    read: std::io::Result<usize>,
    channel: &mut Channel,
    effects: &mut Effects,
    cell: u64,
    review: &mut CellReview<'_, '_>,
    live: &Progress,
    room: usize,
) -> std::io::Result<Prepared> {
    let call = if channel.process.is_some() {
        None
    } else {
        match transition(read, channel, effects).await? {
            Transition::End(end) => return Ok(Prepared::End(end)),
            Transition::Continue => {
                channel.send().await?;
                return Ok(Prepared::Handled);
            }
            Transition::Activity(activity) => {
                let value = match activity {
                    super::protocol::Activity::Start { title } => json!(live.activity(&title)),
                    super::protocol::Activity::Finish { id, outcome } => {
                        use super::protocol::ActivityOutcome;
                        let state = match outcome {
                            ActivityOutcome::Completed => crate::history::ActivityState::Finished,
                            ActivityOutcome::Failed => crate::history::ActivityState::Failed,
                            ActivityOutcome::Interrupted => {
                                crate::history::ActivityState::Interrupted
                            }
                        };
                        live.finish_activity(id, state);
                        Value::Null
                    }
                };
                channel.reply(&HostMessage::Result(value)).await?;
                return Ok(Prepared::Handled);
            }
            Transition::Call(call) => Some(call),
        }
    };
    channel.exchange.awaiting = true;
    if channel.exchange.cancelled {
        channel.process.take();
        channel.reply(&HostMessage::Error(CANCELLED)).await?;
        return Ok(Prepared::Handled);
    }
    let work = match call {
        None => Work::Resume,
        Some(Helper::Run(arguments)) => match crate::tool::execution::Request::parse(
            arguments,
            review.context.confinement().escape(),
        ) {
            Ok(request) => {
                effects.processes += 1;
                let name = Name::Process {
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
                return Ok(Prepared::Handled);
            }
        },
        Some(Helper::JobWait { id, timeout }) => {
            if !review.context.turn_mode().one_turn() {
                channel
                    .reply(&HostMessage::Error(
                        "job wait is only available in one-turn sessions",
                    ))
                    .await?;
                return Ok(Prepared::Handled);
            }
            match crate::tool::execution::parse_timeout(timeout) {
                Ok(timeout) => Work::JobWait { id, timeout },
                Err(error) => {
                    channel.reply(&HostMessage::Error(&error)).await?;
                    return Ok(Prepared::Handled);
                }
            }
        }
        Some(Helper::Remaining { cell, .. }) => {
            match review.context.artifacts.remaining(cell, room).await {
                Ok(page) => channel.reply(&HostMessage::Result(json!(page))).await?,
                Err(error) => channel.reply(&HostMessage::Error(&error)).await?,
            }
            return Ok(Prepared::Handled);
        }
        Some(Helper::Background(arguments)) => Work::Background(arguments),
        Some(call) => Work::Other(call),
    };
    Ok(Prepared::Work(work))
}

pub(super) async fn finish(
    work: Work,
    channel: &mut Channel,
    effects: &mut Effects,
    review: &mut CellReview<'_, '_>,
    live: &Progress,
) -> std::io::Result<Option<End>> {
    let Channel {
        replies,
        process: process_task,
        ..
    } = channel;
    let helped = match work {
        Work::Resume => execute(None, review.context, replies, live, process_task).await?,
        Work::Program(request, name) => {
            execute(
                Some((request, name)),
                review.context,
                replies,
                live,
                process_task,
            )
            .await?
        }
        work => {
            let helping = async {
                match work {
                    Work::Outside(request, name) => {
                        Box::pin(outside_program(request, name, review, live))
                            .await
                            .map(|result| Helped::Program(name, Box::new(result)))
                    }
                    Work::JobWait { id, timeout } => review
                        .context
                        .jobs
                        .wait(id, timeout, review.context)
                        .await
                        .map(|value| Helped::JobWaited(id, value)),
                    Work::Background(arguments) => job(arguments, review).await,
                    Work::Other(call) => helper(call, review.context, live).await,
                    Work::Resume | Work::Program(..) => unreachable!("handled above"),
                }
            };
            tokio::select! {
                result = helping => result,
                read = replies.read(MAX_FRAME_BYTES) => {
                    interrupt(read, replies)?;
                    Err(INTERRUPTED.into())
                }
            }
        }
    };
    let answer = match helped {
        Ok(Helped::Value(value)) => Ok(value),
        Ok(Helped::JobWaited(id, value)) => {
            if !effects.waited_jobs.contains(&id) {
                effects.waited_jobs.push(id);
            }
            Ok(value)
        }
        Ok(Helped::Program(name, result)) => {
            effects.jobs.extend(result.adopted);
            let mut summary = json!({"process": effects.processes, "return_code": result.code});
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
            Ok(json!(job))
        }
        Ok(Helped::Media(file)) => effects.attach(file).map(|()| Value::Null),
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
        Ok(value) => channel.reply(&HostMessage::Result(value)).await?,
        Err(error) => channel.reply(&HostMessage::Error(&error)).await?,
    }
    Ok(None)
}

fn decode(data: &str, mime: Option<&str>, label: String) -> Result<InlineMedia, String> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let bytes = STANDARD
        .decode(data)
        .map_err(|_| "invalid media base64".to_owned())?;
    InlineMedia::new(bytes, mime, label)
}

pub(super) enum Helped {
    Value(Value),
    JobWaited(u32, Value),
    Program(Name, Box<crate::tool::process::ProgramResult>),
    Job(crate::tool::jobs::Started),
    Media(InlineMedia),
    Mcp(Outcome, String),
    McpBatch(Vec<McpRow>),
}

pub(super) struct ProgramTask {
    name: Name,
    pub(super) timeout: Duration,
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

pub(super) async fn execute(
    request: Option<(crate::tool::execution::Request, Name)>,
    context: &Arc<Context>,
    replies: &mut jsonl::Reader<BufReader<ChildStdout>>,
    live: &Progress,
    pending: &mut Option<ProgramTask>,
) -> std::io::Result<Result<Helped, String>> {
    if let Some((shell, name)) = request {
        match start_program(&shell, name, context, live).await {
            Ok(task) => *pending = Some(task),
            Err(error) => return Ok(Err(error)),
        }
    }
    let program = pending.as_mut().expect("shell started");
    let name = program.name;
    let result = tokio::select! {
        result = &mut program.task => {
            if result.is_ok() { program.cancellation.take(); }
            result.map_err(|e| format!("shell collection failed: {e}"))
        }
        read = replies.read(MAX_FRAME_BYTES) => {
            interrupt(read, replies)?;
            Err(INTERRUPTED.into())
        }
    };
    pending.take();
    Ok(result.map(|result| Helped::Program(name, Box::new(result))))
}

pub(super) fn interrupt(
    read: std::io::Result<usize>,
    replies: &mut jsonl::Reader<tokio::io::BufReader<tokio::process::ChildStdout>>,
) -> std::io::Result<()> {
    if read? == 0 {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    let parsed = serde_json::from_slice::<PythonMessage>(&replies.frame);
    replies.frame.clear();
    if matches!(parsed, Ok(PythonMessage::Interrupt {})) {
        Ok(())
    } else {
        Err(std::io::Error::other("invalid helper interrupt"))
    }
}

pub(super) async fn start_program(
    request: &crate::tool::execution::Request,
    name: Name,
    context: &Arc<Context>,
    live: &Progress,
) -> Result<ProgramTask, String> {
    let command = request.command.label();
    let timeout = request.timeout;
    let collector = Collector::open_run(PROGRAM_OUTPUT_BYTES, &context.artifacts, name)
        .map_err(|e| format!("cannot collect program output: {e}"))?;
    live.push(format!("[run: {}]\n", command.lines().next().unwrap_or_default()).as_bytes());
    let process = match crate::tool::process::Process::spawn(
        &request.command,
        context,
        Launch::Session,
    )
    .await
    {
        Ok(process) => process,
        Err(error) => {
            collector.discard();
            return Err(error);
        }
    };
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
    name: Name,
    review: &mut CellReview<'_, '_>,
    live: &Progress,
) -> Result<crate::tool::process::ProgramResult, String> {
    let reason = request.outside.as_deref().unwrap_or_default();
    let outside = escape::approve(review, "run", &request.command.review_label(), reason).await?;
    let context = review.context;
    let collector = Collector::open_run(PROGRAM_OUTPUT_BYTES, &context.artifacts, name)
        .map_err(|e| format!("cannot collect program output: {e}"))?;
    live.push(format!("[run outside the sandbox: {}]\n", request.command.label()).as_bytes());
    let process = match crate::tool::process::Process::spawn(
        &request.command,
        context,
        Launch::Outside(outside),
    )
    .await
    {
        Ok(process) => process,
        Err(error) => {
            collector.discard();
            return Err(error);
        }
    };
    Ok(process
        .finish_result(collector, live, request.timeout)
        .await)
}

async fn job(arguments: Value, review: &mut CellReview<'_, '_>) -> Result<Helped, String> {
    let request =
        crate::tool::jobs::Request::parse(arguments, review.context.confinement().escape())?;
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
            let identity = context.identity.lock().expect(crate::NOT_POISONED);
            let current = identity
                .as_ref()
                .expect("a session sets its identity before tools run");
            Ok(Helped::Value(
                serde_json::to_value(current).expect("identity serializes"),
            ))
        }
        Helper::Run(_)
        | Helper::Background(_)
        | Helper::JobWait { .. }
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
            let label = bart!(Media, "from {server}/{tool}");
            if !inline_media || !context.modalities().any_input() {
                save_mcp_media(context, &mut outcome, &label).await;
            }
            Ok(Helped::Mcp(outcome, label))
        }
    }
}

fn collect_mcp_media(effects: &mut Effects, outcome: &mut Outcome, label: &str) {
    for (mime, data) in std::mem::take(&mut outcome.media) {
        if let Err(error) =
            decode(&data, Some(&mime), label.to_owned()).and_then(|file| effects.attach(file))
        {
            outcome
                .notes
                .push(bart!(Media, "{mime} not shown; {error}"));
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
            let label = bart!(Media, "from [{}] {target}", request.index);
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
                outcome
                    .notes
                    .push(bart!(Media, "{mime} not saved; {error}"));
                continue;
            }
        };
        outcome.notes.push(match context.save_media(image).await {
            Ok(artifact) => bart!(Media, "saved as media[{}]", artifact.number),
            Err(error) => bart!(Media, "{mime} not saved; {error}"),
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
