use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    arguments::utf16_prefix,
    provider::{ToolCall, ToolDefinition},
};

pub const ENGINE_IDS: &[&str] = &[
    "etl",
    "runtime",
    "evaluate",
    "weaver",
    "weaver-orch",
    "dyad",
    "stage",
];

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GateDecision {
    Confirm,
    #[serde(alias = "revise", alias = "chat")]
    Reject,
}

impl GateDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confirm => "confirm",
            Self::Reject => "reject",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GateResolution {
    pub decision: GateDecision,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GateOption {
    pub label: String,
    pub decision: GateDecision,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GateRequest {
    pub gate: String,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<GateOption>>,
}

pub fn parse_gate_request(call: &ToolCall) -> Result<GateRequest, String> {
    let args = arguments(call, "request_confirmation")?;
    let options = args["options"]
        .as_array()
        .map(|options| {
            options
                .iter()
                .map(|option| {
                    serde_json::from_value(option.clone())
                        .map_err(|error| format!("Invalid request_confirmation option: {error}"))
                })
                .collect::<Result<_, _>>()
        })
        .transpose()?;
    Ok(GateRequest {
        gate: required(&args, "gate", &call.name)?,
        summary: required(&args, "summary", &call.name)?,
        options,
    })
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionOptionKind {
    Model,
    Skip,
    Freeform,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UserQuestionOption {
    pub label: String,
    pub description: String,
    pub kind: QuestionOptionKind,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UserQuestionRequest {
    pub header: String,
    pub question: String,
    pub options: Vec<UserQuestionOption>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserQuestionAnswer {
    pub selected_index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freeform_text: Option<String>,
}

pub fn parse_user_question_request(call: &ToolCall) -> Result<UserQuestionRequest, String> {
    let args = arguments(call, "ask_user_question")?;
    let header = required(&args, "header", &call.name)?;
    let question = required(&args, "question", &call.name)?;
    let presets = args["options"]
        .as_array()
        .filter(|options| (2..=4).contains(&options.len()))
        .ok_or("ask_user_question requires 2 to 4 `options`.")?;
    let mut options = presets
        .iter()
        .enumerate()
        .map(|(index, option)| {
            let name = format!("ask_user_question option {}", index + 1);
            Ok::<_, String>(UserQuestionOption {
                label: required(option, "label", &name)?,
                description: required(option, "description", &name)?,
                kind: QuestionOptionKind::Model,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    options.extend([
        UserQuestionOption {
            label: "Skip".into(),
            description: "Let the model continue with its best judgment.".into(),
            kind: QuestionOptionKind::Skip,
        },
        UserQuestionOption {
            label: "Answer freely".into(),
            description: "Type an open-ended answer instead of choosing a preset option.".into(),
            kind: QuestionOptionKind::Freeform,
        },
    ]);
    Ok(UserQuestionRequest {
        header,
        question,
        options,
    })
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineSwitchRequest {
    pub target_engine: String,
    pub reason: String,
    pub handoff_summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommended_next_action: Option<String>,
}

pub fn parse_engine_switch_request(call: &ToolCall) -> Result<EngineSwitchRequest, String> {
    let args = arguments(call, "request_engine_switch")?;
    let target_engine = args["targetEngine"].as_str()
        .filter(|engine| *engine != "stage" && ENGINE_IDS.contains(engine))
        .ok_or("request_engine_switch requires targetEngine to be one of: etl, runtime, evaluate, weaver, weaver-orch, dyad.")?;
    let recommended_next_action = args
        .get("recommendedNextAction")
        .map(|value| {
            value.as_str().ok_or(
                "request_engine_switch `recommendedNextAction` must be a string when provided.",
            )
        })
        .transpose()?
        .filter(|action| !action.is_empty())
        .map(str::to_owned);
    Ok(EngineSwitchRequest {
        target_engine: target_engine.into(),
        reason: required(&args, "reason", &call.name)?,
        handoff_summary: required(&args, "handoffSummary", &call.name)?,
        recommended_next_action,
    })
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineContextPolicy {
    PreserveFull,
    Summary,
    Fresh,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineTransition {
    pub source: &'static str,
    pub decision: &'static str,
    pub from_engine: String,
    pub to_engine: String,
    pub reason: String,
    pub handoff_summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommended_next_action: Option<String>,
    pub context_policy: EngineContextPolicy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_summary: Option<String>,
}

pub fn create_model_engine_transition(
    from_engine: &str,
    request: &EngineSwitchRequest,
    decision: GateDecision,
) -> EngineTransition {
    EngineTransition {
        source: "model_request",
        decision: match decision {
            GateDecision::Confirm => "confirmed",
            GateDecision::Reject => "rejected",
        },
        from_engine: from_engine.into(),
        to_engine: request.target_engine.clone(),
        reason: request.reason.clone(),
        handoff_summary: request.handoff_summary.clone(),
        recommended_next_action: request.recommended_next_action.clone(),
        context_policy: EngineContextPolicy::PreserveFull,
        context_summary: None,
    }
}

pub fn render_engine_handoff_packet(transition: &EngineTransition) -> String {
    let policy = match transition.context_policy {
        EngineContextPolicy::PreserveFull => "preserve_full",
        EngineContextPolicy::Summary => "summary",
        EngineContextPolicy::Fresh => "fresh",
    };
    let mut lines = vec![
        "[engine_handoff]".into(),
        format!("Source: {}", transition.source),
        format!("Decision: {}", transition.decision),
        format!("From Engine: {}", transition.from_engine),
        format!("To Engine: {}", transition.to_engine),
        format!("Context Policy: {policy}"),
        format!("Reason: {}", bounded(&transition.reason)),
        "Handoff Summary:".into(),
        bounded(&transition.handoff_summary),
    ];
    for (label, value) in [
        ("Context Summary:", &transition.context_summary),
        (
            "Recommended Next Action:",
            &transition.recommended_next_action,
        ),
    ] {
        if let Some(value) = value.as_ref().filter(|value| !value.is_empty()) {
            lines.extend([label.into(), bounded(value)]);
        }
    }
    lines.push("[/engine_handoff]".into());
    lines.join("\n")
}

pub fn interaction_tool_definitions() -> Vec<ToolDefinition> {
    serde_json::from_str(include_str!("interaction-tools.json"))
        .expect("bundled interaction schemas")
}

fn arguments(call: &ToolCall, name: &str) -> Result<Value, String> {
    if call.name != name {
        return Err(format!("Expected {name}, received {}.", call.name));
    }
    let arguments = if call.arguments.is_empty() {
        "{}"
    } else {
        &call.arguments
    };
    vesicle_session::parse_session_json(arguments)
        .map_err(|error| format!("Invalid {name} arguments: {error}"))
}

fn required(args: &Value, key: &str, tool: &str) -> Result<String, String> {
    args[key]
        .as_str()
        .filter(|value| !js_trim(value).is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("{tool} requires a non-empty `{key}` string."))
}

pub(crate) fn js_trim(text: &str) -> &str {
    text.trim_matches(|ch: char| ch.is_whitespace() && ch != '\u{85}' || ch == '\u{feff}')
}

fn bounded(value: &str) -> String {
    let value = value.replace("\r\n", "\n").replace('\r', "\n");
    let value = js_trim(&value);
    if value.encode_utf16().count() > 6000 {
        format!("{}\n...[truncated]", utf16_prefix(value, 5980))
    } else {
        value.into()
    }
}
