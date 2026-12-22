//! 协议对拍用的替身：记录请求的宿主与审计日志。

mod compact;

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use compact::{compact, same};
use mp_auth::store::UserRecord;
use mp_mcp::database::DatabaseCall;
use mp_mcp::host::{ApiRequest, ApiResponse, BoxFuture, Host, Notice, ServiceResult};
use mp_mcp::knowledge::{KnowledgeConfig, KnowledgeReply};
use regex::Regex;
use serde_json::{Map, Value, json};
use tracing_subscriber::layer::{Context, SubscriberExt as _};

/// 契约里的账号。
pub fn user(value: &Value) -> UserRecord {
    UserRecord {
        id: value["id"].as_i64().unwrap(),
        name: value["name"].as_str().unwrap().to_owned(),
        is_active: value["is_active"].as_bool().unwrap(),
        is_superuser: value["is_superuser"].as_bool().unwrap(),
        permissions: Some(value["permissions"].clone()).filter(|value| !value.is_null()),
        notification_identity: value["notification_identity"].as_str().unwrap().to_owned(),
        ..UserRecord::default()
    }
}

/// 响应里的 `{x:98305}` 展开成重复的字符。
pub fn expand(text: &str) -> String {
    let pattern = Regex::new(r"\{(.):(\d+)\}").unwrap();
    pattern
        .replace_all(text, |found: &regex::Captures<'_>| {
            found[1].repeat(found[2].parse().unwrap())
        })
        .into_owned()
}

/// 收集审计日志。
#[derive(Clone, Default)]
pub struct Audit(Arc<Mutex<Vec<String>>>);

struct Message(String);

impl tracing::field::Visit for Message {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            write!(self.0, "{value:?}").unwrap();
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Audit {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let mut message = Message(String::new());
        event.record(&mut message);
        if message.0.starts_with("MCP 个人密钥审计") {
            self.0.lock().unwrap().push(message.0);
        }
    }
}

impl Audit {
    pub fn install() -> Self {
        let audit = Self::default();
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(audit.clone()))
            .unwrap();
        audit
    }

    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

/// 按用例返回固定响应的宿主。
pub struct FakeHost {
    version: String,
    users: Vec<Value>,
    database: bool,
    knowledge: KnowledgeConfig,
    state: Mutex<State>,
}

struct State {
    step: Value,
    knowledge: KnowledgeConfig,
    answers: Vec<Value>,
    calls: Vec<Value>,
}

impl FakeHost {
    pub fn new(contract: &Value, settings: &Value) -> Self {
        let origin = settings["knowledge"].as_str();
        let knowledge = KnowledgeConfig {
            enabled: origin.is_some(),
            origin: origin.unwrap_or_default().to_owned(),
        };
        Self {
            version: contract["version"].as_str().unwrap().to_owned(),
            users: contract["users"]
                .as_object()
                .unwrap()
                .values()
                .cloned()
                .collect(),
            database: settings["database"] == true,
            knowledge: knowledge.clone(),
            state: Mutex::new(State {
                step: Value::Null,
                knowledge,
                answers: Vec::new(),
                calls: Vec::new(),
            }),
        }
    }

    pub fn start(&self, step: &Value) {
        let mut state = self.state.lock().unwrap();
        state.step = step.clone();
        state.answers = step["knowledge"].as_array().cloned().unwrap_or_default();
        state.knowledge = self.knowledge.clone();
        state.calls.clear();
    }

    pub fn take_calls(&self) -> Vec<Value> {
        std::mem::take(&mut self.state.lock().unwrap().calls)
    }

    fn record(&self, name: &str, call: &Value) -> Value {
        let mut state = self.state.lock().unwrap();
        state.calls.push(json!({name: call}));
        state.step.clone()
    }

    fn service(&self, call: &Value) -> BoxFuture<'_, ServiceResult> {
        let step = self.record("service", call);
        let result = step.get("service").cloned().unwrap_or_else(|| json!({}));
        Box::pin(async move { Ok(result) })
    }

    fn find(&self, id: i64) -> Value {
        let found = self.users.iter().find(|user| user["id"] == id);
        found.unwrap().clone()
    }
}

impl Host for FakeHost {
    fn version(&self) -> String {
        self.version.clone()
    }

    fn database_enabled(&self) -> bool {
        self.database
    }

