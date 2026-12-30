use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tool::output::runs::{Key, View};

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum HostMessage<'a> {
    Run {
        cell: u64,
        code: &'a str,
        helpers: Vec<&'static str>,
        diffs: bool,
        escape: bool,
    },
    Result(Value),
    Error(&'a str),
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
pub(super) enum PythonMessage {
    Done {
        failed: bool,
        changed: Vec<String>,
        inventory: Value,
    },
    Call(Helper),
    Activity(Activity),
    Interrupt {},
    DiffSummary {
        path: String,
        summary: String,
    },
    Diff {
        path: String,
        before: String,
        after: String,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Activity {
    Start { title: String },
    Finish { id: u64, outcome: ActivityOutcome },
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum ActivityOutcome {
    Completed,
    Failed,
    Interrupted,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase", tag = "name", content = "arguments")]
pub(super) enum Helper {
    Whoami {},
    Remaining {
        cell: u64,
        barrier: u64,
    },
    Displayed {
        reference: String,
        barrier: u64,
    },
    Background(Value),
    Run(Value),
    #[serde(rename = "run_numbers")]
    RunNumbers {
        cell: i64,
        view: View,
    },
    #[serde(rename = "run_read")]
    RunRead {
        key: Key,
        view: View,
        offset: u64,
        count: usize,
    },
    #[serde(rename = "run_export")]
    RunExport {
        key: Key,
        view: View,
    },
    Kill {
        job: u32,
    },
    Job {
        id: u32,
    },
    #[serde(rename = "job_wait")]
    JobWait {
        id: u32,
        timeout: f64,
    },
    Media {
        label: String,
        data: String,
    },
    Generate(crate::provider::GenerationRequest),
    #[serde(rename = "web_search")]
    WebSearch {
        queries: Vec<String>,
    },
    #[serde(rename = "mcp_find")]
    McpFind {
        scope: Option<String>,
        query: Option<String>,
    },
    #[serde(rename = "mcp_batch")]
    McpBatch {
        calls: Vec<McpRequest>,
        inline_media: bool,
    },
    #[serde(rename = "mcp_call")]
    McpTool {
        server: String,
        tool: String,
        arguments: serde_json::Map<String, Value>,
        inline_media: bool,
    },
    Swarm(Value),
    #[serde(rename = "swarm_yield")]
    SwarmYield {},
    #[serde(rename = "subagent_create")]
    SubagentCreate {
        name: String,
        role: Option<String>,
        route: crate::agent::supervisor::AgentRoute,
        oneoff: Option<String>,
    },
    #[serde(rename = "subagent_models")]
    SubagentModels {
        query: String,
    },
    #[serde(rename = "subagent_list")]
    SubagentList {
        after: Option<String>,
        limit: usize,
    },
    #[serde(rename = "subagent_get")]
    SubagentGet {
        name: String,
    },
    #[serde(rename = "subagent_ask")]
    SubagentAsk {
        name: String,
        generation: String,
        prompt: String,
    },
    #[serde(rename = "subagent_stop")]
    SubagentStop {
        name: String,
        generation: String,
        task: Option<u64>,
    },
    #[serde(rename = "subagent_close")]
    SubagentClose {
        name: String,
        generation: String,
    },
}

#[derive(Deserialize)]
pub(super) struct McpRequest {
    pub(super) index: usize,
    pub(super) server: String,
    pub(super) tool: String,
    pub(super) arguments: serde_json::Map<String, Value>,
}
