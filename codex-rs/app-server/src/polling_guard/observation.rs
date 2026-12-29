//! Bounded grammar for exact host observations. Raw arguments/results are never retained.

use codex_extension_api::ToolDispatchInput;
use codex_extension_api::ToolStartInput;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::protocol::AgentStatus;
use codex_tools::ToolCallSource;
use codex_tools::ToolPayload;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

pub(super) type Fingerprint = [u8; 32];
pub(super) const MAX_BYTES: usize = 8192;
const MAX_ID_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Check {
    Process(i32),
    Agents(Fingerprint),
}

pub(super) enum Kind {
    Check(Check),
    Wrapper { origin: Fingerprint, timer: bool },
    Unknown,
}

#[derive(Clone, Copy)]
pub(super) enum Intent {
    Status,
    NestedStatus,
    Wrapper,
    Unknown,
}

pub(super) fn intent(input: &ToolDispatchInput<'_>) -> Intent {
    match (
        input.tool_name.namespace.as_deref(),
        input.tool_name.name.as_str(),
    ) {
        (None | Some("") | Some("functions"), "exec")
            if matches!(input.source, ToolCallSource::Direct) =>
        {
            Intent::Wrapper
        }
        (None | Some("") | Some("functions"), "write_stdin")
        | (None | Some("") | Some("functions") | Some("collaboration"), "list_agents") => {
            match input.source {
                ToolCallSource::Direct => Intent::Status,
                ToolCallSource::CodeMode { .. } => Intent::NestedStatus,
            }
        }
        _ => Intent::Unknown,
    }
}

pub(super) struct Start {
    pub key: Option<Fingerprint>,
    pub kind: Kind,
    pub nested: Option<(Fingerprint, Fingerprint)>,
}

pub(super) fn digest(bytes: &[u8]) -> Fingerprint {
    Sha256::digest(bytes).into()
}

pub(super) fn call_key(call_id: &str, source: &ToolCallSource) -> Option<Fingerprint> {
    if call_id.is_empty() || call_id.len() > MAX_ID_BYTES {
        return None;
    }
    let mut hash = Sha256::new();
    hash.update(call_id.len().to_le_bytes());
    hash.update(call_id.as_bytes());
    match source {
        ToolCallSource::Direct => hash.update([0]),
        ToolCallSource::CodeMode {
            cell_id,
            runtime_tool_call_id,
        } => {
            if cell_id.is_empty()
                || cell_id.len() > MAX_ID_BYTES
                || runtime_tool_call_id.is_empty()
                || runtime_tool_call_id.len() > MAX_ID_BYTES
            {
                return None;
            }
            hash.update([1]);
            hash.update(cell_id.len().to_le_bytes());
            hash.update(cell_id.as_bytes());
            hash.update([0]);
            hash.update(runtime_tool_call_id.as_bytes());
        }
    }
    Some(hash.finalize().into())
}

