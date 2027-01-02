//! 站点资源包的版本检查与离线下载（Python `app/adapters/system/resource.py` 的 `ResourceHelper`）。
//!
//! 清单 `package.v3.json` 与资源文件走 `GITHUB_PROXY` 前缀（有前缀时不走全局代理），目录 API 沿用全局代理；
//! 幂等读取对暂时性故障（连接、超时、断流、408/429/5xx）最多尝试三次，间隔一秒、两秒，错误文案与 Python 一致。

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};
use sha1::Sha1;
use sha2::{Digest, Sha256};

use crate::transport::{
    BoxFuture, FailureKind, FetchedResponse, ResourceRequest, ResourceTransport, TransportFailure,
};
use crate::version;

/// 资源包在 Python 程序目录里的目标目录（清单 `target` 必须等于它）。
pub const RESOURCE_TARGET: &str = "app/application/site";
/// 只重试这些 HTTP 状态（幂等读取的暂时性故障）。
const RETRYABLE_STATUSES: [u16; 6] = [408, 429, 500, 502, 503, 504];

/// 资源包请求失败或清单不合法（Python `RuntimeError` 的文案）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceError(pub String);

impl std::fmt::Display for ResourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ResourceError {}

fn fail<T>(message: impl Into<String>) -> Result<T, ResourceError> {
    Err(ResourceError(message.into()))
}

/// 是否 GitHub 自己的 HTTPS 地址。
fn is_github(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    url.scheme() == "https"
        && url.host_str().is_some_and(|host| {
            ["github.com", "githubusercontent.com"].iter().any(|name| {
                host.strip_suffix(name)
                    .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
            })
        })
}

/// Git 对象摘要：`blob 长度\0` 加文件内容的 SHA-1，与资源目录 API 给出的 `sha` 相同。
fn blob_digest(size: i64) -> Sha1 {
    let mut digest = Sha1::new();
    digest.update(format!("blob {size}\0").as_bytes());
    digest
}

/// 请求时读取的配置（`AUTO_UPDATE_RESOURCE`、`GITHUB_PROXY`、`PROXY`、`GITHUB_HEADERS`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceConfig {
    /// 是否检查站点资源更新
    pub auto_update: bool,
    /// GitHub 镜像前缀
    pub github_proxy: Option<String>,
    /// 全局代理地址
    pub proxy: Option<String>,
    /// GitHub 请求头（带令牌时含 `Authorization`）
    pub github_headers: Vec<(String, String)>,
    /// 资源版本标识（`RESOURCE_VERSION_FLAG`，目前 `v3`）
    pub version_flag: String,
}

impl ResourceConfig {
    /// 由部署配置取值。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        Self {
            auto_update: settings.auto_update_resource,
            github_proxy: settings.github_proxy.clone(),
            proxy: mp_http::proxy_from_settings(settings),
            github_headers: settings.github_headers(),
            version_flag: settings.resource_version_flag().to_owned(),
        }
    }

    /// 访问 `url` 要带的请求头：令牌只发给 GitHub 自己的地址，不发给镜像站。
    fn headers_for(&self, url: &str) -> Vec<(String, String)> {
        let trusted = is_github(url);
        self.github_headers
            .iter()
            .filter(|(name, _)| trusted || !name.eq_ignore_ascii_case("authorization"))
            .cloned()
            .collect()
    }

    fn github_prefix(&self) -> &str {
        self.github_proxy.as_deref().unwrap_or("").trim()
    }

    /// `ResourceHelper.proxies`：有非空镜像前缀时绕过全局代理。
    #[must_use]
    pub fn mirror_proxy(&self) -> Option<String> {
        if self.github_prefix().is_empty() {
            self.proxy.clone()
        } else {
            None
        }
    }

    /// `ResourceHelper._proxied(url)`：按 `UrlUtils.standardize_base_url` 规范镜像前缀后拼接。
    #[must_use]
    pub fn proxied(&self, url: &str) -> String {
        let prefix = self.github_prefix();
        if prefix.is_empty() {
            return url.to_owned();
        }
        let mut base = prefix.to_owned();
        if !base.ends_with('/') {
            base.push('/');
        }
        if !base.starts_with("http://") && !base.starts_with("https://") {
            base.insert_str(0, "http://");
        }
        base + url
    }

    /// 清单地址。
    #[must_use]
    pub fn manifest_url(&self) -> String {
        format!(
            "https://raw.githubusercontent.com/jxxghp/MoviePilot-Resources/main/package.{}.json",
            self.version_flag
        )
    }

    /// 资源目录 API 地址。
    #[must_use]
    pub fn files_api(&self) -> String {
        format!(
            "https://api.github.com/repos/jxxghp/MoviePilot-Resources/contents/resources.{}",
            self.version_flag
        )
    }
}

