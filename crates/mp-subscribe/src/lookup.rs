//! 以共同的 TMDB 身份确认跨来源订阅（Python `app/application/subscription/lookup.py`）。
//!
//! 只读取快照和注入的身份投影能力（[`IdentityProjector`]，由启动流程接入 `mp_recognize::IdentityConverter`），
//! 不修改旧订阅，也不把标题相似视为身份等价。

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use mp_recognize::identity::{TMDB, resolve_explicit};

use crate::model::{SubscriptionIdentity, SubscriptionSnapshot};
use crate::priority::{MOVIE, TV};

/// 端口方法返回的异步结果。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 来源身份投影到 TMDB 的结果（转换后媒体信息的 `id` 与 `season`）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectedIdentity {
    /// TMDB 标识。
    pub media_id: String,
    /// 来源投影确定的季号。
    pub season: Option<i64>,
}

/// 媒体身份转换端口（Python `MediaChain.convert_media_identity(target_source=TMDB, ...)`）。
pub trait IdentityProjector: Send + Sync {
    /// 把类型明确的影视身份投影到 TMDB；无法转换时为 `Ok(None)`，查询失败为 `Err`。
    fn project<'a>(
        &'a self,
        identity: &'a SubscriptionIdentity,
    ) -> BoxFuture<'a, Result<Option<ProjectedIdentity>, String>>;
}

/// 尚未接入身份转换时的投影端口：任何来源都无法转换（Python 转换不到结果时的分支）。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoProjection;

impl IdentityProjector for NoProjection {
    fn project<'a>(
        &'a self,
        _identity: &'a SubscriptionIdentity,
    ) -> BoxFuture<'a, Result<Option<ProjectedIdentity>, String>> {
        Box::pin(async { Ok(None) })
    }
}

/// 从已持久化的订阅构造完整身份（Python `subscription_identity`）；缺少成对来源和标识时为 `None`。
#[must_use]
pub fn subscription_identity(record: &SubscriptionSnapshot) -> Option<SubscriptionIdentity> {
    let (media_source, media_id) =
        resolve_explicit(record.media_source.as_deref(), record.media_id.as_deref())?;
    Some(SubscriptionIdentity {
        media_source,
        media_id,
        media_type: record.media_type.clone(),
        season: record.season,
        episode_group: record.episode_group.clone(),
    })
}

/// 在一次操作内缓存身份投影（含失败），避免同作品多季或批量查询重复转换；缓存不跨实例保留。
pub struct IdentityLookup {
    projector: Arc<dyn IdentityProjector>,
    cache: HashMap<SubscriptionIdentity, Option<SubscriptionIdentity>>,
}

impl std::fmt::Debug for IdentityLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdentityLookup")
            .field("cached", &self.cache.len())
            .finish_non_exhaustive()
    }
}

/// 外部查询前限定用户、影视类型、剧集组与季，并排除同来源记录；空用户名保留跳过查重的语义。
fn candidates<'a>(
    identity: &SubscriptionIdentity,
    records: &'a [SubscriptionSnapshot],
    username: Option<&str>,
) -> Vec<&'a SubscriptionSnapshot> {
    let media_type = identity.media_type.as_deref();
    if username == Some("") || !matches!(media_type, Some(MOVIE | TV)) {
        return Vec::new();
    }
    let filled = |value: &Option<String>| value.as_deref().is_some_and(|v| !v.is_empty());
    records
        .iter()
        .filter(|r| {
            r.media_type.as_deref() == media_type
                && r.episode_group == identity.episode_group
                && (identity.season.is_none() || r.season == identity.season)
                && (username.is_none() || r.username.as_deref() == username)
                && filled(&r.media_source)
                && filled(&r.media_id)
                && r.media_source.as_deref() != Some(identity.media_source.as_str())
        })
        .collect()
}

impl IdentityLookup {
    /// 以投影端口构造。
    #[must_use]
    pub fn new(projector: Arc<dyn IdentityProjector>) -> Self {
        Self {
            projector,
            cache: HashMap::new(),
        }
    }

    /// 共同身份；转换故障只影响跨源确认，不阻断原来源订阅。
    async fn resolve(&mut self, identity: &SubscriptionIdentity) -> Option<SubscriptionIdentity> {
        if identity.media_source == TMDB {
            return Some(identity.clone());
        }
        if let Some(cached) = self.cache.get(identity) {
            return cached.clone();
        }
        let resolved = match self.projector.project(identity).await {
            Ok(projected) => projected.and_then(|projected| {
                let (media_source, media_id) =
                    resolve_explicit(Some(TMDB), Some(&projected.media_id))?;
                Some(SubscriptionIdentity {
                    media_source,
                    media_id,
                    season: identity.season.or(projected.season),
                    ..identity.clone()
                })
            }),
            Err(error) => {
                tracing::warn!(
                    error,
                    "订阅跨源身份查询失败，沿用原身份：{}:{}",
                    identity.media_source,
                    identity.media_id
                );
                None
            }
        };
        self.cache.insert(identity.clone(), resolved.clone());
        resolved
    }

    /// 查找其他来源中身份已确认等价的订阅，保持输入顺序（Python `find`、`async_find`）。
    pub async fn find(
        &mut self,
        identity: &SubscriptionIdentity,
        records: &[SubscriptionSnapshot],
        username: Option<&str>,
    ) -> Vec<SubscriptionSnapshot> {
        let candidates = candidates(identity, records, username);
        if candidates.is_empty() {
            return Vec::new();
        }
        let Some(target) = self.resolve(identity).await else {
            return Vec::new();
        };
        let mut matched = Vec::new();
        for record in candidates {
            let Some(own) = subscription_identity(record) else {
                continue;
            };
            if self.resolve(&own).await.is_some_and(|candidate| {
                candidate.media_id == target.media_id
                    && (target.season.is_none() || target.season == candidate.season)
            }) {
                matched.push(record.clone());
            }
        }
        matched
    }
}
