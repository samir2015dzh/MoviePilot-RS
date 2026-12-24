//! 由字段推导的属性：运行目录、代理、数据库连接串、GitHub 请求头等。

use std::path::PathBuf;

use crate::error::ConfigError;
use crate::settings::Settings;
use crate::value::py_strip;

/// 浏览器默认 User-Agent（Python `NORMAL_USER_AGENT`）。
pub const NORMAL_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/138.0.0.0 Safari/537.36";

/// 系统关键资源大小配置（Python `SystemConfModel`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemConf {
    /// 缓存种子数量
    pub torrents: i64,
    /// 订阅刷新处理数量
    pub refresh: i64,
    /// TMDB 请求缓存数量
    pub tmdb: i64,
    /// 豆瓣请求缓存数量
    pub douban: i64,
    /// Fanart 请求缓存数量
    pub fanart: i64,
    /// 元数据缓存过期时间（秒）
    pub meta: i64,
    /// 调度器数量
    pub scheduler: i64,
    /// 线程池大小
    pub threadpool: i64,
}

/// requests 风格的代理配置（Python `PROXY`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proxy {
    /// HTTP 代理
    pub http: String,
    /// HTTPS 代理
    pub https: String,
}

/// 交给 `FlareSolverr` 的代理服务器（Python `PROXY_SERVER`）；调试输出不含账号。
#[derive(Clone, PartialEq, Eq)]
pub struct ProxyServer {
    /// `scheme://host[:port]`，无法解析时为原文
    pub server: String,
    /// 用户名（原文，不做百分号解码）
    pub username: Option<String>,
    /// 密码（原文，不做百分号解码）
    pub password: Option<String>,
}

impl std::fmt::Debug for ProxyServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyServer").finish_non_exhaustive()
    }
}

/// 重命名格式的媒体类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameKind {
    /// 电影
    Movie,
    /// 电视剧
    Tv,
}

