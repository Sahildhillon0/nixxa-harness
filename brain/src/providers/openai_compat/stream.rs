//! Chat Completions SSE chunks → [`BrainEvent`]s.
//!
//! Text deltas are passed on live. The text and tool calls are held until the stream ends
//! (`[DONE]`, or the end of the body after a finished choice), then emitted in order: the text as
//! one `Say`, each tool call as an `Act`, then `Done` unless the step called tools, then `Usage`.
//! Some servers (e.g. Ollama) send a whole tool call in one chunk and finish with `stop`, so any
//! completed tool call counts, whatever the finish reason, unless the output limit cut it.

use std::collections::BTreeMap;

use nixxa_contracts::{Action, ActionId, ActionRequest, BrainError, BrainEvent, Intent, Usage};
use serde_json::{Value, json};

use super::errors;
use super::prompted::Ending;
use super::quirks::{self, Prices};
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
    prices: Prices,
    /// The step's cost in micro-dollars, when the server reported it.
    cost: Option<u64>,
    text: String,
    calls: BTreeMap<u64, Call>,
    finish_reason: Option<String>,
    /// The step's tokens: input, output, and how many of the input came from the server's cache.
    usage: Option<(u64, u64, u64)>,
    finished: bool,
    /// Tools are prompted (D-111): a call is the JSON block that ends the answer.
    prompted: bool,
}

/// What one event produced.
pub(crate) type Items = Vec<Result<BrainEvent, BrainError>>;

impl Decoder {
    pub(crate) fn new(
        tools: ToolMap,
        key: String,
        local: bool,
        model: String,
        reports_cost: bool,
        prices: Prices,
    ) -> Self {
        Self {
            tools,
            key,
            local,
            model,
            reports_cost,
            prices,
            cost: None,
            text: String::new(),
            calls: BTreeMap::new(),
            finish_reason: None,
            usage: None,
            finished: false,
            prompted: false,
        }
    }

    /// Reads a call from the end of the answer, for a model whose tools are prompted.
    pub(crate) fn prompted(self, prompted: bool) -> Self {
        Self { prompted, ..self }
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
        // Groq may put it in `x_groq.usage` instead.
        for usage in [&chunk["usage"], &chunk["x_groq"]["usage"]] {
            if let (Some(prompt), Some(completion)) =
                (usage["prompt_tokens"].as_u64(), usage["completion_tokens"].as_u64())
            {
                let cached = usage["prompt_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0);
                self.usage = Some((prompt, completion, cached));
            }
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
        // Reasoning is shown while it streams; the provider's own form isn't kept here.
        if let Some(text) = reasoning_text(delta) {
            items.push(Ok(BrainEvent::ReasoningDelta { text }));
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
        let (input_tokens, output_tokens, cached_tokens) = self.usage?;
        // A local server bills nothing; a server that reports its cost is believed; anything
        // else has no price, and none is guessed.
        let cost_micro_usd = if self.local {
            Some(0)
        } else if self.reports_cost {
            self.cost
        } else {
            quirks::cost_micro_usd(self.prices, &self.model, input_tokens, output_tokens)
        };
        Some(Ok(BrainEvent::Usage { usage: Usage { input_tokens, output_tokens, cached_tokens, cost_micro_usd } }))
    }

    fn finish(&mut self) -> Items {
        let reason = self.finish_reason.clone().unwrap_or_default();
        let mut items: Items = Vec::new();
        if reason == "content_filter" {
            items.extend(self.usage());
            items.push(Err(BrainError::Provider("the server filtered the model's answer".into())));
            return items;
        }
        let mut text = std::mem::take(&mut self.text);
        let truncated = reason == "length";
        // A prompted call ends the answer as a JSON block (D-111); the text before it is said.
        if self.prompted && !truncated && self.calls.is_empty() {
            match super::prompted::parse(&text) {
                Some(Ending::Call(before, tool, arguments)) => {
                    text = before;
                    let call = Call { id: prompted_id(), name: tool, arguments: arguments.to_string() };
                    self.calls.insert(0, call);
                }
                Some(Ending::Broken(before, tool, why)) => {
                    // A call the model meant but wrote wrong goes back to it to write again,
                    // like a native call that can't run (D-107), never ending the turn as "done".
                    if !before.trim().is_empty() {
                        items.push(Ok(BrainEvent::Intent { intent: Intent::Say { text: before } }));
                    }
                    let tool = tool.filter(|name| tools::valid_name(name)).unwrap_or_else(|| "invalid_call".into());
                    let why = format!(
                        "your tool call couldn't be read: {why}. Write it again as one fenced JSON block, \
                         {{\"tool\": \"<name>\", \"arguments\": {{ ... }}}}, ending your answer"
                    );
                    let action = Action::Unavailable { tool, input: json!({}), why };
                    let request = ActionRequest { id: ActionId::new(prompted_id()), action, reason: None };
                    items.push(Ok(BrainEvent::Intent { intent: Intent::Act { request } }));
                    items.extend(self.usage());
                    return items;
                }
                None => {}
            }
            // Nothing said and nothing called: a model with a tool-call format of its own wrote
            // its call there, and the server, with no tools declared, dropped it. Not "done".
            if self.calls.is_empty() && text.trim().is_empty() {
                items.extend(self.usage());
                items.push(Err(BrainError::Provider(
                    "the model ended its answer with no text and no JSON tool call. A model with a \
                     tool-call format of its own (gpt-oss, for one) loses its calls when its tools are \
                     prompted: set Tool calls to native in its profile (/connect, then e)"
                        .into(),
                )));
                return items;
            }
        }
        if !text.trim().is_empty() {
            items.push(Ok(BrainEvent::Intent { intent: Intent::Say { text } }));
        }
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
                // Some servers omit the id; an id unique to this answer is enough.
                let id = if call.id.is_empty() { format!("call_{index}") } else { call.id };
                match tools::to_intent(&self.tools, &call.name, id, input) {
                    Ok(intent) => {
                        acted = true;
                        items.push(Ok(BrainEvent::Intent { intent }));
                    }
                    Err(err) => {
                        items.extend(self.usage());
                        items.push(Err(err));
                        return items;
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

/// An id for a prompted call, unique in the session: the model gives none.
fn prompted_id() -> String {
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    format!("prompted-{stamp:x}-{n}")
}

/// The readable reasoning in a delta: `reasoning` (OpenRouter, Groq) or `reasoning_content`
/// (DeepSeek, Qwen), else the text or summaries in `reasoning_details`. An encrypted detail has
/// nothing to show (D-204).
fn reasoning_text(delta: &Value) -> Option<String> {
    let plain = [&delta["reasoning"], &delta["reasoning_content"]];
    if let Some(text) = plain.into_iter().filter_map(Value::as_str).find(|text| !text.is_empty()) {
        return Some(text.to_string());
    }
    let details = delta["reasoning_details"].as_array()?;
    let text: String = details.iter().filter_map(|d| d["text"].as_str().or_else(|| d["summary"].as_str())).collect();
    Some(text).filter(|text| !text.is_empty())
}

fn malformed(why: &str) -> BrainError {
    BrainError::Provider(format!("malformed response stream: {why}"))
}
