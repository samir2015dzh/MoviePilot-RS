//! 进程环境：环境变量快照、容器判定、可执行文件目录与随机令牌来源。
//!
//! 全部可注入，测试不读写真实的 `/run/secrets`、`/config` 或用户目录。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// 配置加载所依赖的进程环境。
#[derive(Clone)]
pub struct Environment {
    vars: BTreeMap<String, String>,
    is_docker: bool,
    exe_dir: PathBuf,
    token_urlsafe: fn(usize) -> String,
}

impl std::fmt::Debug for Environment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Environment")
            .field("vars", &self.vars.keys().collect::<Vec<_>>())
            .field("is_docker", &self.is_docker)
            .field("exe_dir", &self.exe_dir)
            .finish_non_exhaustive()
    }
}

impl Environment {
    /// 取当前进程的环境：环境变量（跳过非 UTF-8 项）、`/.dockerenv` 是否存在、可执行文件所在目录。
    #[must_use]
    pub fn from_process() -> Self {
        let vars = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            vars,
            is_docker: Path::new("/.dockerenv").exists(),
            exe_dir,
            token_urlsafe,
        }
    }

    /// 用给定的环境变量构造：非容器，可执行文件目录为 `.`，随机令牌来自系统随机源。
    #[must_use]
    pub fn new<K: Into<String>, V: Into<String>>(vars: impl IntoIterator<Item = (K, V)>) -> Self {
        Self {
            vars: vars
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
            is_docker: false,
            exe_dir: PathBuf::from("."),
            token_urlsafe,
        }
    }

    /// 设置是否按容器环境处理（Python 版判断 `/.dockerenv`）。
    #[must_use]
    pub fn with_docker(mut self, is_docker: bool) -> Self {
        self.is_docker = is_docker;
        self
    }

    /// 设置可执行文件所在目录（未设置 `CONFIG_DIR` 且不在容器中时，配置目录为其下的 `config`）。
    #[must_use]
    pub fn with_exe_dir(mut self, exe_dir: impl Into<PathBuf>) -> Self {
        self.exe_dir = exe_dir.into();
        self
    }

    /// 替换随机令牌生成函数（参数为字节数，对应 `secrets.token_urlsafe`）。
    #[must_use]
    pub fn with_token_generator(mut self, generator: fn(usize) -> String) -> Self {
        self.token_urlsafe = generator;
        self
    }

    /// 读取环境变量（区分大小写）。
    #[must_use]
    pub fn var(&self, name: &str) -> Option<&str> {
        self.vars.get(name).map(String::as_str)
    }

    /// 全部环境变量。
    #[must_use]
    pub fn vars(&self) -> &BTreeMap<String, String> {
        &self.vars
    }

    /// 是否按容器环境处理。
    #[must_use]
    pub fn is_docker(&self) -> bool {
        self.is_docker
    }

    /// 可执行文件所在目录。
    #[must_use]
    pub fn exe_dir(&self) -> &Path {
        &self.exe_dir
    }

    /// 生成随机令牌。
    #[must_use]
    pub fn token_urlsafe(&self, nbytes: usize) -> String {
        (self.token_urlsafe)(nbytes)
    }

    /// 只按环境变量 `CONFIG_DIR`、容器、可执行文件目录确定配置目录（Python `get_config_path`）。
    ///
    /// `app.env` 的位置由它决定，`app.env` 里写的 `CONFIG_DIR` 不影响 `app.env` 自身的位置。
    #[must_use]
    pub fn config_dir(&self) -> PathBuf {
        self.config_path_for(self.var("CONFIG_DIR"))
    }

    pub(crate) fn config_path_for(&self, configured: Option<&str>) -> PathBuf {
        match configured {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir),
            _ if self.is_docker => PathBuf::from("/config"),
            _ => self.exe_dir.join("config"),
        }
    }

    /// `app.env` 的路径。
    #[must_use]
    pub fn env_file(&self) -> PathBuf {
        self.config_dir().join("app.env")
    }

    /// secrets 目录：`MOVIEPILOT_SECRETS_DIR`，未设置时 `SECRETS_DIR`，再缺省为 `/run/secrets`；
    /// 去掉两端空白后为空或 `false`/`off`/`0`（不区分大小写）时关闭。
    #[must_use]
    pub fn secrets_dir(&self) -> Option<PathBuf> {
        let raw = self
            .var("MOVIEPILOT_SECRETS_DIR")
            .or_else(|| self.var("SECRETS_DIR"))
            .unwrap_or("/run/secrets");
        let value = crate::value::py_strip(raw);
        if matches!(value.to_lowercase().as_str(), "" | "false" | "off" | "0") {
            None
        } else {
            Some(self.expand_user(value))
        }
    }

    /// Python `Path.expanduser()`：只展开 `~` 与 `~/…`（取 `HOME`），`~user` 原样保留。
    #[must_use]
    pub fn expand_user(&self, path: &str) -> PathBuf {
        if let Some(rest) = path.strip_prefix('~')
            && (rest.is_empty() || rest.starts_with('/'))
            && let Some(home) = self.var("HOME")
        {
            let home = home.trim_end_matches('/');
            let home = if home.is_empty() { "/" } else { home };
            return PathBuf::from(format!("{home}{rest}"));
        }
        PathBuf::from(path)
    }
}

