//! 二级分类运行时在接口层的装配（Python `HostRuntime.classification` 与
//! `classification_execution`）。
//!
//! 正式服务在启动时用 [`ClassificationRuntime::compose`] 组合并注入（识别链的分类收口与这里共用
//! 同一个执行服务）；未注入时首次使用按当前配置组合（不带跨来源补充）。

use std::sync::Arc;

use mp_classify::analysis::MediaLookup;
use mp_classify::enrichment::BoxFuture;
use mp_classify::execution::ClassificationExecution;
use mp_classify::runtime::{ClassificationRuntime, system_clock};
use mp_meta::MediaType;
use mp_recognize::MediaInfo;

use crate::recognize::MediaRecognizer;

/// 分类运行时与执行服务。
#[derive(Debug)]
pub struct Classification {
    /// 策略运行时。
    pub runtime: Arc<ClassificationRuntime>,
    /// 执行服务（构造事实、补充与求值）。
    pub execution: ClassificationExecution,
}

impl Classification {
    /// 组合。
    #[must_use]
    pub fn new(runtime: Arc<ClassificationRuntime>, execution: ClassificationExecution) -> Self {
        Self { runtime, execution }
    }

    /// 按配置目录组合运行时，执行服务不带跨来源补充。
    pub async fn compose(
        pool: sqlx::PgPool,
        config_dir: &std::path::Path,
    ) -> Result<Self, mp_classify::runtime::RuntimeError> {
        let runtime =
            Arc::new(ClassificationRuntime::compose(pool, config_dir, system_clock()).await?);
        let execution = ClassificationExecution::new(runtime.clone(), None);
        Ok(Self::new(runtime, execution))
    }
}

/// 影响分析按来源与编号重新识别历史媒体（Python `MediaChain().async_recognize_media`）。
#[derive(Debug, Clone)]
pub struct RecognizerLookup(pub Arc<dyn MediaRecognizer>);

impl MediaLookup for RecognizerLookup {
    fn recognize<'a>(
        &'a self,
        media_source: &'a str,
        media_id: &'a str,
        media_type: MediaType,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        self.0.recognize_by_id(media_source, media_id, media_type)
    }
}
