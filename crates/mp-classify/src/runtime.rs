//! 分类策略运行时：启动组合、进程内快照、发布、历史与回滚（Python
//! `app/application/classification/configuration.py`、`runtime.py` 与
//! `app/startup/composition/classification.py`）。
//!
//! 与 Python 版相同，活动策略与有界历史在进程内保存一份快照，发布时先核对快照 revision、按发布规则
//! 校验（含目录稳定引用），再在数据库事务内比较并替换（见 [`crate::store`]）；数据库写入失败时从库里
//! 重新加载快照。发布串行执行（Python 用线程锁）。

use std::path::Path;
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard};

use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::execution::PolicySource;
use crate::legacy;
use crate::model::{FieldDefinition, Issue, Policy, PolicyState, ValidationResult};
use crate::reference::validate_directory_references;
use crate::schema::format_timestamp;
use crate::store::{self, CORRUPT_MESSAGE, POLICY_KEY, StoreError};
use crate::validation;
use crate::vocabulary::{
    self, MAX_CATEGORY_DEPTH, MAX_CATEGORY_PATH_LENGTH, MAX_CATEGORY_SEGMENT_LENGTH,
    MAX_CONDITION_DEPTH, MAX_CONDITIONS_PER_RULE, MAX_RULES, MAX_TOTAL_CONDITIONS,
};

/// 有界历史的最大条数（`CLASSIFICATION_POLICY_HISTORY_LIMIT`）。
pub const HISTORY_LIMIT: usize = 10;
/// 未初始化时的提示。
pub const NOT_INITIALIZED: &str = "分类策略尚未初始化";

/// 发布时间与影响分析采样时间的时钟。
pub type Clock = Arc<dyn Fn() -> jiff::Timestamp + Send + Sync>;

/// 运行时错误。
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    /// 尚未加载或初始化活动策略（`ClassificationPolicyNotInitializedError`）。
    #[error("{NOT_INITIALIZED}")]
    NotInitialized,
    /// revision 冲突（`ClassificationPolicyConflictError`）。
    #[error("分类策略 revision 冲突：期望 {expected}，当前 {current}")]
    Conflict {
        /// 调用方期望的 revision。
        expected: i64,
        /// 当前 revision。
        current: i64,
    },
    /// 策略存在阻止发布的错误（`ClassificationPolicyValidationError`）。
    #[error("分类策略校验失败")]
    Validation(ValidationResult),
    /// 已存状态包结构无效（`ClassificationPolicyStateCorruptError`）。
    #[error("{CORRUPT_MESSAGE}")]
    Corrupt,
    /// 回滚目标不在有界历史中（`ClassificationPolicyRevisionNotFoundError`）。
    #[error("分类策略历史 revision {0} 不存在")]
    RevisionNotFound(i64),
    /// 数据库错误。
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

impl From<StoreError> for RuntimeError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Corrupt => Self::Corrupt,
            StoreError::Conflict { expected, current } => Self::Conflict { expected, current },
            StoreError::Reference(result) => Self::Validation(result),
            StoreError::Database(error) => Self::Database(error),
        }
    }
}

#[derive(Debug)]
struct Inner {
    state: Option<PolicyState>,
    extra_fields: Vec<FieldDefinition>,
    diagnostics: Vec<Issue>,
    legacy_config: Value,
}