/// `secrets.token_urlsafe(nbytes)`：系统随机字节的 URL 安全 Base64（无填充）。
///
/// # Panics
///
/// 系统随机源不可用时 panic（Python 版同样会抛出异常）。
#[must_use]
pub fn token_urlsafe(nbytes: usize) -> String {
    let mut bytes = vec![0u8; nbytes];
    getrandom::fill(&mut bytes).expect("系统随机源不可用");
    base64_urlsafe(&bytes)
}

fn base64_urlsafe(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, &b)| acc | (u32::from(b) << (16 - 8 * i)));
        let chars = chunk.len() + 1;
        for i in 0..chars {
            let index = (n >> (18 - 6 * i)) & 0x3f;
            out.push(char::from(ALPHABET[index as usize]));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_python() {
        // base64.urlsafe_b64encode(bytes).rstrip(b"=")
        assert_eq!(base64_urlsafe(b""), "");
        assert_eq!(base64_urlsafe(b"\xfb"), "-w");
        assert_eq!(base64_urlsafe(b"\xfb\xff"), "-_8");
        assert_eq!(base64_urlsafe(b"\xfb\xff\x00"), "-_8A");
        assert_eq!(token_urlsafe(16).len(), 22);
        assert_eq!(token_urlsafe(32).len(), 43);
    }

    #[test]
    fn secrets_dir_selection() {
        let env = Environment::new([("HOME", "/home/fake")]);
        assert_eq!(env.secrets_dir(), Some(PathBuf::from("/run/secrets")));
        let env = Environment::new([("MOVIEPILOT_SECRETS_DIR", ""), ("SECRETS_DIR", "/x")]);
        assert_eq!(env.secrets_dir(), None);
        let env = Environment::new([("SECRETS_DIR", " ~/s ")]).with_docker(true);
        assert_eq!(env.secrets_dir(), Some(PathBuf::from("~/s")));
        let env = Environment::new([("SECRETS_DIR", "~/s"), ("HOME", "/h/")]);
        assert_eq!(env.secrets_dir(), Some(PathBuf::from("/h/s")));
        let env = Environment::new([("MOVIEPILOT_SECRETS_DIR", " Off ")]);
        assert_eq!(env.secrets_dir(), None);
    }

    #[test]
    fn config_dir_selection() {
        let env = Environment::new([("CONFIG_DIR", "")]).with_exe_dir("/opt/mp");
        assert_eq!(env.env_file(), PathBuf::from("/opt/mp/config/app.env"));
        let env = env.with_docker(true);
        assert_eq!(env.env_file(), PathBuf::from("/config/app.env"));
        let env = Environment::new([("CONFIG_DIR", "/data")]).with_docker(true);
        assert_eq!(env.env_file(), PathBuf::from("/data/app.env"));
    }
}
