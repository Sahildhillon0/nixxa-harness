//! Chat Completions SSE chunks → [`BrainEvent`]s.
//!
//! Text deltas are passed on live. The text and tool calls are held until the stream ends
//! (`[DONE]`, or the end of the body after a finished choice), then emitted in order: the text as
//! one `Say`, each tool call as an `Act`, then `Done` unless the step called tools, then `Usage`.
//! Some servers (e.g. Ollama) send a whole tool call in one chunk and finish with `stop`, so any
//! completed tool call counts, whatever the finish reason, unless the output limit cut it.

use std::collections::BTreeMap;

use nixxa_contracts::{ActionId, ActionRequest, BrainError, BrainEvent, Intent, Usage};
use serde_json::{Value, json};

use super::errors;
use crate::providers::common::tools::{self, ToolMap};

#[derive(Default)]
struct Call {
    id: String,
    name: String,
    arguments: String,
}

/// Decodes one response stream.
pub(crate) struct Decoder {
    tools: ToolMap,
    key: String,
    local: bool,
    model: String,
    reports_cost: bool,
    /// The step's cost in micro-dollars, when the server reported it.
    cost: Option<u64>,
    text: String,
    calls: BTreeMap<u64, Call>,
    finish_reason: Option<String>,
    usage: Option<(u64, u64)>,
    finished: bool,
}

/// What one event produced.
pub(crate) type Items = Vec<Result<BrainEvent, BrainError>>;

impl Decoder {
    pub(crate) fn new(tools: ToolMap, key: String, local: bool, model: String, reports_cost: bool) -> Self {
        Self {
            tools,
            key,
            local,
            model,
            reports_cost,
            cost: None,
            text: String::new(),
            calls: BTreeMap::new(),
            finish_reason: None,
            usage: None,
            finished: false,
        }
    }

    pub(crate) fn finished(&self) -> bool {
        self.finished
    }

    /// One SSE `data` payload.
    pub(crate) fn on_event(&mut self, data: &str) -> Items {
        if self.finished {
            return Vec::new();
        }
        if data.trim() == "[DONE]" {
            self.finished = true;
            return self.finish();
        }
        let chunk: Value = match serde_json::from_str(data) {
            Ok(chunk) => chunk,
            Err(_) => return vec![Err(malformed("a chunk is not valid JSON"))],
        };
        if !chunk["error"].is_null() {
            self.finished = true;
            let err = errors::from_stream_error(&chunk["error"], &self.key);
            return vec![Err(errors::explain_no_tools(err, &self.model))];
        }
        if let (Some(prompt), Some(completion)) =
            (chunk["usage"]["prompt_tokens"].as_u64(), chunk["usage"]["completion_tokens"].as_u64())
        {
            self.usage = Some((prompt, completion));
        }
        // OpenRouter reports the step's cost in credits, which are US dollars.
        if let Some(cost) = chunk["usage"]["cost"].as_f64().filter(|c| c.is_finite() && *c >= 0.0) {
            self.cost = Some((cost * 1_000_000.0).round() as u64);
        }
        let mut items = Vec::new();
        let Some(choice) = chunk["choices"].as_array().and_then(|choices| choices.first()) else { return items };
        let delta = &choice["delta"];
        if let Some(piece) = delta["content"].as_str().filter(|p| !p.is_empty()) {
            self.text.push_str(piece);
            items.push(Ok(BrainEvent::TextDelta { text: piece.to_string() }));
        }
        if let Some(pieces) = delta["tool_calls"].as_array() {
            for piece in pieces {
                let Some(index) = piece["index"].as_u64() else {
                    return vec![Err(malformed("a tool call has no index"))];
                };
                let call = self.calls.entry(index).or_default();
                if let Some(id) = piece["id"].as_str().filter(|id| !id.is_empty()) {
                    call.id = id.to_string();
                }
                if let Some(name) = piece["function"]["name"].as_str() {
                    call.name.push_str(name);
                }
                if let Some(arguments) = piece["function"]["arguments"].as_str() {
                    call.arguments.push_str(arguments);
                }
            }
        }
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.finish_reason = Some(reason.to_string());
        }
        items
    }

    /// The body ended. Fine after a finished choice; otherwise the stream was cut.
    pub(crate) fn on_end(&mut self) -> Items {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        if self.finish_reason.is_some() {
            return self.finish();
        }
        vec![Err(BrainError::Network("the response stream ended before the answer finished".into()))]
    }

    fn usage(&self) -> Option<Result<BrainEvent, BrainError>> {
        let (input_tokens, output_tokens) = self.usage?;
        // A local server bills nothing; a server that reports its cost is believed; anything
        // else has no price, and none is guessed.
        let cost_micro_usd = if self.local {
            Some(0)
        } else if self.reports_cost {
            self.cost
        } else {
            None
        };
        Some(Ok(BrainEvent::Usage { usage: Usage { input_tokens, output_tokens, cost_micro_usd } }))
    }

    fn finish(&mut self) -> Items {
        let reason = self.finish_reason.clone().unwrap_or_default();
        let mut items: Items = Vec::new();
        if reason == "content_filter" {
            items.extend(self.usage());
            items.push(Err(BrainError::Provider("the server filtered the model's answer".into())));
            return items;
        }
        let text = std::mem::take(&mut self.text);
        if !text.trim().is_empty() {
            items.push(Ok(BrainEvent::Intent { intent: Intent::Say { text } }));
        }
        let truncated = reason == "length";
        let mut acted = false;
        if !truncated {
            for (index, call) in std::mem::take(&mut self.calls) {
                let input = if call.arguments.trim().is_empty() {
                    Ok(json!({}))
                } else {
                    serde_json::from_str(&call.arguments)
                };
                let Ok(input) = input else {
                    items.extend(self.usage());
                    items.push(Err(malformed("a tool call's arguments are not valid JSON")));
                    return items;
                };
                if call.name == "propose_plan" {
                    acted = true;
                    match parse_plan(input) {
                        Ok((summary, steps)) => {
                            items.push(Ok(BrainEvent::Intent { intent: Intent::Plan { summary, steps } }));
                        }
                        Err(err) => {
                            items.extend(self.usage());
                            items.push(Err(err));
                            return items;
                        }
                    }
                } else {
                    match tools::to_action(&self.tools, &call.name, input) {
                        Ok(action) => {
                            acted = true;
                            // Some servers omit the id; an id unique to this answer is enough.
                            let id = if call.id.is_empty() { format!("call_{index}") } else { call.id };
                            let request = ActionRequest { id: ActionId::new(id), action, reason: None };
                            items.push(Ok(BrainEvent::Intent { intent: Intent::Act { request } }));
                        }
                        Err(err) => {
                            items.extend(self.usage());
                            items.push(Err(err));
                            return items;
                        }
                    }
                }
            }
        }
        if !acted {
            let summary = match reason.as_str() {
                "stop" | "tool_calls" | "" => "done".to_string(),
                "length" => "stopped: output limit".to_string(),
                other => format!("stopped: {other}"),
            };
            items.push(Ok(BrainEvent::Intent { intent: Intent::Done { summary } }));
        }
        items.extend(self.usage());
        items
    }
}

