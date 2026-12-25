//! 三个消息平台的本机替身与不等待的运行时钩子；`mp-api` 与 `moviepilot` 的测试也按路径引用本文件。
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mp_notify::runtime::{BoxFuture, Hooks, NotifyEnv, SleepKind, SystemHooks};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// 合成凭据：任何日志、响应与错误里都不得出现。
pub const TELEGRAM_TOKEN: &str = "123456:telegram-token-synthetic";
pub const WECHAT_SECRET: &str = "wechat-app-secret-synthetic";
pub const CLAWBOT_TOKEN: &str = "clawbot-token-synthetic";
pub const SECRETS: &[&str] = &[TELEGRAM_TOKEN, WECHAT_SECRET, CLAWBOT_TOKEN];

/// 替身收到的一次发送。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    /// `telegram`、`wechat` 或 `clawbot`。
    pub channel: &'static str,
    /// 接收人。
    pub target: String,
    /// 正文。
    pub text: String,
}

#[derive(Default)]
struct State {
    sent: Vec<Sent>,
    /// 各渠道接下来失败几次。
    failing: HashMap<&'static str, usize>,
    /// 各渠道的响应延迟。
    delays: HashMap<&'static str, Duration>,
    /// Telegram 待拉取的更新；收到更大的位置后删除。
    updates: Vec<Value>,
    /// `ClawBot` 待拉取的消息。
    inbox: Vec<Value>,
    /// 不发送消息的 Telegram 调用：方法名与参数。
    calls: Vec<(String, String)>,
}

impl State {
    /// 该渠道的这一次请求是否失败。
    fn fails(&mut self, channel: &'static str) -> bool {
        self.failing.get_mut(channel).is_some_and(|left| {
            let fail = *left > 0;
            *left = left.saturating_sub(1);
            fail
        })
    }
}

/// 本机替身：一个端口同时扮演三个平台。
#[derive(Clone)]
pub struct Platform {
    pub base: String,
    state: Arc<Mutex<State>>,
}

impl Platform {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, Arc::clone(&shared)));
            }
        });
        Self { base, state }
    }

    /// 该渠道接下来的 `times` 次发送返回失败；`confirm` 是 Telegram 确认更新的请求，`gettoken` 是企业微信取凭据时
    /// 直接断开连接。
    pub fn fail(&self, channel: &'static str, times: usize) {
        self.state.lock().unwrap().failing.insert(channel, times);
    }

    /// 该渠道的发送延迟响应。
    pub fn delay(&self, channel: &'static str, delay: Duration) {
        self.state.lock().unwrap().delays.insert(channel, delay);
    }

    /// 取出已收到的发送，按渠道与接收人排序。
    pub fn take(&self) -> Vec<Sent> {
        let mut sent = std::mem::take(&mut self.state.lock().unwrap().sent);
        sent.sort_by(|a, b| (a.channel, &a.target, &a.text).cmp(&(b.channel, &b.target, &b.text)));
        sent
    }

    /// 用户在 Telegram 发来一条更新。
    pub fn push_update(&self, update: Value) {
        self.state.lock().unwrap().updates.push(update);
    }

    /// 用户在 `ClawBot` 发来一条消息。
    pub fn push_clawbot(&self, message: Value) {
        self.state.lock().unwrap().inbox.push(message);
    }

    /// 平台还没有确认的更新数。
    pub fn pending_updates(&self) -> usize {
        self.state.lock().unwrap().updates.len()
    }

    /// 取出不发送消息的 Telegram 调用。
    pub fn take_calls(&self) -> Vec<(String, String)> {
        std::mem::take(&mut self.state.lock().unwrap().calls)
    }

    /// 已收到的 `(渠道, 接收人)`。
    pub fn take_targets(&self) -> Vec<(&'static str, String)> {
        let sent = self.take().into_iter();
        sent.map(|sent| (sent.channel, sent.target)).collect()
    }

    /// Telegram 渠道配置。
    pub fn telegram(&self, chat: &str) -> Value {
        self.conf(
            "telegram",
            "电报",
            &json!({
                "TELEGRAM_TOKEN": TELEGRAM_TOKEN, "TELEGRAM_CHAT_ID": chat, "API_URL": self.base,
            }),
        )
    }

    /// 企业微信应用渠道配置。
    pub fn wechat(&self) -> Value {
        self.conf("wechat", "企微", &json!({
            "WECHAT_CORPID": "corp", "WECHAT_APP_SECRET": WECHAT_SECRET, "WECHAT_APP_ID": "1000", "WECHAT_PROXY": self.base,
        }))
    }

    /// 微信 `ClawBot` 渠道配置；登录状态由调用方写入存储。
    pub fn clawbot(&self, target: Option<&str>) -> Value {
        self.conf(
            "wechatclawbot",
            "机器人",
            &json!({
                "WECHATCLAWBOT_BASE_URL": self.base, "WECHATCLAWBOT_DEFAULT_TARGET": target,
            }),
        )
    }

    #[allow(clippy::unused_self)]
    fn conf(&self, kind: &str, name: &str, config: &Value) -> Value {
        json!({
            "id": format!("id-{kind}"), "name": name, "type": kind, "enabled": true, "config": config,
            "switchs": ["资源下载", "整理入库", "订阅", "站点", "手动处理", "其它"],
        })
    }
}