    fn knowledge_config(&self) -> KnowledgeConfig {
        self.state.lock().unwrap().knowledge.clone()
    }

    fn knowledge_post(
        &self,
        url: String,
        payload: Value,
        _timeout: Duration,
    ) -> BoxFuture<'_, Result<KnowledgeReply, String>> {
        let step = self.record("knowledge", &json!({"url": url, "payload": payload}));
        let mut state = self.state.lock().unwrap();
        let answer = state.answers.remove(0);
        let change = &step["knowledge_change"];
        if let Some(enabled) = change["enabled"].as_bool() {
            state.knowledge.enabled = enabled;
        }
        if let Some(origin) = change["origin"].as_str() {
            origin.clone_into(&mut state.knowledge.origin);
        }
        Box::pin(async move {
            if answer == "error" {
                return Err("传输失败".to_owned());
            }
            Ok(KnowledgeReply {
                status: u16::try_from(answer["status"].as_u64().unwrap()).unwrap(),
                content_type: answer["content_type"].as_str().unwrap().to_owned(),
                body: expand(answer["body"].as_str().unwrap()).into_bytes(),
            })
        })
    }

    fn superuser(&self) -> BoxFuture<'_, Result<UserRecord, String>> {
        let found = user(&self.find(1));
        Box::pin(async move { Ok(found) })
    }

    fn user(&self, id: i64) -> BoxFuture<'_, Result<Option<UserRecord>, String>> {
        let mut found = self.find(id);
        let changed = self.state.lock().unwrap().step["current_user"].clone();
        let missing = changed["missing"] == true;
        for (key, value) in changed.as_object().into_iter().flatten() {
            found[key] = value.clone();
        }
        Box::pin(async move { Ok((!missing).then(|| user(&found))) })
    }

    fn call_api(&self, request: ApiRequest) -> BoxFuture<'_, Result<ApiResponse, String>> {
        let caller = &request.caller;
        let is_superuser = caller
            .narrowed
            .as_ref()
            .map_or(caller.user.is_superuser, |narrowed| narrowed.is_superuser);
        let step = self.record(
            "api",
            &json!({
                "method": request.method,
                "path": request.path,
                "query": request.query,
                "body": request.body,
                "timeout": request.timeout.as_secs(),
                "caller": {
                    "user_id": caller.user.id,
                    "username": caller.user.name,
                    "is_superuser": is_superuser,
                },
            }),
        );
        let given = step["api"].clone();
        Box::pin(async move {
            if given["error"] == true {
                return Err("传输失败".to_owned());
            }
            Ok(ApiResponse {
                status: u16::try_from(given["status"].as_u64().unwrap()).unwrap(),
                headers: given["headers"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(name, value)| (name.to_lowercase(), value.as_str().unwrap().to_owned()))
                    .collect(),
                body: expand(given["body"].as_str().unwrap()).into_bytes(),
            })
        })
    }

    fn send_message(&self, notice: Notice) -> BoxFuture<'_, Result<(), String>> {
        let step = self.record(
            "message",
            &json!({
                "title": notice.title,
                "text": notice.text,
                "image": notice.image,
                "rich_message": notice.rich_message,
            }),
        );
        let error = step["message_error"].as_str().map(str::to_owned);
        Box::pin(async move { error.map_or(Ok(()), Err) })
    }

    fn downloader<'a>(
        &'a self,
        client: Option<&'a str>,
        action: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFuture<'a, ServiceResult> {
        self.service(&json!({
            "tool": "downloader_operation",
            "action": action,
            "selector": client,
            "arguments": arguments,
        }))
    }

    fn mediaserver<'a>(
        &'a self,
        server: Option<&'a str>,
        action: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFuture<'a, ServiceResult> {
        self.service(&json!({
            "tool": "mediaserver_operation",
            "action": action,
            "selector": server,
            "arguments": arguments,
        }))
    }

    fn database(&self, call: DatabaseCall) -> BoxFuture<'_, ServiceResult> {
        let action = match call {
            DatabaseCall::Tables => "tables",
            DatabaseCall::Schema { .. } => "schema",
            DatabaseCall::Statement { limit: None, .. } => "write",
            DatabaseCall::Statement { .. } => "query",
        };
        self.service(&json!({"tool": "database_operation", "action": action}))
    }
}