pub(super) fn start(input: &ToolStartInput<'_>) -> Start {
    let origin = input
        .originating_item_id
        .filter(|id| !id.is_empty() && id.len() <= MAX_ID_BYTES)
        .map(|id| digest(id.as_bytes()));
    let nested = match &input.source {
        ToolCallSource::Direct => None,
        ToolCallSource::CodeMode { cell_id, .. } if cell_id.len() <= MAX_ID_BYTES => {
            origin.map(|origin| (origin, digest(cell_id.as_bytes())))
        }
        ToolCallSource::CodeMode { .. } => None,
    };
    let trusted_namespace = input.tool_name.is_default_namespace()
        || (input.tool_name.namespace.as_deref() == Some("collaboration")
            && input.tool_name.name == "list_agents");
    let source_known = matches!(input.source, ToolCallSource::Direct) || nested.is_some();
    let kind = if input.mcp_tool.is_none() && trusted_namespace && source_known {
        match (input.tool_name.name.as_str(), input.payload) {
            ("exec", ToolPayload::Custom { input: code })
                if code.len() <= MAX_BYTES && nested.is_none() =>
            {
                origin
                    .map(|origin| Kind::Wrapper {
                        origin,
                        timer: timer_only(code),
                    })
                    .unwrap_or(Kind::Unknown)
            }
            (name, ToolPayload::Function { arguments }) if arguments.len() <= MAX_BYTES => {
                check(name, arguments)
                    .map(Kind::Check)
                    .unwrap_or(Kind::Unknown)
            }
            _ => Kind::Unknown,
        }
    } else {
        Kind::Unknown
    };
    Start {
        key: call_key(input.call_id, &input.source),
        kind,
        nested,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProcessArgs {
    session_id: i32,
    #[serde(default)]
    chars: String,
    yield_time_ms: Option<u64>,
    max_output_tokens: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentArgs {
    path_prefix: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObservedAgentsResult {
    agents: Vec<ObservedAgent>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObservedAgent {
    agent_name: String,
    agent_status: ObservedAgentStatus,
    context: ObservedContext,
    #[serde(default)]
    pending_work: Option<ObservedPendingWork>,
}

struct ObservedContext;

impl<'de> Deserialize<'de> for ObservedContext {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = ObservedContext;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("null or a JSON object")
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(ObservedContext)
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(ObservedContext)
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum ObservedAgentStatus {
    Live(AgentStatus),
    Unloaded(UnloadedAgentStatus),
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum UnloadedAgentStatus {
    Unloaded,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ObservedPendingWork {
    count: usize,
    jobs: Vec<ObservedPendingWorkItem>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ObservedPendingWorkItem {
    id: String,
    call_id: String,
    title: Option<String>,
    command: Option<String>,
    process_id: Option<String>,
    cell_id: Option<String>,
    ready: bool,
}

pub(super) fn check(name: &str, arguments: &str) -> Option<Check> {
    if arguments.len() > MAX_BYTES {
        return None;
    }
    match name {
        "write_stdin" => {
            let args: ProcessArgs = serde_json::from_str(arguments).ok()?;
            // Read-only checks with bounded waits; a single long helper is not evidence.
            (args.chars.is_empty()
                && args.yield_time_ms.unwrap_or(5000) <= 60_000
                && args.max_output_tokens.is_none_or(|limit| limit > 0))
            .then_some(Check::Process(args.session_id))
        }
        "list_agents" => {
            let args: AgentArgs = serde_json::from_str(arguments).ok()?;
            let prefix = args.path_prefix.unwrap_or_default();
            (prefix.len() <= MAX_ID_BYTES).then(|| Check::Agents(digest(prefix.as_bytes())))
        }
        _ => None,
    }
}

pub(super) fn timer_only(code: &str) -> bool {
    let source = codex_code_mode::parse_exec_source(code)
        .map(|parsed| parsed.code)
        .unwrap_or_else(|_| code.to_owned());
    codex_code_mode::is_standalone_timer_wait(&source)
}

pub(super) fn output_text(output: &ResponseInputItem) -> Option<&str> {
    let ResponseInputItem::FunctionCallOutput { output, .. } = output else {
        return None;
    };
    if output.success != Some(true) {
        return None;
    }
    let text = match &output.body {
        FunctionCallOutputBody::Text(text) => text,
        FunctionCallOutputBody::ContentItems(items) => match items.as_slice() {
            [FunctionCallOutputContentItem::InputText { text }] => text,
            _ => return None,
        },
    };
    (text.len() <= MAX_BYTES).then_some(text.as_str())
}

pub(super) fn outcome(check: Check, output: &ResponseInputItem) -> Option<Fingerprint> {
    let text = output_text(output)?;
    match check {
        Check::Process(session) => {
            let mut lines = text.lines();
            let chunk = lines.next()?.strip_prefix("Chunk ID: ")?;
            if chunk.is_empty() || chunk.len() > MAX_ID_BYTES {
                return None;
            }
            let duration = lines
                .next()?
                .strip_prefix("Wall time: ")?
                .strip_suffix(" seconds")?
                .parse::<f64>()
                .ok()?;
            if !duration.is_finite() || duration < 0.0 {
                return None;
            }
            let line = lines.next()?;
            let (work_kind, session_line) = if let Some(kind) = line.strip_prefix("Work kind: ") {
                if !matches!(kind, "task" | "service") {
                    return None;
                }
                (Some(kind), lines.next()?)
            } else {
                (None, line)
            };
            let target = session_line
                .strip_prefix("Process running with session ID ")?
                .parse::<i32>()
                .ok()?;
            if target != session {
                return None;
            }
            let line = lines.next()?;
            let output_label = if let Some(count) = line.strip_prefix("Original token count: ") {
                if count != "0" {
                    return None;
                }
                lines.next()?
            } else {
                line
            };
            // Any actual output (including truncation notices) or exit resets the episode.
            (output_label == "Output:" && lines.next().is_none()).then(|| match work_kind {
                Some(kind) => digest(format!("running-empty:{kind}").as_bytes()),
                None => digest(b"running-empty"),
            })
        }
        Check::Agents(_) => {
            let parsed: ObservedAgentsResult = serde_json::from_str(text).ok()?;
            if parsed.agents.len() > 32 {
                return None;
            }
            let mut lifecycle = Vec::with_capacity(parsed.agents.len());
            for mut agent in parsed.agents {
                let ObservedContext = agent.context;
                if agent.agent_name.is_empty() || agent.agent_name.len() > MAX_ID_BYTES {
                    return None;
                }
                if let Some(pending_work) = &mut agent.pending_work {
                    pending_work.jobs.sort_unstable_by(|left, right| {
                        (&left.id, &left.call_id).cmp(&(&right.id, &right.call_id))
                    });
                }
                lifecycle.push((agent.agent_name, agent.agent_status, agent.pending_work));
            }
            // Context token estimates/timestamps advance merely from checking status.
            // Compare structured lifecycle and pending work, preserving completion/error content.
            lifecycle.sort_unstable_by(|left, right| left.0.cmp(&right.0));
            if lifecycle.windows(2).any(|pair| pair[0].0 == pair[1].0) {
                return None;
            }
            serde_json::to_vec(&lifecycle)
                .ok()
                .map(|bytes| digest(&bytes))
        }
    }
}
