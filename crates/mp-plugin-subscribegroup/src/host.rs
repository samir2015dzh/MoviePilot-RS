//! 插件用到的业务能力：没有二级分类时按媒体身份识别一次。

use mp_meta::MediaType;
use mp_recognize::{ChainHandle, RecognizeRequest};
use mp_runtime::event::BoxFuture;
use serde_json::Value;

/// 媒体识别。
pub trait Categories: Send + Sync {
    /// 媒体的二级分类；识别到了但没有分类时为 `None`，识别不到时返回原因，经 Outbox 投递的事件会重试。
    fn category<'a>(
        &'a self,
        kind: MediaType,
        media_source: &'a str,
        media_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>>;
}

/// 接到主程序的识别链。
#[derive(Debug, Clone)]
pub struct ChainCategories(pub ChainHandle);

impl Categories for ChainCategories {
    fn category<'a>(
        &'a self,
        kind: MediaType,
        media_source: &'a str,
        media_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            let request = RecognizeRequest {
                mtype: Some(kind),
                media_source: Some(media_source),
                media_id: Some(media_id),
                ..RecognizeRequest::default()
            };
            let chain = self.0.current();
            let media = chain.recognize_media(None, request).await;
            let media = media
                .map_err(|cause| cause.to_string())?
                // 来源回了错误内容时，得到的媒体没有身份。
                .filter(|media| media.identity().is_some())
                .ok_or("没有识别到媒体信息")?;
            let category = media.get("category").and_then(Value::as_str);
            Ok(category.filter(|name| !name.is_empty()).map(str::to_owned))
        })
    }
}
