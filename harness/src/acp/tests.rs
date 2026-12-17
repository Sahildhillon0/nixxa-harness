use super::*;
use async_trait::async_trait;
use nixxa_contracts::{
    Action, ActionRequest, BrainError, BrainEvent, BrainInfo, BrainStream, Context, Intent, SandboxAction,
};

struct Writer;

#[async_trait]
impl Brain for Writer {
    fn describe(&self) -> BrainInfo {
        crate::wiring::scripted().0.describe()
    }
    async fn think(&self, context: Context) -> Result<BrainStream, BrainError> {
        let request = ActionRequest {
            id: format!("write-{}", context.messages.len()).into(),
            action: Action::Sandbox {
                action: SandboxAction::WriteFile { path: "hello.txt".into(), content: "hello\n".into() },
            },
            reason: None,
        };
        Ok(Box::pin(futures::stream::iter([
            Ok(BrainEvent::Intent { intent: Intent::Act { request } }),
            Ok(BrainEvent::Intent { intent: Intent::Done { summary: "end".into() } }),
        ])))
    }
}

struct Editor {
    tx: mpsc::Sender<io::Result<String>>,
    rx: mpsc::UnboundedReceiver<Value>,
    task: tokio::task::JoinHandle<io::Result<()>>,
    key: Value,
}