/// 已登录的 `ClawBot` 状态。
pub fn clawbot_state(base: &str) -> Vec<u8> {
    json!({"bot_token": CLAWBOT_TOKEN, "account_id": "acc", "base_url": base})
        .to_string()
        .into_bytes()
}

async fn read_request(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> Option<(String, Vec<u8>)> {
    loop {
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
            let target = head.split(' ').nth(1)?.to_owned();
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, value)| value.trim().parse().unwrap());
            if buffer.len() >= end + 4 + length {
                let body = buffer[end + 4..end + 4 + length].to_vec();
                buffer.drain(..end + 4 + length);
                return Some((target, body));
            }
        }
        if stream.read_buf(buffer).await.ok()? == 0 {
            return None;
        }
    }
}

/// 表单或 JSON 正文里的字段。
pub fn field(body: &[u8], name: &str) -> String {
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        return match find(&value, name) {
            Some(Value::String(text)) => text,
            Some(other) => other.to_string(),
            None => String::new(),
        };
    }
    let url = format!("http://form/?{}", String::from_utf8_lossy(body));
    let url = mp_http::Url::parse(&url).unwrap();
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default()
}

fn find(value: &Value, name: &str) -> Option<Value> {
    match value {
        Value::Object(map) => map
            .get(name)
            .cloned()
            .or_else(|| map.values().find_map(|value| find(value, name))),
        Value::Array(items) => items.iter().find_map(|value| find(value, name)),
        _ => None,
    }
}

/// 内容固定的响应。
fn canned(path: &str) -> Option<Value> {
    Some(if path.contains("/getMe") {
        json!({"ok": true, "result": {"id": 1, "is_bot": true, "username": "bot"}})
    } else if path.contains("/cgi-bin/gettoken") {
        json!({"errcode": 0, "access_token": "at", "expires_in": 7200})
    } else if path.contains("get_bot_qrcode") {
        json!({"ret": 0, "qrcode": "qr-login-code", "qrcode_img_content": "https://qr.example.invalid/q?code=qr-login-code"})
    } else if path.contains("get_qrcode_status") {
        json!({"ret": 0, "status": "wait"})
    } else {
        return None;
    })
}

