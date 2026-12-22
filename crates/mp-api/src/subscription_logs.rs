//! 单个订阅日志的实时流（Python `subexecution.py` 的 `get_subscription_logs` 与 `_FileLogAdapter.follow`）。
//!
//! 流持续期间不占用数据库连接，每隔一段时间重新核对资源令牌（含用户是否启用、权限是否变化）与订阅归属，
//! 任何一项不再成立就结束。客户端断开时响应体被丢弃，读取随之停止。

use std::io;
use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::response::Response;
use futures_util::stream;
use mp_auth::service::AuthService;
use mp_auth::token::TokenPayload;
use mp_log::{LogCursor, ScopedLogReader};
use mp_search::ports::StopFlag;
use serde_json::Value;

use crate::AppState;
use crate::response::ApiError;
use crate::subscriptions::LogStreamTiming;

/// 没有新日志，或日志中的空行。
const KEEPALIVE: &str = ": keepalive\n\n";

/// 日志只对当前订阅的归属用户与管理员开放；不存在与无权查看都是 404，管理员查询不存在的订阅也一样。
pub(crate) async fn authorize(
    state: &AppState,
    service: &Arc<AuthService>,
    subscription_id: i64,
    user: &TokenPayload,
) -> Result<(), ApiError> {
    let subscribe = state
        .subscription_query(service)
        .get_public(subscription_id)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let allowed = subscribe.is_some_and(|view| {
        user.super_user == Some(true)
            || view.get("username").and_then(Value::as_str) == user.username.as_deref()
    });
    if allowed {
        Ok(())
    } else {
        Err(ApiError::not_found("订阅不存在或无权查看"))
    }
}

/// 一条日志编码为一个 SSE 事件。
fn encode(out: &mut String, line: &str) {
    if line.is_empty() {
        out.push_str(KEEPALIVE);
    } else {
        // 日志已按 Python `splitlines` 拆开，不会再含换行。
        out.push_str("data: ");
        out.push_str(line);
        out.push_str("\n\n");
    }
}

/// 一条日志实时流。
pub(crate) struct LogStream {
    pub(crate) state: AppState,
    pub(crate) service: Arc<AuthService>,
    pub(crate) subscription_id: i64,
    /// 建立连接时的资源令牌
    pub(crate) token: Option<String>,
    pub(crate) reader: ScopedLogReader,
    pub(crate) cursor: LogCursor,
    pub(crate) timing: LogStreamTiming,
    pub(crate) stop: StopFlag,
    /// 上次核对令牌与归属的时刻
    pub(crate) checked: Instant,
    /// 是否已读过一次；之后每次读取前先等待
    pub(crate) started: bool,
}

impl LogStream {
    /// 令牌与归属是否仍然有效；核对本身出错也按无效处理。
    async fn still_allowed(&mut self) -> bool {
        if self.checked.elapsed() < self.timing.recheck {
            return true;
        }
        let Ok(user) = self
            .service
            .verify_resource_token(self.token.as_deref())
            .await
        else {
            return false;
        };
        if authorize(&self.state, &self.service, self.subscription_id, &user)
            .await
            .is_err()
        {
            return false;
        }
        self.checked = Instant::now();
        true
    }

    /// 下一段输出；`None` 表示流结束。
    async fn next(&mut self) -> Option<io::Result<String>> {
        if std::mem::replace(&mut self.started, true) {
            tokio::time::sleep(self.timing.poll).await;
        }
        if self.stop.is_stopped() || !self.still_allowed().await {
            return None;
        }
        let reader = self.reader.clone();
        let mut cursor = self.cursor;
        let read = tokio::task::spawn_blocking(move || {
            reader.follow(&mut cursor).map(|lines| (lines, cursor))
        })
        .await;
        match read {
            Ok(Ok((lines, cursor))) => {
                self.cursor = cursor;
                let mut out = String::new();
                for line in &lines {
                    encode(&mut out, line);
                }
                out.push_str(KEEPALIVE);
                Some(Ok(out))
            }
            Ok(Err(error)) => {
                tracing::warn!("订阅日志实时流中断：{error}");
                Some(Err(io::Error::other(error)))
            }
            Err(error) => Some(Err(io::Error::other(error))),
        }
    }

    /// 作为响应体输出；读取失败时中断连接。
    pub(crate) fn into_response(self) -> Response {
        let body = stream::unfold(Some(self), |stream| async move {
            let mut stream = stream?;
            let chunk = stream.next().await?;
            let next = chunk.is_ok().then_some(stream);
            Some((chunk, next))
        });
        Response::new(Body::from_stream(body))
    }
}
