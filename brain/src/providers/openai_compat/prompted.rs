//! Tools for models without tool calling (D-111): the tools are described in the system prompt,
//! the model calls one by answering with a fenced JSON block, and the history is sent back as
//! plain text, which every chat template takes.
//!
//! One call per answer. What comes before the block is the model's text; the block is the call.
//! An answer whose block isn't a call (no `tool`, or not JSON) is text, never a guessed call.

use serde_json::{Value, json};

/// The system prompt's tool section, for these tool definitions (`{name, description, input_schema}`).
pub(crate) fn instructions(definitions: &[Value]) -> String {
    let mut text = String::from(
        "## Tools\n\nYou can call tools. To call one, end your answer with one fenced JSON block, and \
         nothing after it:\n\n```json\n{\"tool\": \"<name>\", \"arguments\": { ... }}\n```\n\nCall one \
         tool per answer; its result comes back in the next message. When you need no tool, answer \
         without a block.\n\nThe tools:\n",
    );
    for definition in definitions {
        text.push_str(&format!(
            "\n- `{}`: {}\n  arguments (JSON Schema): {}\n",
            definition["name"].as_str().unwrap_or_default(),
            definition["description"].as_str().unwrap_or_default(),
            definition["input_schema"]
        ));
    }
    text
}

/// Rewrites rendered Chat Completions messages as plain text: each tool call becomes the JSON
/// block the model would have written, each result a user message naming its call, and
/// neighbouring messages of one role are joined.
pub(crate) fn flatten(messages: &mut Vec<Value>) {
    let mut out: Vec<Value> = Vec::new();
    for message in messages.drain(..) {
        let (role, content) = match message["role"].as_str() {
            Some("assistant") => {
                let mut text = message["content"].as_str().unwrap_or_default().to_string();
                for call in message["tool_calls"].as_array().into_iter().flatten() {
                    let arguments: Value = serde_json::from_str(call["function"]["arguments"].as_str().unwrap_or("{}"))
                        .unwrap_or(json!({}));
                    let block = json!({ "tool": call["function"]["name"], "arguments": arguments });
                    if !text.is_empty() {
                        text.push_str("\n\n");
                    }
                    text.push_str(&format!("```json\n{block}\n```"));
                }
                ("assistant", text)
            }
            Some("tool") => (
                "user",
                format!(
                    "[Result of your tool call {}]\n{}",
                    message["tool_call_id"].as_str().unwrap_or_default(),
                    message["content"].as_str().unwrap_or_default()
                ),
            ),
            Some(role @ ("user" | "system")) if message["content"].is_string() => (
                if role == "user" { "user" } else { "system" },
                message["content"].as_str().unwrap_or_default().to_string(),
            ),
            Some(_) => {
                out.push(message.clone());
                continue;
            }
            None => continue,
        };
        match out.last_mut() {
            Some(last) if last["role"] == role && last["content"].is_string() => {
                let joined = format!("{}\n\n{content}", last["content"].as_str().unwrap_or_default());
                last["content"] = json!(joined);
            }
            _ => out.push(json!({ "role": role, "content": content })),
        }
    }
    *messages = out;
}

/// The call at the end of an answer, if it ends with one: `(text before it, tool, arguments)`.
pub(crate) fn parse(answer: &str) -> Option<(String, String, Value)> {
    let trimmed = answer.trim_end();
    let body = trimmed.strip_suffix("```")?;
    let open = body.rfind("```")?;
    let block = body[open + 3..].trim_start_matches("json").trim();
    let value: Value = serde_json::from_str(block).ok()?;
    let tool = value["tool"].as_str()?.to_string();
    let arguments = match value.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(arguments) => arguments.clone(),
    };
    Some((body[..open].trim_end().to_string(), tool, arguments))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_at_the_end_is_read_and_anything_else_is_text() {
        let answer = "Let me look.\n\n```json\n{\"tool\": \"read_file\", \"arguments\": {\"path\": \"a.rs\"}}\n```\n";
        assert_eq!(parse(answer), Some(("Let me look.".into(), "read_file".into(), json!({ "path": "a.rs" }))));
        assert_eq!(parse("```\n{\"tool\": \"list_dir\"}\n```"), Some((String::new(), "list_dir".into(), json!({}))));
        assert_eq!(parse("Done. No tools needed."), None);
        assert_eq!(parse("```json\n{\"path\": \"a.rs\"}\n```"), None, "no tool: text");
        assert_eq!(parse("```json\n{not json}\n```"), None);
        assert_eq!(parse("```json\n{\"tool\": \"x\"}\n```\nand more after"), None, "a call ends the answer");
    }

    #[test]
    fn the_history_goes_back_as_text_with_each_call_as_its_block() {
        let mut messages = vec![
            json!({ "role": "system", "content": "sys" }),
            json!({ "role": "user", "content": "go" }),
            json!({ "role": "assistant", "content": "Looking.", "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"a.rs\"}" } }] }),
            json!({ "role": "tool", "tool_call_id": "c1", "content": "fn main() {}" }),
            json!({ "role": "user", "content": "and?" }),
        ];
        flatten(&mut messages);
        assert_eq!(messages.len(), 4, "{messages:#?}");
        assert_eq!(
            messages[2]["content"],
            "Looking.\n\n```json\n{\"arguments\":{\"path\":\"a.rs\"},\"tool\":\"read_file\"}\n```"
        );
        assert_eq!(messages[3]["role"], "user");
        assert_eq!(messages[3]["content"], "[Result of your tool call c1]\nfn main() {}\n\nand?");
        assert!(messages.iter().all(|m| m.get("tool_calls").is_none()));
        let parsed = parse(messages[2]["content"].as_str().unwrap()).unwrap();
        assert_eq!(parsed.1, "read_file", "what goes back reads as the call it was");
    }

    #[test]
    fn the_instructions_list_every_tool_with_its_schema() {
        let text =
            instructions(&[json!({ "name": "exec", "description": "Run.", "input_schema": { "type": "object" } })]);
        assert!(text.contains("- `exec`: Run.") && text.contains(r#"{"type":"object"}"#), "{text}");
    }
}