async fn serve(mut stream: TcpStream, state: Arc<Mutex<State>>) {
    let mut buffer = Vec::new();
    while let Some((path, body)) = read_request(&mut stream, &mut buffer).await {
        if path.contains("/cgi-bin/gettoken") && state.lock().unwrap().fails("gettoken") {
            return;
        }
        if let Some(reply) = canned(&path) {
            respond(&mut stream, 200, &reply).await;
            continue;
        }
        let (channel, target) = if path.ends_with("/getUpdates") {
            let offset = field(&body, "offset").parse::<i64>().ok();
            let waits = field(&body, "timeout") != "0";
            let refused = {
                let mut state = state.lock().unwrap();
                let confirms = offset.is_some_and(|offset| {
                    let mut updates = state.updates.iter();
                    updates.any(|update| update["update_id"].as_i64().unwrap() < offset)
                });
                confirms && state.fails("confirm")
            };
            if refused {
                let reply = json!({"ok": false, "error_code": 400, "description": "Bad Request"});
                respond(&mut stream, 400, &reply).await;
                continue;
            }
            let updates = poll(&state, waits, |state| {
                if let Some(offset) = offset {
                    state
                        .updates
                        .retain(|update| update["update_id"].as_i64().unwrap() >= offset);
                }
                state.updates.clone()
            })
            .await;
            respond(&mut stream, 200, &json!({"ok": true, "result": updates})).await;
            continue;
        } else if path.contains("/ilink/bot/getupdates") {
            let messages = poll(&state, true, |state| std::mem::take(&mut state.inbox)).await;
            let reply = json!({"ret": 0, "msgs": messages, "get_updates_buf": "buf"});
            respond(&mut stream, 200, &reply).await;
            continue;
        } else if let Some(method) = [
            "sendChatAction",
            "answerCallbackQuery",
            "MyCommands",
            "/menu/",
        ]
        .iter()
        .find(|method| path.contains(*method))
        {
            let body = String::from_utf8_lossy(&body).into_owned();
            let call = path.rsplit('/').next().unwrap_or(method);
            let call = call.split('?').next().unwrap_or(call).to_owned();
            state.lock().unwrap().calls.push((call, body));
            respond(
                &mut stream,
                200,
                &json!({"ok": true, "result": true, "errcode": 0}),
            )
            .await;
            continue;
        } else if path.starts_with("/bot") {
            ("telegram", field(&body, "chat_id"))
        } else if path.contains("/cgi-bin/message/send") {
            ("wechat", field(&body, "touser"))
        } else if path.contains("/ilink/bot/sendmessage") {
            ("clawbot", field(&body, "to_user_id"))
        } else {
            respond(
                &mut stream,
                404,
                &json!({"ok": false, "description": "unknown"}),
            )
            .await;
            continue;
        };
        let (delay, fail) = {
            let mut state = state.lock().unwrap();
            let delay = state.delays.get(channel).copied();
            (delay, state.fails(channel))
        };
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        if fail {
            respond(&mut stream, 400, &json!({"ok": false, "error_code": 400, "description": "Bad Request", "errcode": 1, "ret": 1, "errmsg": "bad"})).await;
            continue;
        }
        state.lock().unwrap().sent.push(Sent {
            channel,
            target,
            text: String::from_utf8_lossy(&body).into_owned(),
        });
        let reply = json!({"ok": true, "result": {"message_id": 1, "chat": {"id": 1}}, "errcode": 0, "ret": 0});
        respond(&mut stream, 200, &reply).await;
    }
}

/// 长轮询：有内容立即返回，否则稍等再给出空结果。
async fn poll(
    state: &Mutex<State>,
    waits: bool,
    mut take: impl FnMut(&mut State) -> Vec<Value>,
) -> Vec<Value> {
    for _ in 0..20 {
        let items = take(&mut state.lock().unwrap());
        if !items.is_empty() || !waits {
            return items;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Vec::new()
}

async fn respond(stream: &mut TcpStream, status: u16, body: &Value) {
    let body = body.to_string();
    let reply = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(reply.as_bytes()).await;
}

/// 重试时不实际等待的钩子，其余同生产实现。
#[derive(Default)]
pub struct NoWait(SystemHooks);

impl Hooks for NoWait {
    fn sleep(&self, _kind: SleepKind, _seconds: f64) -> BoxFuture<'_, ()> {
        Box::pin(tokio::task::yield_now())
    }
    fn now(&self) -> f64 {
        self.0.now()
    }
    fn monotonic(&self) -> f64 {
        self.0.monotonic()
    }
    fn random_prefix(&self) -> String {
        self.0.random_prefix()
    }
    fn uuid4(&self) -> String {
        self.0.uuid4()
    }
    fn urandom(&self, size: usize) -> Vec<u8> {
        self.0.urandom(size)
    }
    fn getrandbits32(&self) -> u32 {
        self.0.getrandbits32()
    }
}

/// 不读环境代理的渠道环境。
pub fn env() -> NotifyEnv {
    NotifyEnv {
        hooks: Arc::new(NoWait::default()),
        proxy: None,
        trust_env: false,
        ..NotifyEnv::default()
    }
}