impl Settings {
    /// 重大版本标识（Python `VERSION_FLAG`）。
    #[must_use]
    pub fn version_flag(&self) -> &'static str {
        "v3"
    }

    /// 站点索引与认证资源使用的重大版本标识（Python `RESOURCE_VERSION_FLAG`）。
    #[must_use]
    pub fn resource_version_flag(&self) -> &'static str {
        "v3"
    }

    /// 全局 User-Agent（Python `USER_AGENT`）：`项目名/版本 (系统 内核版本; 架构)`。
    ///
    /// `app_version` 为带前缀的发布版本（如 `v3.3.0`），与 Python 一样去掉首字符。
    #[must_use]
    pub fn user_agent(&self, app_version: &str) -> String {
        let version: String = app_version.chars().skip(1).collect();
        format!(
            "{}/{version} ({} {}; {})",
            self.project_name,
            platform_system(),
            platform_release(),
            cpu_arch()
        )
    }

    /// 程序根目录（Python `ROOT_PATH`）：Rust 版取可执行文件所在目录。
    #[must_use]
    pub fn root_path(&self) -> PathBuf {
        self.environment().exe_dir().to_path_buf()
    }

    /// 随程序发布的内置配置目录（Python `INNER_CONFIG_PATH`）。
    #[must_use]
    pub fn inner_config_path(&self) -> PathBuf {
        self.root_path().join("config")
    }

    /// 配置目录（Python `CONFIG_PATH`）：`CONFIG_DIR` 非空时用它；容器中为 `/config`；
    /// 否则为可执行文件目录下的 `config`（相当于 Python 的冻结二进制部署）。
    #[must_use]
    pub fn config_path(&self) -> PathBuf {
        self.environment()
            .config_path_for(self.config_dir.as_deref())
    }

    /// 运行时临时目录。
    #[must_use]
    pub fn temp_path(&self) -> PathBuf {
        self.config_path().join("temp")
    }

    /// 业务缓存目录。
    #[must_use]
    pub fn cache_path(&self) -> PathBuf {
        self.config_path().join("cache")
    }

    /// 包工具缓存根目录：`PACKAGE_CACHE_ROOT` 非空白时用它（展开 `~`），否则为配置目录下的 `.cache`。
    #[must_use]
    pub fn package_cache_path(&self) -> PathBuf {
        match self.package_cache_root.as_deref() {
            Some(root) if !py_strip(root).is_empty() => self.environment().expand_user(root),
            _ => self.config_path().join(".cache"),
        }
    }

    /// 插件持久化数据目录。
    #[must_use]
    pub fn plugin_data_path(&self) -> PathBuf {
        self.config_path().join("plugins")
    }

    /// 数据库备份根目录：未配置时为配置目录下的 `database_backup`，相对路径相对配置目录。
    #[must_use]
    pub fn database_backup_path(&self) -> PathBuf {
        let configured = self.db_backup_path.as_deref().map_or("", py_strip);
        if configured.is_empty() {
            return self.config_path().join("database_backup");
        }
        let path = self.environment().expand_user(configured);
        if path.is_absolute() {
            path
        } else {
            self.config_path().join(path)
        }
    }

    /// 应用日志目录。
    #[must_use]
    pub fn log_path(&self) -> PathBuf {
        self.config_path().join("logs")
    }

    /// 站点 Cookie 文件目录。
    #[must_use]
    pub fn cookie_path(&self) -> PathBuf {
        self.config_path().join("cookies")
    }

    /// 日志文件大小上限（字节）。
    #[must_use]
    pub fn log_max_file_size_bytes(&self) -> i64 {
        self.log_max_file_size * 1024 * 1024
    }

    /// 按内存模式返回系统资源配置（Python `CONF`）。
    #[must_use]
    pub fn conf(&self) -> SystemConf {
        let meta_hours = |fallback| {
            if self.meta_cache_expire == 0 {
                fallback
            } else {
                self.meta_cache_expire
            }
        };
        if self.big_memory_mode {
            SystemConf {
                torrents: 200,
                refresh: 100,
                tmdb: 1024,
                douban: 512,
                fanart: 512,
                meta: meta_hours(72) * 3600,
                scheduler: 100,
                threadpool: 100,
            }
        } else {
            SystemConf {
                torrents: 100,
                refresh: 50,
                tmdb: 256,
                douban: 256,
                fanart: 128,
                meta: meta_hours(24) * 3600,
                scheduler: 50,
                threadpool: 50,
            }
        }
    }

    /// requests 风格的系统代理（Python `PROXY`）。
    ///
    /// `PROXY_HOST` 非空白时 http/https 都用它；否则依次读环境变量 `HTTPS_PROXY`/`https_proxy`
    /// 与 `HTTP_PROXY`/`http_proxy`（取加载时的环境快照），缺的一项用另一项补。
    #[must_use]
    pub fn proxy(&self) -> Option<Proxy> {
        if let Some(host) = self.proxy_host.as_deref().map(py_strip)
            && !host.is_empty()
        {
            return Some(Proxy {
                http: host.to_owned(),
                https: host.to_owned(),
            });
        }
        let lookup = |names: [&str; 2]| {
            names.iter().find_map(|name| {
                self.environment()
                    .var(name)
                    .map(py_strip)
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
            })
        };
        let https = lookup(["HTTPS_PROXY", "https_proxy"]);
        let http = lookup(["HTTP_PROXY", "http_proxy"]);
        let fallback = https.clone().or_else(|| http.clone())?;
        Some(Proxy {
            http: http.unwrap_or_else(|| fallback.clone()),
            https: https.unwrap_or(fallback),
        })
    }

    /// 交给 `FlareSolverr` 的代理服务器（Python `PROXY_SERVER`），按 `urllib.parse.urlparse` 拆分。
    #[must_use]
    pub fn proxy_server(&self) -> Option<ProxyServer> {
        let raw = self.proxy_host.as_deref()?;
        if py_strip(raw).is_empty() {
            return None;
        }
        let plain = || ProxyServer {
            server: raw.to_owned(),
            username: None,
            password: None,
        };
        let Ok(parts) = crate::url::split(raw) else {
            return Some(plain());
        };
        if parts.scheme.is_empty() {
            return Some(plain());
        }
        let Ok(port) = parts.port() else {
            return Some(plain());
        };
        let host = parts.hostname().unwrap_or_default();
        let port = port
            .filter(|p| *p != 0)
            .map(|p| format!(":{p}"))
            .unwrap_or_default();
        Some(ProxyServer {
            server: format!("{}://{host}{port}", parts.scheme),
            username: parts
                .username()
                .filter(|u| !u.is_empty())
                .map(str::to_owned),
            password: parts
                .password()
                .filter(|p| !p.is_empty())
                .map(str::to_owned),
        })
    }

    /// PostgreSQL 主机是否为 Unix Socket 路径（去空白后以 `/` 开头）。
    #[must_use]
    pub fn db_postgresql_socket_mode(&self) -> bool {
        py_strip(&self.db_postgresql_host).starts_with('/')
    }

    /// 适合日志展示的 PostgreSQL 连接目标。
    #[must_use]
    pub fn db_postgresql_target(&self) -> String {
        let host = &self.db_postgresql_host;
        let port = &self.db_postgresql_port;
        if self.db_postgresql_socket_mode() {
            if port.is_empty() {
                format!("socket {host}")
            } else {
                format!("socket {host} (port {port})")
            }
        } else if port.is_empty() {
            host.clone()
        } else {
            format!("{host}:{port}")
        }
    }

    /// PostgreSQL 连接串（Python `DB_POSTGRESQL_URL(driver)`），`driver` 如 `asyncpg`。
    #[must_use]
    pub fn db_postgresql_url(&self, driver: Option<&str>) -> String {
        let scheme = match driver {
            Some(driver) if !driver.is_empty() => format!("postgresql+{driver}"),
            _ => "postgresql".to_owned(),
        };
        let username = crate::url::quote(&self.db_postgresql_username, false);
        let database = crate::url::quote(&self.db_postgresql_database, false);
        let mut auth = username;
        if !self.db_postgresql_password.is_empty() {
            auth = format!(
                "{auth}:{}",
                crate::url::quote(&self.db_postgresql_password, false)
            );
        }
        let host = &self.db_postgresql_host;
        let port = &self.db_postgresql_port;
        if self.db_postgresql_socket_mode() {
            let mut query = format!("host={}", crate::url::quote(host, true));
            if !port.is_empty() {
                query.push_str("&port=");
                query.push_str(&crate::url::quote(port, true));
            }
            return format!("{scheme}://{auth}@/{database}?{query}");
        }
        let port = if port.is_empty() {
            String::new()
        } else {
            format!(":{port}")
        };
        format!("{scheme}://{auth}@{host}{port}/{database}")
    }

    /// GitHub 请求头（Python `GITHUB_HEADERS`），未配置令牌时为空。
    #[must_use]
    pub fn github_headers(&self) -> Vec<(String, String)> {
        match self.github_token.as_deref() {
            Some(token) if !token.is_empty() => github_headers_for(token),
            _ => Vec::new(),
        }
    }

    /// 指定仓库的 GitHub 请求头（Python `REPO_GITHUB_HEADERS`），找不到时回退 [`Self::github_headers`]。
    ///
    /// `REPO_GITHUB_TOKEN` 格式：`user1/repo1:token1,user2/repo2:token2`。
    #[must_use]
    pub fn repo_github_headers(&self, repo: Option<&str>) -> Vec<(String, String)> {
        let (Some(repo), Some(tokens)) = (
            repo.filter(|r| !r.is_empty()),
            self.repo_github_token.as_deref().filter(|t| !t.is_empty()),
        ) else {
            return self.github_headers();
        };
        let mut found = None;
        for pair in tokens.split(',') {
            let parts: Vec<&str> = pair.split(':').collect();
            if parts.len() != 2 {
                continue;
            }
            let (repo_info, token) = (py_strip(parts[0]), py_strip(parts[1]));
            if repo_info.is_empty() || token.is_empty() {
                continue;
            }
            if repo_info == repo {
                found = Some(github_headers_for(token));
            }
        }
        found.unwrap_or_else(|| self.github_headers())
    }

    /// 规范化后的重命名格式（Python `RENAME_FORMAT`）：`\` 换成 `/`，合并连续 `/`，去掉两端 `/`。
    #[must_use]
    pub fn rename_format(&self, kind: RenameKind) -> String {
        normalize_rename_format(match kind {
            RenameKind::Tv => &self.tv_rename_format,
            RenameKind::Movie => &self.movie_rename_format,
        })
    }

    /// TMDB 图片地址（Python `TMDB_IMAGE_URL`），`file_path` 为空时为 `None`。
    #[must_use]
    pub fn tmdb_image_url(&self, file_path: Option<&str>, file_size: &str) -> Option<String> {
        let file_path = file_path.filter(|p| !p.is_empty())?;
        Some(format!(
            "https://{}/t/p/{file_size}/{}",
            self.tmdb_image_domain,
            file_path.strip_prefix('/').unwrap_or(file_path)
        ))
    }

    /// API 监听端口；`PORT` 超出 0–65535 时报错。
    pub fn listen_port(&self) -> Result<u16, ConfigError> {
        u16::try_from(self.port).map_err(|_| ConfigError::InvalidPort(self.port))
    }
}

fn github_headers_for(token: &str) -> Vec<(String, String)> {
    vec![
        ("Authorization".to_owned(), format!("Bearer {token}")),
        ("User-Agent".to_owned(), NORMAL_USER_AGENT.to_owned()),
    ]
}

fn platform_system() -> &'static str {
    match std::env::consts::OS {
        "linux" => "Linux",
        "macos" => "Darwin",
        "windows" => "Windows",
        "freebsd" => "FreeBSD",
        other => other,
    }
}

fn platform_release() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

/// 与 Python 版 `cpu_arch()` 一致的架构名称。
fn cpu_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "x86" => "x86_32",
        "aarch64" => "Arm64",
        "arm" => "Arm32",
        other => other,
    }
}

/// 规范重命名格式（Python `RENAME_FORMAT` 的后半段）：`\` 换成 `/`，合并连续 `/`，去掉两端 `/`。
#[must_use]
pub fn normalize_rename_format(format: &str) -> String {
    let mut out = String::with_capacity(format.len());
    for c in format.chars().map(|c| if c == '\\' { '/' } else { c }) {
        if c == '/' && out.ends_with('/') {
            continue;
        }
        out.push(c);
    }
    out.trim_matches('/').to_owned()
}
