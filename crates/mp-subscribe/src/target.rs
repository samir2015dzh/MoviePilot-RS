//! 搜索与匹配共用的订阅目标识别（Python `app/chain/subscribe/metadata.py` 的目标准备部分）。

use mp_classify::model::{ClassificationResult, Selection};
use mp_classify::reference::resolve_category_reference;
use mp_meta::MetaInfo;
use mp_recognize::MediaInfo;
use serde_json::Value;

use crate::chain::{SubscribeChain, shown};
use crate::error::SubscribeResult;
use crate::meta::build_subscribe_meta;
use crate::metadata::FreshFacts;
use crate::model::SubscriptionSnapshot;

/// 已确定的订阅目标：识别用的元数据与带订阅分类的媒体。
#[derive(Debug, Clone)]
pub struct SubscribeTarget {
    /// 由订阅构造的元数据。
    pub meta: MetaInfo,
    /// 识别结果。
    pub media: MediaInfo,
}

impl SubscribeChain {
    /// 按订阅指定的分类覆盖识别结果的二级分类（Python `apply_subscription_classification`）。
    ///
    /// 分类标识优先，已删除或停用时退回保存的路径；没有指定或都无效时保持自动分类。
    pub async fn apply_subscription_classification(
        &self,
        mut media: MediaInfo,
        subscribe: &SubscriptionSnapshot,
    ) -> MediaInfo {
        let value = |text: &Option<String>| text.clone().map(Value::from);
        let resolution = resolve_category_reference(
            self.service.active_policy().as_ref(),
            value(&subscribe.media_category_id).as_ref(),
            value(&subscribe.media_category).as_ref(),
            media
                .media_type()
                .map(|kind| Value::from(kind.as_str()))
                .as_ref(),
        );
        if resolution.category_id.is_none() && resolution.path.is_empty() {
            return media;
        }
        let library = resolution.path.join("/");
        let stored = media.classification();
        let mut result = stored
            .and_then(ClassificationResult::from_value)
            .unwrap_or_default();
        result.effective = Some(Selection {
            category_id: resolution.category_id,
            category_path: resolution.path,
            rule_id: None,
            source: Some("subscription".to_owned()),
        });
        media.set_classification(Some(result.to_value()), &library);
        self.media.finalize(media).await
    }

    /// 重新识别订阅目标并应用订阅分类；类型无效或识别不到时记日志并返回 `None`。
    ///
    /// `action` 是日志里的动作，如“检查资源”“搜索”。
    ///
    /// # Errors
    ///
    /// 识别链出错。
    pub async fn identify_target(
        &self,
        subscribe: &SubscriptionSnapshot,
        facts: &mut FreshFacts,
        action: &str,
    ) -> SubscribeResult<Option<SubscribeTarget>> {
        let Ok(mut meta) = build_subscribe_meta(subscribe, &self.media.parse_options()) else {
            tracing::error!(
                "订阅《{}》的媒体类型不受支持，暂时无法{action}",
                subscribe.name
            );
            return Ok(None);
        };
        let Some(media) = self.fresh_media(subscribe, &mut meta, facts).await? else {
            tracing::warn!(
                "未识别到媒体信息，标题：{}，媒体来源：{}，媒体 ID：{}",
                subscribe.name,
                shown(subscribe.media_source.as_deref()),
                shown(subscribe.media_id.as_deref())
            );
            return Ok(None);
        };
        let media = self
            .apply_subscription_classification(media, subscribe)
            .await;
        Ok(Some(SubscribeTarget { meta, media }))
    }
}