/// 分类策略运行时（`ClassificationRuntime` 与 `ClassificationPolicyConfigurationService`）。
pub struct ClassificationRuntime {
    pool: PgPool,
    clock: Clock,
    inner: RwLock<Inner>,
    publish_lock: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for ClassificationRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClassificationRuntime")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

/// 系统时钟。
#[must_use]
pub fn system_clock() -> Clock {
    Arc::new(jiff::Timestamp::now)
}

fn extension_only(fields: Vec<FieldDefinition>) -> Vec<FieldDefinition> {
    fields
        .into_iter()
        .filter(|field| field.id.starts_with("extensions."))
        .collect()
}

fn corrupt_issue(message: &str) -> Issue {
    Issue::new(
        "error",
        "classification_policy_corrupt",
        message,
        vec![json!(POLICY_KEY)],
    )
}

impl ClassificationRuntime {
    /// 未初始化的运行时（旧配置快照为空配置）。
    #[must_use]
    pub fn new(pool: PgPool, clock: Clock) -> Self {
        Self {
            pool,
            clock,
            inner: RwLock::new(Inner {
                state: None,
                extra_fields: Vec::new(),
                diagnostics: Vec::new(),
                legacy_config: legacy::empty_config(),
            }),
            publish_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// `compose_classification`：已有策略配置时加载（结构无效时保持不可用并给出诊断，不覆盖库里的值）；
    /// 没有时读取一次配置目录下的旧版 `category.yaml` 迁移，文件不存在则发布内置默认策略
    /// revision 1。
    pub async fn compose(
        pool: PgPool,
        config_dir: &Path,
        clock: Clock,
    ) -> Result<Self, RuntimeError> {
        let runtime = Self::new(pool, clock);
        if let Some(value) = store::raw_policy(&runtime.pool).await? {
            let parsed = if value.is_null() {
                None
            } else {
                PolicyState::parse(&legacy::discard_removed_source_fallbacks(&value)).ok()
            };
            let mut inner = runtime.write();
            match parsed {
                Some(state) => {
                    inner.extra_fields = extension_only(vocabulary::merge_field_definitions(
                        &legacy::extension_fields_from_policy(&state.active),
                    ));
                    inner.state = Some(state);
                }
                None => {
                    inner.diagnostics = vec![corrupt_issue(
                        "MediaClassificationPolicy 配置结构无效，已停止自动分类并保留数据库原值",
                    )];
                }
            }
            drop(inner);
            return Ok(runtime);
        }
        let legacy_path = config_dir.join("category.yaml");
        if !legacy_path.exists() {
            runtime
                .initialize(Some(vocabulary::default_policy()))
                .await?;
            tracing::info!("未发现 category.yaml，已初始化内置默认分类策略 revision 1");
            return Ok(runtime);
        }
        let loaded = std::fs::read(&legacy_path)
            .map_err(|error| error.to_string())
            .and_then(|bytes| {
                legacy::load_legacy_yaml(&String::from_utf8_lossy(&bytes)).map_err(|error| error.0)
            })
            .and_then(|raw| {
                let migration = legacy::migrate(&raw).map_err(|error| error.0)?;
                Ok((raw, migration))
            });
        let (raw, migration) = match loaded {
            Ok(loaded) => loaded,
            Err(error) => {
                tracing::error!("旧分类策略自动迁移失败：{error}");
                runtime.write().diagnostics = vec![Issue::new(
                    "error",
                    "legacy_category_yaml_invalid",
                    format!("旧分类配置读取失败：{error}"),
                    vec![json!(legacy_path.display().to_string())],
                )];
                return Ok(runtime);
            }
        };
        let snapshot = legacy::config_snapshot(&raw);
        {
            let mut inner = runtime.write();
            inner.legacy_config = snapshot;
            inner.diagnostics.clone_from(&migration.issues);
        }
        if !migration.valid() {
            tracing::error!("旧分类策略无法无损迁移，继续保留 legacy 只读兼容行为");
            return Ok(runtime);
        }
        runtime.register_extra_fields(&migration.extra_fields);
        match runtime.initialize(Some(migration.policy.clone())).await {
            Ok(_) => {}
            Err(RuntimeError::Validation(result)) => {
                tracing::error!("旧分类策略未通过发布校验，继续保留 legacy 只读兼容行为");
                runtime.write().diagnostics.extend(result.issues);
                return Ok(runtime);
            }
            Err(error) => return Err(error),
        }
        for issue in &migration.issues {
            if issue.severity == "warning" {
                tracing::warn!("旧分类策略迁移提示 [{}]：{}", issue.code, issue.message);
            }
        }
        tracing::info!("已将 category.yaml 无损迁移为 MediaClassificationPolicy revision 1");
        Ok(runtime)
    }

    fn read(&self) -> RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// 数据库连接池。
    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// 当前时间。
    #[must_use]
    pub fn now(&self) -> jiff::Timestamp {
        (self.clock)()
    }

    /// 活动策略；未初始化时为 [`RuntimeError::NotInitialized`]（`require_policy`）。
    pub fn active(&self) -> Result<Policy, RuntimeError> {
        self.read()
            .state
            .as_ref()
            .map(|state| state.active.clone())
            .ok_or(RuntimeError::NotInitialized)
    }

    /// 有界历史（从新到旧）。
    pub fn history(&self) -> Result<Vec<Policy>, RuntimeError> {
        self.read()
            .state
            .as_ref()
            .map(|state| state.history.clone())
            .ok_or(RuntimeError::NotInitialized)
    }

    /// 当前迁移或发布诊断。
    #[must_use]
    pub fn diagnostics(&self) -> Vec<Issue> {
        self.read().diagnostics.clone()
    }

    /// 策略不可用时的说明：诊断文案以 `；` 连接，没有诊断时为“分类策略尚未初始化”。
    #[must_use]
    pub fn unavailable_message(&self) -> String {
        let messages: Vec<String> = self
            .read()
            .diagnostics
            .iter()
            .map(|issue| issue.message.clone())
            .collect();
        if messages.is_empty() {
            NOT_INITIALIZED.to_owned()
        } else {
            messages.join("；")
        }
    }

    /// 当前扩展字段定义（只含 `extensions.*`）。
    #[must_use]
    pub fn extra_fields(&self) -> Vec<FieldDefinition> {
        self.read().extra_fields.clone()
    }

    /// `register_extra_fields`：合并动态来源字段目录。
    pub fn register_extra_fields(&self, fields: &[FieldDefinition]) {
        let mut inner = self.write();
        let mut combined = inner.extra_fields.clone();
        combined.extend_from_slice(fields);
        inner.extra_fields = extension_only(vocabulary::merge_field_definitions(&combined));
    }

    /// `legacy_config`：活动策略的旧格式投影；策略不可用时为启动时的旧配置快照。
    #[must_use]
    pub fn legacy_config(&self) -> Value {
        let inner = self.read();
        match &inner.state {
            Some(state) => legacy::project(&state.active).config,
            None => inner.legacy_config.clone(),
        }
    }

    /// `media_categories`：按策略顺序列出电影、电视剧的启用分类名称（去重）。
    #[must_use]
    pub fn media_categories(&self) -> Value {
        let mut movie: Vec<String> = Vec::new();
        let mut tv: Vec<String> = Vec::new();
        if let Some(policy) = self.active_policy() {
            for category in policy.categories.iter().filter(|c| c.enabled) {
                let target = if category.media_type == "电影" {
                    &mut movie
                } else {
                    &mut tv
                };
                if !target.contains(&category.name) {
                    target.push(category.name.clone());
                }
            }
        } else {
            let config = self.legacy_config();
            let keys = |key: &str| -> Vec<String> {
                config[key]
                    .as_object()
                    .map(|map| map.keys().cloned().collect())
                    .unwrap_or_default()
            };
            movie = keys("movie");
            tv = keys("tv");
        }
        json!({"电影": movie, "电视剧": tv})
    }

    /// `ClassificationAnalysisService.fields`：可选字段、退役字段与结构限制。
    #[must_use]
    pub fn field_catalog(&self) -> Value {
        let merged = vocabulary::merge_field_definitions(&self.extra_fields());
        let (fields, retired): (Vec<_>, Vec<_>) =
            merged.into_iter().partition(|field| field.selectable);
        let mut limits = Map::new();
        for (key, value) in [
            ("max_category_depth", MAX_CATEGORY_DEPTH),
            ("max_category_segment_length", MAX_CATEGORY_SEGMENT_LENGTH),
            ("max_category_path_length", MAX_CATEGORY_PATH_LENGTH),
            ("max_condition_depth", MAX_CONDITION_DEPTH),
            ("max_conditions_per_rule", MAX_CONDITIONS_PER_RULE),
            ("max_rules", MAX_RULES),
            ("max_total_conditions", MAX_TOTAL_CONDITIONS),
        ] {
            limits.insert(key.to_owned(), json!(value));
        }
        json!({
            "fields": crate::model::to_value(&fields),
            "retired_fields": crate::model::to_value(&retired),
            "limits": limits,
        })
    }

    /// `validate`：发布时相同的结构、语义与目录稳定引用校验，不修改状态。
    pub async fn validate(&self, draft: &Policy) -> Result<ValidationResult, sqlx::Error> {
        let mut issues = validation::validate(draft, &self.extra_fields()).issues;
        let directories = store::directories(&self.pool).await?;
        issues.extend(validate_directory_references(draft, &directories).issues);
        Ok(ValidationResult::from_issues(issues))
    }

    /// `initialize`：库里已有状态包时加载（不发布草稿）；没有时以草稿（缺省为内置默认策略）发布
    /// revision 1。
    pub async fn initialize(&self, draft: Option<Policy>) -> Result<Policy, RuntimeError> {
        let _guard = self.publish_lock.lock().await;
        if let Some(stored) = store::load(&self.pool).await? {
            let active = stored.active.clone();
            self.write().state = Some(stored);
            return Ok(active);
        }
        let draft = draft.unwrap_or_else(vocabulary::default_policy);
        self.publish_locked(&draft, 0, None).await
    }

    /// `publish`：校验草稿并以 CAS 发布下一个 revision。
    pub async fn publish(
        &self,
        draft: &Policy,
        expected_revision: i64,
    ) -> Result<Policy, RuntimeError> {
        let _guard = self.publish_lock.lock().await;
        let current = self
            .read()
            .state
            .clone()
            .ok_or(RuntimeError::NotInitialized)?;
        self.publish_locked(draft, expected_revision, Some(&current))
            .await
    }

    /// `ClassificationRuntime.publish_policy`：策略不可用（迁移失败）时只允许以 revision 0 初始化
    /// 恢复；成功后清空诊断。
    pub async fn publish_policy(
        &self,
        draft: &Policy,
        expected_revision: i64,
    ) -> Result<Policy, RuntimeError> {
        let published = if self.active_policy().is_none() {
            if expected_revision != 0 {
                return Err(RuntimeError::Conflict {
                    expected: expected_revision,
                    current: 0,
                });
            }
            self.initialize(Some(draft.clone())).await?
        } else {
            self.publish(draft, expected_revision).await?
        };
        self.write().diagnostics.clear();
        Ok(published)
    }

    /// `rollback`：把有界历史中的内容发布为新的 revision。
    pub async fn rollback(
        &self,
        target_revision: i64,
        expected_revision: i64,
    ) -> Result<Policy, RuntimeError> {
        let _guard = self.publish_lock.lock().await;
        let current = self
            .read()
            .state
            .clone()
            .ok_or(RuntimeError::NotInitialized)?;
        let target = current
            .history
            .iter()
            .find(|policy| policy.revision == target_revision)
            .cloned()
            .ok_or(RuntimeError::RevisionNotFound(target_revision))?;
        self.publish_locked(&target, expected_revision, Some(&current))
            .await
    }

    /// `_publish_locked`：调用方已持有发布锁。
    async fn publish_locked(
        &self,
        draft: &Policy,
        expected_revision: i64,
        current: Option<&PolicyState>,
    ) -> Result<Policy, RuntimeError> {
        let current_revision = current.map_or(0, |state| state.active.revision);
        if expected_revision != current_revision {
            return Err(RuntimeError::Conflict {
                expected: expected_revision,
                current: current_revision,
            });
        }
        let mut candidate = draft.clone();
        candidate.revision = current_revision + 1;
        candidate.updated_at = Some(format_timestamp(self.now()));
        let validation = self.validate(&candidate).await?;
        if !validation.valid {
            return Err(RuntimeError::Validation(validation));
        }
        let history: Vec<Policy> = current
            .map(|state| {
                std::iter::once(state.active.clone())
                    .chain(state.history.iter().cloned())
                    .take(HISTORY_LIMIT)
                    .collect()
            })
            .unwrap_or_default();
        let desired = PolicyState {
            active: candidate,
            history,
        };
        match store::compare_and_set(&self.pool, expected_revision, &desired).await {
            Ok(()) => {}
            Err(StoreError::Reference(result)) => return Err(RuntimeError::Validation(result)),
            Err(error) => {
                if let Some(stored) = store::load(&self.pool).await? {
                    self.write().state = Some(stored);
                }
                return Err(error.into());
            }
        }
        let active = desired.active.clone();
        self.write().state = Some(desired);
        Ok(active)
    }
}

impl PolicySource for ClassificationRuntime {
    fn active_policy(&self) -> Option<Policy> {
        self.read().state.as_ref().map(|state| state.active.clone())
    }

    fn legacy_config(&self) -> Value {
        Self::legacy_config(self)
    }
}
