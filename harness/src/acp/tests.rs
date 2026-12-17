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

struct SecretReply;

#[async_trait]
impl Brain for SecretReply {
    fn describe(&self) -> BrainInfo {
        Writer.describe()
    }

    async fn think(&self, _: Context) -> Result<BrainStream, BrainError> {
        let text = format!("the key is sk-ant-api03-{}", "x".repeat(40));
        Ok(Box::pin(futures::stream::iter([
            Ok(BrainEvent::TextDelta { text: text.clone() }),
            Ok(BrainEvent::Intent { intent: Intent::Say { text } }),
            Ok(BrainEvent::Intent { intent: Intent::Done { summary: "end".into() } }),
        ])))
    }
}

#[tokio::test]
async fn streamed_secret_reaches_the_editor_only_as_a_scrubbed_message() {
    let mut editor = Editor::start(Arc::new(SecretReply)).await;
    editor.prompt(4).await;
    let mut chunks = Vec::new();
    loop {
        let frame = editor.next().await;
        assert!(!frame.to_string().contains("sk-ant-"), "raw key reached the editor");
        if frame["id"] == 4 {
            break;
        }
        let update = &frame["params"]["update"];
        if update["sessionUpdate"] == "agent_message_chunk" {
            chunks.push(update["content"]["text"].as_str().unwrap().to_owned());
        }
    }
    assert_eq!(chunks.len(), 1);
    assert!(chunks[0].starts_with("the key is ‹secret:anthropic-key#"));
    editor.close().await;
}

struct TwoWrites(tokio::sync::Notify);

#[async_trait]
impl Brain for TwoWrites {
    fn describe(&self) -> BrainInfo {
        Writer.describe()
    }

    async fn think(&self, context: Context) -> Result<BrainStream, BrainError> {
        use futures::StreamExt;
        if context.messages.last().is_some_and(|m| m.role == nixxa_contracts::Role::Observation) {
            self.0.notified().await;
            Writer.think(context).await
        } else {
            // Omit Done so the controller asks for a second step in this turn.
            Ok(Box::pin(Writer.think(context).await?.take(1)))
        }
    }
}

#[tokio::test]
async fn locking_mid_turn_blocks_the_second_write_but_model_changes_must_wait() {
    for legacy in [false, true] {
        let brain = Arc::new(TwoWrites(tokio::sync::Notify::new()));
        let mut editor = Editor::start(brain.clone()).await;
        editor.prompt(4).await;
        let first = editor.next().await;
        let permission = editor.next().await;
        assert_eq!(permission["method"], "session/request_permission");
        editor
            .send(json!({"id":permission["id"],"result":{"outcome":{"outcome":"selected","optionId":"allow"}}}))
            .await;
        assert_eq!(editor.next().await["params"]["update"]["status"], "in_progress");
        assert_eq!(editor.next().await["params"]["update"]["content"][0]["type"], "diff");
        if legacy {
            editor.send(json!({"id":5,"method":"session/set_mode","params":{"modeId":"locked"}})).await;
            assert_eq!(editor.next().await["result"], json!({}));
        } else {
            editor.mode("locked").await;
        }
        editor.send(json!({"id":6,"method":"session/set_config_option","params":{"configId":"model","value":"scripted:default"}})).await;
        assert_eq!(editor.next().await["error"]["code"], -32600);
        brain.0.notify_one();
        let second = editor.next().await;
        let call = &second["params"]["update"];
        assert_eq!(call["kind"], "edit");
        assert_ne!(call["toolCallId"], first["params"]["update"]["toolCallId"]);
        let result = editor.next().await;
        let update = &result["params"]["update"];
        assert_eq!(update["toolCallId"], call["toolCallId"]);
        assert_eq!(update["status"], "failed");
        assert!(update["rawOutput"]["reason"].as_str().unwrap().contains("LOCKED"));
        assert_eq!(editor.next().await["id"], 4);
        editor.close().await;
    }
}

#[tokio::test]
async fn mandatory_action_permission_keeps_its_own_card_during_a_plan() {
    use nixxa_contracts::{ApprovalPort, Asking, Event, Plan, PlanVerdict, Verdict};

    // Keep the simulated approval requests separate from controller startup events.
    let (tx, mut rx) = mpsc::unbounded_channel();
    let ports = events::Ports { key: "s".into(), tx, auto: Default::default(), locks: Default::default() };
    let (notices, _startup) = mpsc::unbounded_channel();
    let agent = Agent {
        settings: Settings::default(),
        fake: Some(Arc::new(Writer)),
        initialized: true,
        sessions: HashMap::new(),
        notices,
    };
    let mut session = Session::new(&agent, "s", std::env::current_dir().unwrap()).await.unwrap();
    let mut cards = Vec::new();
    let mut send = |frame: Value| {
        cards.push(frame);
        Ok(())
    };
    let plan = Plan { summary: "Check the project".into(), steps: vec![] };
    let proposed = Event::PlanProposed { turn: "t".into(), plan: plan.clone() };
    session.notice("s", Notice::Event(Box::new(proposed)), 1, &mut send).unwrap();
    let mut approval = Box::pin(ports.ask_plan(&plan));
    assert!(futures::poll!(&mut approval).is_pending());
    session.notice("s", rx.try_recv().unwrap().1, 2, &mut send).unwrap();
    session.pending.take().unwrap().1.send(true).unwrap();
    assert_eq!(approval.await, PlanVerdict::Approved(plan));
    let request = ActionRequest {
        id: "sensitive-read".into(),
        action: Action::Sandbox { action: SandboxAction::ReadFile { path: ".env".into() } },
        reason: None,
    };
    let mut ask = Box::pin(ports.ask(&request, "secret file", Asking::Always));
    assert!(futures::poll!(&mut ask).is_pending());
    session.notice("s", rx.try_recv().unwrap().1, 3, &mut send).unwrap();
    session.pending.take().unwrap().1.send(false).unwrap();
    assert!(matches!(ask.await, Verdict::Deny(_)));
    let plan_id = &cards[0]["params"]["update"]["toolCallId"];
    assert!(plan_id.is_string());
    assert_eq!(cards[2]["params"]["toolCall"]["toolCallId"], *plan_id);
    assert_eq!(cards[3]["params"]["toolCall"]["toolCallId"], "sensitive-read");
    session.commands.send(Command::Shutdown).await.unwrap();
    session.task.await.unwrap();
}

#[tokio::test]
async fn locking_refuses_a_permission_still_open_in_the_editor() {
    for legacy in [false, true] {
        let mut editor = Editor::start(Arc::new(Writer)).await;
        editor.prompt(4).await;
        let call = editor.next().await;
        let permission = editor.next().await;
        assert_eq!(permission["method"], "session/request_permission");
        if legacy {
            editor.send(json!({"id":5,"method":"session/set_mode","params":{"modeId":"locked"}})).await;
            assert_eq!(editor.next().await["result"], json!({}));
        } else {
            editor.mode("locked").await;
        }
        // The editor didn't see the refusal yet and answers allow: nothing may be written.
        editor
            .send(json!({"id":permission["id"],"result":{"outcome":{"outcome":"selected","optionId":"allow"}}}))
            .await;
        let result = editor.next().await;
        let update = &result["params"]["update"];
        assert_eq!(update["toolCallId"], call["params"]["update"]["toolCallId"]);
        assert_eq!(update["status"], "failed", "{result}");
        assert!(update["rawOutput"]["reason"].as_str().unwrap().contains("LOCKED"), "{result}");
        assert_eq!(editor.next().await["id"], 4);
        editor.close().await;
    }
}
