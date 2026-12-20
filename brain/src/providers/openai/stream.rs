//! Responses API stream events → [`BrainEvent`]s.
//!
//! Every event's data has a `type`. Text arrives as `response.output_text.delta` (passed on live);
//! each finished output item as `response.output_item.done`: `reasoning` (kept and sent back),
//! `function_call` (`call_id`, `name`, `arguments` as a JSON string) or `message`. The stream ends
//! with `response.completed`, `response.incomplete` (the output limit, or a filter) or
//! `response.failed`; an `error` event is an error. At the end, in order: each reasoning item as
//! `Reasoning`, the text as `Say`, each call as `Act`, then `Done` unless the step called tools,
//! then `Usage`.

use nixxa_contracts::{BrainError, BrainEvent, Intent, ProviderId, Usage};
use serde_json::{Value, json};

use super::{PROVIDER, pricing};
use crate::providers::common::scrub;
use crate::providers::common::tools::{self, ToolMap};
use crate::providers::openai_compat::errors;

/// How the response ended.
enum End {
    Completed,
    /// `incomplete_details.reason`.
    Incomplete(String),
}

/// Decodes one response stream.
pub(crate) struct Decoder {
    tools: ToolMap,
    key: String,
    model: String,
    text: String,
    reasoning: Vec<Value>,
    calls: Vec<(String, String, String)>,
    usage: Option<pricing::Tokens>,
    end: Option<End>,
    finished: bool,
    /// Whose reasoning this is: `openai`, or `azure` (D-115), so each sends back only its own.
    own: &'static str,
    /// Priced from OpenAI's table; not on Azure, which prices it its own way.
    priced: bool,
}

/// What one event produced.
pub(crate) type Items = Vec<Result<BrainEvent, BrainError>>;

impl Decoder {
    pub(crate) fn new(tools: ToolMap, key: String, model: String) -> Self {
        Self {
            tools,
            key,
            model,
            text: String::new(),
            reasoning: Vec::new(),
            calls: Vec::new(),
            usage: None,
            end: None,
            finished: false,
            own: PROVIDER,
            priced: true,
        }
    }

    /// Through Azure (D-115): its reasoning tagged `azure`, and no price.
    pub(crate) fn azure(self) -> Self {
        Self { own: super::AZURE, priced: false, ..self }
    }

    pub(crate) fn finished(&self) -> bool {
        self.finished
    }

    /// One SSE `data` payload.
    pub(crate) fn on_event(&mut self, data: &str) -> Items {
        if self.finished {
            return Vec::new();
        }
        let event: Value = match serde_json::from_str(data) {
            Ok(event) => event,
            Err(_) => return vec![Err(malformed("an event is not valid JSON"))],
        };
        match event["type"].as_str().unwrap_or_default() {
            "response.output_text.delta" => {
                let Some(piece) = event["delta"].as_str().filter(|p| !p.is_empty()) else { return Vec::new() };
                self.text.push_str(piece);
                vec![Ok(BrainEvent::TextDelta { text: piece.to_string() })]
            }
            "response.output_item.done" => {
                let item = &event["item"];
                match item["type"].as_str() {
                    Some("reasoning") => self.reasoning.push(item.clone()),
                    Some("function_call") => self.calls.push((
                        item["call_id"].as_str().unwrap_or_default().to_string(),
                        item["name"].as_str().unwrap_or_default().to_string(),
                        item["arguments"].as_str().unwrap_or_default().to_string(),
                    )),
                    _ => {}
                }
                Vec::new()
            }
            "response.completed" | "response.incomplete" => {
                let response = &event["response"];
                if response["usage"].is_object() {
                    self.usage = Some(pricing::Tokens::from_usage(&response["usage"]));
                }
                self.end = Some(match response["incomplete_details"]["reason"].as_str() {
                    Some(reason) => End::Incomplete(reason.to_string()),
                    None => End::Completed,
                });
                self.finished = true;
                self.finish()
            }
            "response.failed" => {
                self.finished = true;
                let error = &event["response"]["error"];
                vec![Err(errors::from_stream_error(error, &self.key))]
            }
            "error" => {
                self.finished = true;
                let message = event["message"].as_str().or(event["error"]["message"].as_str()).unwrap_or("no message");
                vec![Err(BrainError::Provider(scrub(message, &self.key)))]
            }
            _ => Vec::new(),
        }
    }

    /// The body ended without a final event: the stream was cut.
    pub(crate) fn on_end(&mut self) -> Items {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        vec![Err(BrainError::Network("the response stream ended before the answer finished".into()))]
    }

    fn usage_event(&self) -> Option<Result<BrainEvent, BrainError>> {
        let tokens = self.usage?;
        let usage = Usage {
            input_tokens: tokens.input,
            output_tokens: tokens.output,
            cached_tokens: tokens.cached,
            cost_micro_usd: if self.priced { pricing::cost_micro_usd(&self.model, &tokens) } else { None },
        };
        Some(Ok(BrainEvent::Usage { usage }))
    }

    fn finish(&mut self) -> Items {
        let mut items: Items = Vec::new();
        let reason = match &self.end {
            Some(End::Incomplete(reason)) => reason.clone(),
            _ => String::new(),
        };
        if reason == "content_filter" {
            items.extend(self.usage_event());
            items.push(Err(BrainError::Provider("OpenAI filtered the model's answer".into())));
            return items;
        }
        let truncated = !reason.is_empty();
        // A cut step's reasoning isn't kept: its calls are dropped below, and a reasoning item
        // sent back without the item that followed it is rejected by the API (D-100).
        let reasoning = std::mem::take(&mut self.reasoning);
        if !truncated {
            for item in reasoning {
                items.push(Ok(BrainEvent::Reasoning { provider: ProviderId::new(self.own), data: item }));
            }
        }
        let text = std::mem::take(&mut self.text);
        if !text.trim().is_empty() {
            items.push(Ok(BrainEvent::Intent { intent: Intent::Say { text } }));
        }
        let mut acted = false;
        if !truncated {
            for (id, name, arguments) in std::mem::take(&mut self.calls) {
                let input = if arguments.trim().is_empty() { Ok(json!({})) } else { serde_json::from_str(&arguments) };
                let Ok(input) = input else {
                    items.extend(self.usage_event());
                    items.push(Err(malformed("a tool call's arguments are not valid JSON")));
                    return items;
                };
                if id.is_empty() {
                    items.extend(self.usage_event());
                    items.push(Err(malformed("a tool call has no call_id")));
                    return items;
                }
                match tools::to_intent(&self.tools, &name, id, input) {
                    Ok(intent) => {
                        acted = true;
                        items.push(Ok(BrainEvent::Intent { intent }));
                    }
                    Err(err) => {
                        items.extend(self.usage_event());
                        items.push(Err(err));
                        return items;
                    }
                }
            }
        }
        if !acted {
            let summary = match reason.as_str() {
                "" => "done".to_string(),
                "max_output_tokens" => "stopped: output limit".to_string(),
                other => format!("stopped: {other}"),
            };
            items.push(Ok(BrainEvent::Intent { intent: Intent::Done { summary } }));
        }
        items.extend(self.usage_event());
        items
    }
}

fn malformed(why: &str) -> BrainError {
    BrainError::Provider(format!("malformed response stream: {why}"))
}
