use aimux_provider::{
    language_model_message::{AssistantPart, LanguageModelMessage},
    options::{CallOptions, LanguageModelV4ToolChoice},
    tool::Tool,
};
use dim_agent_capabilities::host::{HostError, HostErrorKind};
use dim_agent_types::{JsonObject, ModelRequest, ProviderResponseOutput, Role};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

pub(crate) fn prepare(
    request: &ModelRequest,
    options: &mut CallOptions,
    base_url: &str,
) -> Result<Option<Persistent>, HostError> {
    let Some(fields) = options
        .provider_options
        .as_mut()
        .and_then(|p| p.get_mut("openai"))
    else {
        return Ok(None);
    };
    let Some(mode @ ("ultra" | "persistent")) =
        fields.get("reasoningEffort").and_then(Value::as_str)
    else {
        return Ok(None);
    };
    let snapshot = request
        .capability_snapshot
        .as_ref()
        .filter(|snapshot| {
            snapshot
                .reasoning
                .as_ref()
                .and_then(|r| r.effort_options.as_ref())
                .is_some_and(|options| options.iter().any(|option| option == mode))
        })
        .ok_or_else(|| {
            HostError::classified(
                HostErrorKind::InvalidRequest,
                format!("ChatGPT does not offer {mode} for this model"),
            )
        })?;
    if mode == "ultra" {
        let effort = snapshot
            .capabilities
            .provider_state
            .as_ref()
            .and_then(|state| state.get(crate::MULTI_AGENT_EFFORT))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                HostError::classified(
                    HostErrorKind::InvalidRequest,
                    "ChatGPT Ultra requires a multi-agent reasoning effort",
                )
            })?;
        fields.insert("reasoningEffort".into(), Value::String(effort.into()));
        if let Some(tools) = options.tools.as_mut() {
            for tool in Arc::make_mut(tools) {
                if let Tool::Function(tool) = tool
                    && tool.name == "agent"
                    && tool.input_schema["properties"]["action"]["enum"]
                        .as_array()
                        .is_some_and(|actions| actions.iter().any(|action| action == "request"))
                {
                    tool.description.get_or_insert_default().push_str(
                        "\nProactively delegate independent work in parallel when permitted and useful. Verify and integrate the results before answering.",
                    );
                }
            }
        }
        return Ok(None);
    }
    fields.remove("reasoningEffort");
    options.include_raw_chunks = Some(true);
    options.tool_choice = Some(LanguageModelV4ToolChoice::Auto);
    let endpoint = format!("{}/responses", base_url.trim_end_matches('/'));
    let mut replay = HashMap::new();
    let assistants = options
        .prompt
        .iter_mut()
        .filter_map(|message| match message {
            LanguageModelMessage::Assistant { content, .. } => Some(content),
            _ => None,
        });
    for (message, content) in request
        .messages
        .iter()
        .filter(|m| m.role == Role::Assistant)
        .rev()
        .zip(assistants.rev())
    {
        let Some(output) = message
            .response_output
            .as_ref()
            .filter(|output| output.model_id == request.model_id && output.endpoint == endpoint)
        else {
            break;
        };
        let Some(call) = content.iter().find_map(|part| match part {
            AssistantPart::ToolCall(call) => Some(call),
            _ => None,
        }) else {
            break;
        };
        replay.insert(call.tool_call_id.clone(), output.items.clone());
        *content = vec![AssistantPart::ToolCall(call.clone())];
    }
    Ok(Some(Persistent { endpoint, replay }))
}

pub(crate) struct Persistent {
    pub endpoint: String,
    replay: HashMap<String, Vec<JsonObject>>,
}

pub(crate) fn continuation(
    items: Value,
    model_id: String,
    endpoint: String,
    mut completed_calls: HashSet<String>,
) -> Result<ProviderResponseOutput, HostError> {
    let invalid = || HostError::failed("ChatGPT output does not match the persistent tool turn");
    let items: Vec<JsonObject> = serde_json::from_value(items).map_err(|_| invalid())?;
    for item in &items {
        match item.get("type").and_then(Value::as_str) {
            Some(
                "reasoning_deadline"
                | "current_time_reminder"
                | "clock_call"
                | "clock_call_output"
                | "reasoning",
            ) => {}
            Some("message") if item.get("role").is_some_and(|role| role == "assistant") => {}
            Some("function_call")
                if item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| completed_calls.remove(id)) => {}
            _ => return Err(invalid()),
        }
    }
    if !completed_calls.is_empty() {
        return Err(invalid());
    }
    Ok(ProviderResponseOutput {
        model_id,
        endpoint,
        items,
    })
}

#[derive(Deserialize, Serialize)]
struct ResponsesBody {
    input: Vec<Value>,
    #[serde(default)]
    tools: Vec<Value>,
    #[serde(default)]
    reasoning: JsonObject,
    #[serde(flatten)]
    other: JsonObject,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum HostedTool {
    Clock,
}

#[derive(Serialize)]
struct Experimental {
    persistent: Deadline,
}

#[derive(Serialize)]
struct Deadline {
    deadline: &'static str,
}

impl Persistent {
    pub fn body(&self, bytes: &[u8]) -> serde_json::Result<Vec<u8>> {
        let mut body: ResponsesBody = serde_json::from_slice(bytes)?;
        body.tools.push(serde_json::to_value(HostedTool::Clock)?);
        body.reasoning.insert(
            "experimental".into(),
            serde_json::to_value(Experimental {
                persistent: Deadline { deadline: "24h" },
            })?,
        );
        if !self.replay.is_empty() {
            let mut input = Vec::with_capacity(body.input.len());
            for item in body.input {
                if item["type"] == "function_call"
                    && let Some(output) =
                        item["call_id"].as_str().and_then(|id| self.replay.get(id))
                {
                    input.extend(output.iter().cloned().map(Value::Object));
                } else {
                    input.push(item);
                }
            }
            body.input = input;
        }
        serde_json::to_vec(&body)
    }
}
