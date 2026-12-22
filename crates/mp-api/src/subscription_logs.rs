//! 单个订阅日志的实时流（Python `subexecution.py` 的 `get_subscription_logs` 与 `_FileLogAdapter.follow`）。
//!
//! 流的产生与释放见 [`crate::live`]。流持续期间不占用数据库连接，每隔一段时间重新核对资源令牌（含用户是否启用、权限是否变化）与订阅归属，
//! 任何一项不再成立就结束。

use std::io;
use std::sync::Arc;

use mp_auth::service::AuthService;
use mp_auth::token::TokenPayload;
use mp_log::{LogCursor, ScopedLogReader};
use serde_json::Value;

use crate::AppState;
use crate::live::{Feed, KEEPALIVE, Piece};
use crate::response::ApiError;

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

/// 若干条日志，末尾附一个心跳。
pub(crate) fn events(lines: &[String]) -> String {
    let mut out = String::new();
    for line in lines {
        encode(&mut out, line);
    }
    out.push_str(KEEPALIVE);
    out
}

/// 单个订阅的日志。
pub(crate) struct SubscriptionFeed {
    pub(crate) state: AppState,
    pub(crate) service: Arc<AuthService>,
    pub(crate) subscription_id: i64,
    /// 建立连接时的资源令牌
    pub(crate) token: Option<String>,
    pub(crate) reader: ScopedLogReader,
    pub(crate) cursor: LogCursor,
}

impl Feed for SubscriptionFeed {
    async fn allowed(&mut self) -> bool {
        let Ok(user) = self
            .service
            .verify_resource_token(self.token.as_deref())
            .await
        else {
            return false;
        };
        authorize(&self.state, &self.service, self.subscription_id, &user)
            .await
            .is_ok()
    }

    async fn poll(&mut self) -> Piece {
        let reader = self.reader.clone();
        let mut cursor = self.cursor;
        let read = tokio::task::spawn_blocking(move || {
            reader.follow(&mut cursor).map(|lines| (lines, cursor))
        })
        .await;
        match read {
            Ok(Ok((lines, cursor))) => {
                self.cursor = cursor;
                Piece::More(events(&lines))
            }
            Ok(Err(error)) => {
                tracing::warn!("订阅日志实时流中断：{error}");
                Piece::Broken(io::Error::other(error))
            }
            Err(error) => Piece::Broken(io::Error::other(error)),
        }
    }
}