/// 辅助进程所在平台：资源文件名按它挑选（Python 版按自身解释器与系统）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourcePlatform {
    /// `CPython` ABI 标签：`cp314`，自由线程版为 `cp314t`
    pub python_tag: String,
    /// `platform.system().lower()`
    pub system: String,
    /// `platform.machine()`（原样，挑文件时归一）
    pub machine: String,
}

impl ResourcePlatform {
    /// 架构标签：`arm64`/`aarch64` → `aarch64`，`x86_64`/`amd64` → `x86_64`，其余小写原样。
    #[must_use]
    pub fn machine_tag(&self) -> String {
        let machine = self.machine.to_lowercase();
        match machine.as_str() {
            "arm64" | "aarch64" => "aarch64".into(),
            "x86_64" | "amd64" => "x86_64".into(),
            _ => machine,
        }
    }

    /// `ResourceHelper._get_needed_files`：当前平台需要的资源文件。
    #[must_use]
    pub fn needed_files(&self, version_flag: &str) -> Vec<String> {
        let ver = self.python_tag.replacen("cp", "", 1);
        let mut files = vec![format!("user.sites.{version_flag}.bin")];
        match self.system.as_str() {
            "linux" => files.push(format!(
                "sites.cpython-{ver}-{}-linux-gnu.so",
                self.machine_tag()
            )),
            "darwin" => files.push(format!("sites.cpython-{ver}-darwin.so")),
            "windows" => files.push(format!("sites.cp{ver}-win_amd64.pyd")),
            _ => {}
        }
        files
    }

    /// `SystemUtils.platform()`：清单 `platform` 字段的取值。
    #[must_use]
    pub fn host_platform(&self) -> &'static str {
        let machine = self.machine.to_lowercase();
        if self.system == "windows" {
            "Windows"
        } else if self.system == "darwin" {
            "MacOS"
        } else if machine == "aarch64" || machine == "arm64" {
            "Arm64"
        } else {
            "Linux"
        }
    }

    /// 向解释器询问平台（`python -I -c ...`）。
    ///
    /// # Errors
    ///
    /// 解释器无法运行或输出不合法时返回原因。
    pub async fn probe(python: &Path) -> Result<Self, String> {
        let script = "import platform,sys,sysconfig;v=sys.version_info;\
            t='t' if sysconfig.get_config_var('Py_GIL_DISABLED') else '';\
            print(f'cp{v.major}{v.minor}{t}');print(platform.system().lower());print(platform.machine())";
        let output = tokio::process::Command::new(python)
            .args(["-I", "-c", script])
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| format!("无法运行 {}：{e}", python.display()))?;
        if !output.status.success() {
            return Err(format!(
                "{} 退出码 {}",
                python.display(),
                output.status.code().unwrap_or(-1)
            ));
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let mut lines = text.lines();
        match (lines.next(), lines.next(), lines.next()) {
            (Some(tag), Some(system), Some(machine)) => Ok(Self {
                python_tag: tag.trim().into(),
                system: system.trim().into(),
                machine: machine.trim().into(),
            }),
            _ => Err(format!("{} 输出不完整", python.display())),
        }
    }
}

/// 重试之间的等待（测试注入记录用的实现）。
pub type Sleeper = Arc<dyn Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync>;

/// 真实等待。
#[must_use]
pub fn real_sleeper() -> Sleeper {
    Arc::new(|duration| Box::pin(tokio::time::sleep(duration)))
}

/// 下载进度回调：已写入字节的增量（失败重试前用负增量撤回）与文件总大小。
pub type Progress<'a> = &'a (dyn Fn(i64, i64) + Send + Sync);