fn malformed(why: &str) -> BrainError {
    BrainError::Provider(format!("malformed response stream: {why}"))
}

fn parse_plan(input: Value) -> Result<(String, Vec<nixxa_contracts::PlanStep>), BrainError> {
    let obj = input.as_object().ok_or_else(|| BrainError::Provider("propose_plan input must be an object".into()))?;
    let summary = obj
        .get("summary")
        .and_then(Value::as_str)
        .ok_or_else(|| BrainError::Provider("summary is required".into()))?
        .to_string();
    let steps_arr =
        obj.get("steps").and_then(Value::as_array).ok_or_else(|| BrainError::Provider("steps is required".into()))?;
    if steps_arr.is_empty() {
        return Err(BrainError::Provider("steps must not be empty".into()));
    }
    let mut steps = Vec::new();
    for (i, s) in steps_arr.iter().enumerate() {
        let so = s.as_object().ok_or_else(|| BrainError::Provider(format!("step {} is not an object", i)))?;
        let kind = so
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| BrainError::Provider(format!("step {} missing kind", i)))?;
        let id = so
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| BrainError::Provider(format!("step {} missing id", i)))?
            .to_string();
        let expect = so.get("expect").and_then(Value::as_str).map(str::to_string);
        let checks: Vec<String> = so
            .get("checks")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        match kind {
            "patch" => {
                let path = so
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| BrainError::Provider(format!("step {} missing path", i)))?
                    .to_string();
                let edits_arr = so
                    .get("edits")
                    .and_then(Value::as_array)
                    .ok_or_else(|| BrainError::Provider(format!("step {} missing edits", i)))?;
                let mut edits = Vec::new();
                for e in edits_arr {
                    let eo = e.as_object().ok_or_else(|| BrainError::Provider("edit not object".into()))?;
                    let search = eo
                        .get("search")
                        .and_then(Value::as_str)
                        .ok_or_else(|| BrainError::Provider("search required".into()))?
                        .to_string();
                    let replace = eo
                        .get("replace")
                        .and_then(Value::as_str)
                        .ok_or_else(|| BrainError::Provider("replace required".into()))?
                        .to_string();
                    edits.push(nixxa_contracts::Edit { search, replace });
                }
                let expected_hash = so
                    .get("expected_hash")
                    .and_then(Value::as_str)
                    .ok_or_else(|| BrainError::Provider(format!("step {} missing expected_hash", i)))?
                    .to_string();
                steps.push(nixxa_contracts::PlanStep::Patch { id, path, edits, expected_hash, expect, checks });
            }
            "exec" => {
                let command = so
                    .get("command")
                    .and_then(Value::as_str)
                    .ok_or_else(|| BrainError::Provider(format!("step {} missing command", i)))?
                    .to_string();
                let cwd = so.get("cwd").and_then(Value::as_str).map(str::to_string);
                let timeout_ms = so.get("timeout_ms").and_then(Value::as_u64);
                let expect_failure = so.get("expect_failure").and_then(Value::as_bool).unwrap_or(false);
                steps.push(nixxa_contracts::PlanStep::Exec {
                    id,
                    command,
                    cwd,
                    timeout_ms,
                    expect,
                    checks,
                    expect_failure,
                });
            }
            other => return Err(BrainError::Provider(format!("unknown step kind `{}`", other))),
        }
    }
    Ok((summary, steps))
}
