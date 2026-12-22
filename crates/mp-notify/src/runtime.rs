//! 运行时依赖注入：时钟、等待、随机源、代理与 User-Agent。
//!
//! Python 版直接调用 `time.sleep`、`datetime.now()`、`random`、`os.urandom`、`uuid.uuid4`
//! 与全局 `settings`；这里把它们收拢到 [`Hooks`] 与 [`NotifyEnv`]，生产环境用
//! [`SystemHooks`]，契约测试注入可预测的实现。

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha1::{Digest, Sha1};

/// 装箱的 `Send` future。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 等待的用途，测试据此区分重试退避与限流冷却。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SleepKind {
    /// `retry` 装饰器的退避等待（`time.sleep(mdelay)`）
    Retry,
    /// Telegram 429 冷却等待
    Cooldown,
}

impl SleepKind {
    /// 契约中的名称。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Retry => "retry",
            Self::Cooldown => "cooldown",
        }
    }
}

/// 时钟、等待与随机源。
pub trait Hooks: Send + Sync {
    /// 等待指定秒数（Python `time.sleep`）。
    fn sleep(&self, kind: SleepKind, seconds: f64) -> BoxFuture<'_, ()>;
    /// 当前 Unix 时间（秒，`time.time()`；企业微信令牌过期判断也用它代替 `datetime.now()`）。
    fn now(&self) -> f64;
    /// 单调时钟（秒，`time.monotonic()`）。
    fn monotonic(&self) -> f64;
    /// 企业微信加密明文前缀：16 位数字（`Prpcrypt.get_random_str`）。
    fn random_prefix(&self) -> String;
    /// `uuid.uuid4()` 的字符串形式。
    fn uuid4(&self) -> String;
    /// `os.urandom(size)`。
    fn urandom(&self, size: usize) -> Vec<u8>;
    /// `random.getrandbits(32)`。
    fn getrandbits32(&self) -> u32;
}

/// 生产实现：系统时钟、tokio 等待、操作系统随机源（Python `os.urandom`/`random`）。
///
/// `ClawBot` 附件 AES 密钥与企业微信明文前缀都取自操作系统随机源；随机源不可用时（极少见）
/// 退回时间与计数器的 SHA-1 派生值。
#[derive(Debug)]
pub struct SystemHooks {
    start: Instant,
    counter: AtomicU64,
}

impl Default for SystemHooks {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            counter: AtomicU64::new(0),
        }
    }
}

impl SystemHooks {
    fn entropy(&self, size: usize) -> Vec<u8> {
        let mut buf = vec![0u8; size];
        if getrandom::fill(&mut buf).is_ok() {
            return buf;
        }
        let mut out = Vec::with_capacity(size);
        while out.len() < size {
            let counter = self.counter.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let mut hasher = Sha1::new();
            hasher.update(nanos.to_le_bytes());
            hasher.update(counter.to_le_bytes());
            hasher.update(format!("{:?}", std::thread::current().id()).as_bytes());
            hasher.update(self.start.elapsed().as_nanos().to_le_bytes());
            out.extend_from_slice(&hasher.finalize());
        }
        out.truncate(size);
        out
    }
}

impl Hooks for SystemHooks {
    fn sleep(&self, _kind: SleepKind, seconds: f64) -> BoxFuture<'_, ()> {
        let duration = Duration::try_from_secs_f64(seconds.max(0.0)).unwrap_or(Duration::ZERO);
        Box::pin(tokio::time::sleep(duration))
    }

    fn now(&self) -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64())
    }

    fn monotonic(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    fn random_prefix(&self) -> String {
        self.entropy(16)
            .iter()
            .map(|b| char::from(b'0' + b % 10))
            .collect()
    }

    fn uuid4(&self) -> String {
        let mut bytes = self.entropy(16);
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let hex = crate::py::hex_lower(&bytes);
        format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        )
    }

    fn urandom(&self, size: usize) -> Vec<u8> {
        self.entropy(size)
    }

    fn getrandbits32(&self) -> u32 {
        let bytes = self.entropy(4);
        u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }
}

/// 图片地址映射（Python `build_wechat_image_url`：豆瓣图片在配置了 `APP_DOMAIN` 时改走本站代理）。
pub type ImageUrlMapper = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// 通知渠道共享的运行环境（Python 全局 `settings` 中渠道用到的部分）。
#[derive(Clone)]
pub struct NotifyEnv {
    /// 时钟、等待与随机源
    pub hooks: Arc<dyn Hooks>,
    /// 系统代理（`settings.PROXY` 经 `convert_proxies` 后的单个地址）
    pub proxy: Option<String>,
    /// 系统 User-Agent（`settings.USER_AGENT`）
    pub user_agent: String,
    /// 未显式设置代理时是否读取 `HTTP(S)_PROXY` 环境变量（requests 默认读取）
    pub trust_env: bool,
    /// 企业微信图文消息图片地址映射，默认原样返回
    pub image_url_mapper: ImageUrlMapper,
    /// 远程图片的下载端口；为空时按消息里的地址直接连接，与 Python 相同，不检查地址。
    ///
    /// 图片地址来自媒体元数据与用户模板，正式服务必须注入会检查地址的实现。
    pub images: Option<Arc<dyn crate::image::ImageFetcher>>,
    /// 对外访问地址（`settings.APP_DOMAIN`，用于把 `/` 开头的相对图片地址补全）
    pub app_domain: Option<String>,
}

impl fmt::Debug for NotifyEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NotifyEnv")
            .field("proxy", &self.proxy)
            .field("user_agent", &self.user_agent)
            .field("trust_env", &self.trust_env)
            .field("images", &self.images.is_some())
            .field("app_domain", &self.app_domain)
            .finish_non_exhaustive()
    }
}

impl Default for NotifyEnv {
    fn default() -> Self {
        Self {
            hooks: Arc::new(SystemHooks::default()),
            proxy: None,
            user_agent: String::new(),
            trust_env: true,
            image_url_mapper: Arc::new(str::to_owned),
            images: None,
            app_domain: None,
        }
    }
}

impl NotifyEnv {
    /// 映射企业微信图文图片地址。
    #[must_use]
    pub fn map_image_url(&self, url: &str) -> String {
        (self.image_url_mapper)(url)
    }
}

/// `@retry(ExceptionToCheck, logger=logger)` 的退避状态：共 3 次尝试，等待 3、6 秒。
#[derive(Debug)]
pub(crate) struct Retry {
    remaining: u32,
    delay: u64,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            remaining: 3,
            delay: 3,
        }
    }
}

impl Retry {
    /// 本次失败后是否还能重试；能则记录 `"{e}, {delay} 秒后重试 ..."` 警告并等待。
    pub(crate) async fn again(&mut self, hooks: &dyn Hooks, error: &str) -> bool {
        if self.remaining <= 1 {
            return false;
        }
        tracing::warn!(target: "mp_notify", "{error}, {} 秒后重试 ...", self.delay);
        #[allow(clippy::cast_precision_loss)]
        hooks.sleep(SleepKind::Retry, self.delay as f64).await;
        self.remaining -= 1;
        self.delay *= 2;
        true
    }
}

/// 生成 multipart 边界（urllib3：32 位十六进制）。不占用 [`Hooks::urandom`]，以免改变
/// `ClawBot` 文件键等可观察随机序列。
pub(crate) fn multipart_boundary() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut hasher = Sha1::new();
    hasher.update(nanos.to_le_bytes());
    hasher.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    crate::py::hex_lower(&hasher.finalize()[..16])
}