static QUERY_CREDENTIAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)([?&](?:[a-z0-9]+[-_.])*(?:passkey|rsskey|authkey|auth_token|access_token|access_key|refresh_token|id_token|api_key|apikey|secret_key|secret|password|passwd|token|cookie|sign|signature|par|pwd|auth|uid|pid|key))(\s*=\s*)[^\s&#]*",
    )
    .expect("固定正则")
});
static SCHEME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)[a-z][a-z0-9+.\-]*://").expect("固定正则"));

/// Python `mask_url_credentials`：遮盖查询串凭据参数值与 userinfo 口令。
#[must_use]
pub fn mask_url_credentials(text: &str) -> String {
    let masked = QUERY_CREDENTIAL
        .replace_all(text, "${1}${2}<REDACTED>")
        .into_owned();
    // userinfo：scheme:// 之后、authority 内最后一个 @ 之前，第一个冒号后的口令换成占位符。
    let mut out = String::with_capacity(masked.len());
    let mut rest = masked.as_str();
    while let Some(found) = SCHEME.find(rest) {
        out.push_str(&rest[..found.end()]);
        let after = &rest[found.end()..];
        let authority_end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#'))
            .unwrap_or(after.len());
        let authority = &after[..authority_end];
        if let (Some(colon), Some(at)) = (authority.find(':'), authority.rfind('@'))
            && colon < at
            && !authority[..colon].contains('@')
        {
            out.push_str(&authority[..=colon]);
            out.push_str("<REDACTED>");
            out.push_str(&authority[at..]);
        } else {
            out.push_str(authority);
        }
        rest = &after[authority_end..];
    }
    out.push_str(rest);
    out
}

/// 单次请求失败：传输异常或非 200 状态（`HTTPError: HTTP <code>`）。
enum AttemptError {
    Transport(TransportFailure),
    Status(u16),
    /// 写盘等不重试的失败（直接作为结果文案）
    Fatal(ResourceError),
}

impl AttemptError {
    fn retryable(&self) -> bool {
        match self {
            Self::Transport(failure) => failure.kind != FailureKind::Other,
            Self::Status(status) => RETRYABLE_STATUSES.contains(status),
            Self::Fatal(_) => false,
        }
    }

    fn detail(&self) -> String {
        match self {
            Self::Transport(failure) => {
                format!(
                    "{}：{}",
                    failure.name,
                    mask_url_credentials(&failure.message)
                )
            }
            Self::Status(status) => format!("HTTPError：HTTP {status}"),
            Self::Fatal(error) => error.0.clone(),
        }
    }
}

/// Python `str(value or "")`（清单字段：文本、数字原样，假值为空）。
fn py_str(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null | Value::Bool(false)) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Number(n)) => {
            if n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(Value::Array(a)) if a.is_empty() => String::new(),
        Some(Value::Object(o)) if o.is_empty() => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Python `int(value or 0)`（目录 API 的 `size`）。
fn py_int(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| {
                n.as_f64()
                    .and_then(|f| format!("{:.0}", f.trunc()).parse().ok())
            })
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        Some(Value::Bool(true)) => 1,
        _ => 0,
    }
}

/// `Path(target) == Path("app/application/site")`：去掉空段与 `.` 段后逐段相等。
fn same_target(target: &str) -> bool {
    let parts: Vec<&str> = target
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    !target.starts_with('/') && parts == RESOURCE_TARGET.split('/').collect::<Vec<_>>()
}

/// 资源文件名必须是单段文件名。
fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

/// 站点资源包请求。
#[derive(Clone)]
pub struct ResourceFetcher {
    transport: Arc<dyn ResourceTransport>,
    sleeper: Sleeper,
}

impl std::fmt::Debug for ResourceFetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResourceFetcher").finish_non_exhaustive()
    }
}

impl ResourceFetcher {
    /// 构造。
    #[must_use]
    pub fn new(transport: Arc<dyn ResourceTransport>, sleeper: Sleeper) -> Self {
        Self { transport, sleeper }
    }