impl Editor {
    async fn start(brain: Arc<dyn Brain>) -> Self {
        let (tx, input) = mpsc::channel(8);
        let (out, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(serve(Settings::default(), Some(brain), input, move |frame| {
            out.send(frame).unwrap();
            Ok(())
        }));
        let mut editor = Self { tx, rx, task, key: Value::Null };
        editor.send(json!({"id":"init","method":"initialize","params":{"protocolVersion":1}})).await;
        let init = editor.next().await;
        assert_eq!(init["id"], "init");
        assert_eq!(init["result"]["protocolVersion"], 1);
        editor.send(json!({"id":2,"method":"session/new","params":{"cwd":std::env::current_dir().unwrap(),"mcpServers":[]}})).await;
        let new = editor.next().await;
        assert_eq!(new["result"]["configOptions"][0]["currentValue"], "ask", "{new}");
        assert_eq!(new["result"]["configOptions"][1]["currentValue"], "scripted:default");
        editor.key = new["result"]["sessionId"].clone();
        assert!(editor.key.is_string());
        editor
    }

    async fn send(&self, mut frame: Value) {
        frame["jsonrpc"] = json!("2.0");
        if self.key.is_string() && frame.get("method").is_some() {
            frame["params"]["sessionId"] = self.key.clone();
        }
        self.tx.send(Ok(frame.to_string())).await.unwrap();
    }

    async fn next(&mut self) -> Value {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), self.rx.recv()).await.unwrap().unwrap();
        assert_eq!(frame["jsonrpc"], "2.0");
        if let Some(method) = frame.get("method") {
            assert!(
                method == "session/update" || method == "session/request_permission",
                "unexpected editor operation: {frame}"
            );
            assert_eq!(frame["params"]["sessionId"], self.key);
        }
        frame
    }

    async fn mode(&mut self, mode: &str) {
        self.send(json!({"id":3,"method":"session/set_config_option","params":{"configId":"mode","value":mode}})).await;
        let reply = self.next().await;
        assert_eq!(reply["result"]["configOptions"][0]["currentValue"], mode, "{reply}");
    }

    async fn prompt(&self, id: u32) {
        self.send(json!({"id":id,"method":"session/prompt","params":{"prompt":[{"type":"text","text":"hello"}]}}))
            .await;
    }

    async fn close(self) {
        drop(self.tx);
        self.task.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn only_explicit_permission_produces_a_write_diff_and_cancel_finishes_the_prompt() {
    let mut editor = Editor::start(Arc::new(Writer)).await;
    for (id, option) in [(4, "deny"), (5, "allow"), (6, "cancel")] {
        editor.prompt(id).await;
        let call = editor.next().await;
        let update = &call["params"]["update"];
        assert_eq!(update["sessionUpdate"], "tool_call", "{call}");
        let permission = editor.next().await;
        assert_eq!(permission["method"], "session/request_permission");
        assert_eq!(permission["params"]["toolCall"]["toolCallId"], update["toolCallId"]);
        if option == "cancel" {
            editor.send(json!({"method":"session/cancel","params":{}})).await;
        } else {
            editor
                .send(json!({"id":permission["id"],"result":{"outcome":{"outcome":"selected","optionId":option}}}))
                .await;
        }
        if option == "allow" {
            assert_eq!(editor.next().await["params"]["update"]["status"], "in_progress");
        }
        let result = editor.next().await;
        let action = &result["params"]["update"];
        assert_eq!(action["sessionUpdate"], "tool_call_update");
        assert_eq!(action["toolCallId"], update["toolCallId"]);
        let content = &action["content"][0];
        if option == "allow" {
            assert_eq!(action["status"], "completed");
            assert_eq!(content["type"], "diff");
            assert_eq!(content["path"], json!(std::env::current_dir().unwrap().join("hello.txt")));
            assert_eq!(content["newText"], "hello\n");
        } else {
            assert_eq!(action["status"], "failed", "{result}");
            assert_ne!(content["type"], "diff");
        }
        let end = editor.next().await;
        assert_eq!(end["id"], id);
        assert_eq!(end["result"]["stopReason"], if option == "cancel" { "cancelled" } else { "end_turn" });
    }
    editor.close().await;
}

#[tokio::test]
async fn plan_requires_consent_and_streams_each_state_without_duplicating_text() {
    let mut editor = Editor::start(crate::wiring::scripted().0).await;
    editor.mode("plan").await;
    editor.prompt(4).await;
    let mut states = Vec::new();
    let mut chunks = Vec::new();
    let mut permissions = 0;
    loop {
        let frame = editor.next().await;
        if frame["id"] == 4 {
            assert_eq!(frame["result"]["stopReason"], "end_turn");
            break;
        }
        if frame["method"] == "session/request_permission" {
            assert_eq!(frame["params"]["toolCall"]["kind"], "think");
            permissions += 1;
            editor.send(json!({"id":frame["id"],"result":{"outcome":{"outcome":"selected","optionId":"allow"}}})).await;
        }
        let u = &frame["params"]["update"];
        match u["sessionUpdate"].as_str() {
            Some("plan") => states.push(u["entries"][0]["status"].clone()),
            Some("agent_message_chunk") => chunks.push(u["content"]["text"].clone()),
            _ => {}
        }
    }
    assert_eq!(permissions, 1);
    assert_eq!(states, ["pending", "in_progress", "completed"]);
    assert_eq!(chunks.len(), 1, "{chunks:?}");
    assert!(chunks[0].as_str().unwrap().contains("Here is the plan"));
    editor.close().await;
}

#[tokio::test]
async fn locked_denies_and_auto_allows_without_prompting() {
    let mut editor = Editor::start(Arc::new(Writer)).await;
    for (mode, expected) in [("locked", "failed"), ("auto", "completed")] {
        editor.mode(mode).await;
        editor.prompt(4).await;
        let mut status = Value::Null;
        loop {
            let frame = editor.next().await;
            if frame["id"] == 4 {
                break;
            }
            assert_eq!(frame["method"], "session/update");
            status = frame["params"]["update"]["status"].clone();
        }
        assert_eq!(status, expected);
    }
    editor.close().await;
}

#[tokio::test]
async fn an_unknown_model_or_malformed_permission_cannot_authorize_an_action() {
    let mut editor = Editor::start(Arc::new(Writer)).await;
    editor
        .send(json!({"id":3,"method":"session/set_config_option","params":{"configId":"model","value":"unknown"}}))
        .await;
    assert_eq!(editor.next().await["error"]["code"], -32602);
    editor.prompt(4).await;
    let _call = editor.next().await;
    let permission = editor.next().await;
    editor.send(json!({"id":"stale","result":{"outcome":{"outcome":"selected","optionId":"allow"}}})).await;
    editor.send(json!({"id":permission["id"],"result":{"outcome":{"outcome":"cancelled","optionId":"allow"}}})).await;
    assert_eq!(editor.next().await["params"]["update"]["status"], "failed");
    assert_eq!(editor.next().await["id"], 4);
    editor.close().await;
}