    async fn with_retry<'f, T>(
        &self,
        label: &str,
        mut action: impl FnMut() -> BoxFuture<'f, Result<T, AttemptError>>,
    ) -> Result<T, ResourceError> {
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            match action().await {
                Ok(value) => return Ok(value),
                Err(AttemptError::Fatal(error)) => return Err(error),
                Err(error) => {
                    let detail = error.detail();
                    if !error.retryable() || attempt >= 3 {
                        return fail(format!("{label}失败（{attempt} 次请求）：{detail}"));
                    }
                    tracing::warn!("{label}失败，准备第 {}/3 次请求：{detail}", attempt + 1);
                    (self.sleeper)(Duration::from_secs(1 << (attempt - 1))).await;
                }
            }
        }
    }

    async fn fetch(&self, request: ResourceRequest) -> Result<FetchedResponse, AttemptError> {
        let response = self
            .transport
            .get(request)
            .await
            .map_err(AttemptError::Transport)?;
        if response.status == 200 {
            Ok(response)
        } else {
            Err(AttemptError::Status(response.status))
        }
    }

    /// `get_update_info`：读取当前平台的资源更新元数据，不写运行目录。
    ///
    /// `versions` 为当前已加载的（认证, 索引）版本。没有更新或未开启自动更新时返回 `None`。
    ///
    /// # Errors
    ///
    /// 请求失败或清单不合法时返回与 Python 相同的文案。
    pub async fn get_update_info(
        &self,
        config: &ResourceConfig,
        platform: &ResourcePlatform,
        versions: (&str, &str),
    ) -> Result<Option<Value>, ResourceError> {
        if !config.auto_update {
            return Ok(None);
        }
        let request = ResourceRequest {
            headers: config.headers_for(&config.proxied(&config.manifest_url())),
            url: config.proxied(&config.manifest_url()),
            proxy: config.mirror_proxy(),
            timeout: Duration::from_secs(10),
        };
        let response = self
            .with_retry("读取站点资源清单", || {
                let request = request.clone();
                Box::pin(self.fetch(request))
            })
            .await?;
        let Ok(info) = serde_json::from_slice::<Value>(&response.body) else {
            return fail("资源包仓库数据解析失败");
        };
        let Value::Object(info) = info else {
            return fail("资源包仓库数据格式异常");
        };
        let empty = Map::new();
        let resources = info
            .get("resources")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let needed = platform.needed_files(&config.version_flag);
        let mut selected: Vec<Map<String, Value>> = Vec::new();
        let mut changed = (false, false);
        for name in &needed {
            let Some(Value::Object(resource)) = resources.get(name) else {
                return fail(format!("资源包清单缺少当前平台文件：{name}"));
            };
            let update_type = match resource.get("type").and_then(Value::as_str) {
                Some("sites" | "indexer") => "indexer",
                Some("auth") => "auth",
                _ => return fail(format!("资源包清单包含未知资源类型：{name}")),
            };
            let declared = py_str(resource.get("platform"));
            if !declared.is_empty() && declared != platform.host_platform() {
                return fail(format!("资源包平台不匹配：{name}"));
            }
            if !same_target(&py_str(resource.get("target"))) {
                return fail(format!("资源包目标目录不安全：{name}"));
            }
            let remote = py_str(resource.get("version")).trim().to_owned();
            if remote.is_empty() {
                return fail(format!("资源包清单缺少版本号：{name}"));
            }
            let local = if update_type == "auth" {
                versions.0
            } else {
                versions.1
            };
            let local = if local.is_empty() { "0" } else { local };
            if version::newer(&remote, local) {
                if update_type == "auth" {
                    changed.0 = true;
                } else {
                    changed.1 = true;
                }
            }
            let Value::Object(item) = json!({
                "name": name, "type": update_type, "version": remote, "target": RESOURCE_TARGET,
            }) else {
                unreachable!()
            };
            selected.push(item);
        }
        if !changed.0 && !changed.1 {
            tracing::info!("所有站点资源已最新，无需更新");
            return Ok(None);
        }
        let version_of = |name: &str| {
            selected
                .iter()
                .find(|item| item["name"] == name)
                .map_or(Value::Null, |item| item["version"].clone())
        };
        tracing::info!(
            "发现站点资源更新：认证={}，索引={}",
            version_of(needed.last().map_or("", String::as_str)),
            version_of(&needed[0])
        );
        let target_of = |kind: &str| {
            selected
                .iter()
                .find(|item| item["type"] == kind)
                .map_or(Value::Null, |item| item["version"].clone())
        };
        Ok(Some(json!({
            "package_version": py_str(info.get("version")),
            "auth_version": if changed.0 { target_of("auth") } else { Value::Null },
            "indexer_version": if changed.1 { target_of("indexer") } else { Value::Null },
            "files": selected,
        })))
    }

    /// `get_download_files`：补齐下载地址与大小；目录 API 沿用全局代理。
    ///
    /// # Errors
    ///
    /// 请求失败或缺少下载地址时返回与 Python 相同的文案。
    pub async fn get_download_files(
        &self,
        config: &ResourceConfig,
        info: &Value,
    ) -> Result<Vec<Value>, ResourceError> {
        let request = ResourceRequest {
            headers: config.headers_for(&config.files_api()),
            url: config.files_api(),
            proxy: config.proxy.clone(),
            timeout: Duration::from_secs(30),
        };
        let response = self
            .with_retry("读取站点资源目录", || {
                let request = request.clone();
                Box::pin(self.fetch(request))
            })
            .await?;
        let Ok(remote) = serde_json::from_slice::<Value>(&response.body) else {
            return fail("资源仓库目录数据解析失败");
        };
        let mut by_name: Map<String, Value> = Map::new();
        if let Value::Array(items) = remote {
            for item in items {
                if let Value::Object(map) = &item {
                    let name = py_str(map.get("name"));
                    if !name.is_empty() {
                        by_name.insert(name, item);
                    }
                }
            }
        }
        let mut out = Vec::new();
        for resource in info
            .get("files")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let name = py_str(resource.get("name"));
            let remote = by_name.get(&name).and_then(Value::as_object);
            let url = py_str(remote.and_then(|r| r.get("download_url")));
            if url.is_empty() {
                return fail(format!("资源仓库缺少下载地址：{name}"));
            }
            // 目录来自校验过证书的 GitHub 接口，用它给出的摘要核对从镜像站下载的文件。
            let sha = py_str(remote.and_then(|r| r.get("sha")));
            if sha.is_empty() && !config.github_prefix().is_empty() {
                return fail(format!("资源仓库缺少校验值，不从镜像站下载：{name}"));
            }
            let mut item = resource.as_object().cloned().unwrap_or_default();
            if !sha.is_empty() {
                item.insert("sha".into(), Value::String(sha));
            }
            item.insert("download_url".into(), Value::String(url));
            item.insert(
                "size".into(),
                Value::from(py_int(remote.and_then(|r| r.get("size")))),
            );
            out.push(Value::Object(item));
        }
        Ok(out)
    }

    /// `download_files`：下载到暂存目录，返回带 SHA256 的安装清单。
    ///
    /// # Errors
    ///
    /// 文件名不安全、下载失败或写盘失败时返回原因。
    pub async fn download_files(
        &self,
        config: &ResourceConfig,
        files: &[Value],
        destination_dir: &Path,
        progress: Progress<'_>,
    ) -> Result<Vec<Value>, ResourceError> {
        std::fs::create_dir_all(destination_dir)
            .map_err(|e| ResourceError(format!("无法创建下载目录：{e}")))?;
        let mut prepared = Vec::new();
        for resource in files {
            let name = py_str(resource.get("name"));
            if !safe_name(&name) {
                return fail(format!("资源文件名不安全：{name}"));
            }
            let destination = destination_dir.join(&name);
            let checksum = self
                .download_resource(config, resource, &destination, progress)
                .await?;
            prepared.push(json!({
                "name": name,
                "type": resource.get("type").cloned().unwrap_or(Value::Null),
                "version": resource.get("version").cloned().unwrap_or(Value::Null),
                "path": destination.to_string_lossy(),
                "sha256": checksum,
                "target": resource.get("target").cloned().unwrap_or(Value::Null),
            }));
        }
        Ok(prepared)
    }

    async fn download_resource(
        &self,
        config: &ResourceConfig,
        resource: &Value,
        destination: &Path,
        progress: Progress<'_>,
    ) -> Result<String, ResourceError> {
        let mut temporary = destination.as_os_str().to_owned();
        temporary.push(".part");
        let temporary = PathBuf::from(temporary);
        let total = py_int(resource.get("size"));
        let sha = py_str(resource.get("sha"));
        let url = config.proxied(&py_str(resource.get("download_url")));
        let request = ResourceRequest {
            headers: config.headers_for(&url),
            url,
            proxy: config.mirror_proxy(),
            timeout: Duration::from_mins(3),
        };
        let label = format!(
            "下载资源文件 {}",
            destination
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        );
        let result = self
            .with_retry(&label, || {
                let request = request.clone();
                let temporary = temporary.clone();
                let expected = (total, sha.as_str());
                Box::pin(async move {
                    let mut current = 0i64;
                    let outcome = self
                        .download_once(
                            request,
                            &temporary,
                            destination,
                            expected,
                            progress,
                            &mut current,
                        )
                        .await;
                    if outcome.is_err() && current != 0 {
                        progress(-current, total);
                    }
                    let _ = std::fs::remove_file(&temporary);
                    outcome
                })
            })
            .await;
        let _ = std::fs::remove_file(&temporary);
        result
    }

    async fn download_once(
        &self,
        request: ResourceRequest,
        temporary: &Path,
        destination: &Path,
        (total, sha): (i64, &str),
        progress: Progress<'_>,
        current: &mut i64,
    ) -> Result<String, AttemptError> {
        use std::io::Write;

        let mut stream = self
            .transport
            .stream(request)
            .await
            .map_err(AttemptError::Transport)?;
        if stream.status() != 200 {
            return Err(AttemptError::Status(stream.status()));
        }
        let mut output = std::fs::File::create(temporary)
            .map_err(|e| AttemptError::Fatal(ResourceError(format!("无法写入资源文件：{e}"))))?;
        let mut digest = Sha256::new();
        let mut blob = blob_digest(total);
        while let Some(chunk) = stream.next_chunk().await.map_err(AttemptError::Transport)? {
            if chunk.is_empty() {
                continue;
            }
            output.write_all(&chunk).map_err(|e| {
                AttemptError::Fatal(ResourceError(format!("无法写入资源文件：{e}")))
            })?;
            digest.update(&chunk);
            blob.update(&chunk);
            let size = i64::try_from(chunk.len()).unwrap_or(i64::MAX);
            *current += size;
            progress(size, total);
        }
        drop(output);
        if total > 0 && *current != total {
            return Err(AttemptError::Transport(TransportFailure::stream(format!(
                "资源文件长度不符：预期 {total} 字节，收到 {current} 字节"
            ))));
        }
        if !sha.is_empty() && !hex::encode(blob.finalize()).eq_ignore_ascii_case(sha) {
            let message = "资源文件与仓库里的校验值不符，可能在途中被改动";
            return Err(AttemptError::Transport(TransportFailure::stream(message)));
        }
        std::fs::rename(temporary, destination)
            .map_err(|e| AttemptError::Fatal(ResourceError(format!("无法写入资源文件：{e}"))))?;
        Ok(hex::encode(digest.finalize()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_comparison_follows_pathlib() {
        assert!(same_target("app/application/site"));
        assert!(same_target("./app/application/site/"));
        assert!(same_target("app//application/./site"));
        assert!(!same_target("app/../app/application/site"));
        assert!(!same_target("/app/application/site"));
        assert!(!same_target(""));
    }

    #[test]
    fn tokens_only_go_to_github() {
        let config = ResourceConfig {
            github_headers: vec![
                ("Authorization".into(), "Bearer FAKE".into()),
                ("User-Agent".into(), "MP".into()),
            ],
            ..ResourceConfig::default()
        };
        let count = |url: &str| config.headers_for(url).len();
        assert_eq!(count("https://api.github.com/repos/x"), 2);
        assert_eq!(count("https://raw.githubusercontent.com/x"), 2);
        for url in [
            "http://raw.githubusercontent.com/x",
            "https://mirror.test/https://raw.githubusercontent.com/x",
            "https://notgithub.com/x",
            "https://github.com.evil.test/x",
            "写错的地址",
        ] {
            assert_eq!(count(url), 1, "{url}");
        }
    }

    #[test]
    fn blob_digest_matches_git() {
        // printf 'hello\n' | git hash-object --stdin
        let mut digest = blob_digest(6);
        digest.update(b"hello\n");
        let digest = hex::encode(digest.finalize());
        assert_eq!(digest, "ce013625030ba8dba906f756967f9e9ca394464a");
    }

    #[test]
    fn masks_url_credentials() {
        assert_eq!(
            mask_url_credentials("https://u:p@h.test/x?passkey=abc&page=2"),
            "https://u:<REDACTED>@h.test/x?passkey=<REDACTED>&page=2"
        );
        assert_eq!(
            mask_url_credentials("https://h.test:8080/a"),
            "https://h.test:8080/a"
        );
    }
}
