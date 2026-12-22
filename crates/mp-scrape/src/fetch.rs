//! 图片下载（Python `_ScrapingHttpAdapter` + `ScrapingChain._download_image_to_temp` 的流式部分）与临时文件。

use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use mp_http::{ClientOptions, HttpClient, Method, RequestOptions};
use tokio::io::AsyncWriteExt;

use crate::storage::BoxFuture;

/// 豆瓣图片要求的来源页。
const DOUBAN_REFERER: &str = "https://movie.douban.com/";

/// 图片下载端口。
pub trait ImageFetcher: Send + Sync {
    /// 流式下载 `url` 到新建的 `dest`：响应不是 200 时返回 `Ok(false)` 且不创建文件；连接或写入失败为错误
    /// （已创建的文件由调用方清理）。
    fn download<'a>(&'a self, url: &'a str, dest: &'a Path) -> BoxFuture<'a, Result<bool, String>>;
}

/// 基于 [`mp_http`] 的下载实现：浏览器 User-Agent、系统代理，豆瓣图床（`doubanio.com`）带来源页。
#[derive(Debug, Clone)]
pub struct HttpImageFetcher {
    /// 代理地址
    pub proxy: Option<String>,
    /// User-Agent（Python `NORMAL_USER_AGENT`）
    pub user_agent: String,
}

impl HttpImageFetcher {
    /// 按部署配置创建。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        Self {
            proxy: mp_http::proxy_from_settings(settings),
            user_agent: mp_config::NORMAL_USER_AGENT.to_owned(),
        }
    }
}

impl ImageFetcher for HttpImageFetcher {
    fn download<'a>(&'a self, url: &'a str, dest: &'a Path) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async move {
            let client = HttpClient::new(ClientOptions {
                ua: Some(self.user_agent.clone()),
                proxy: self.proxy.clone(),
                referer: url
                    .contains("doubanio.com")
                    .then(|| DOUBAN_REFERER.to_owned()),
                ..ClientOptions::default()
            });
            let mut response = client
                .request_stream(Method::GET, url, RequestOptions::default())
                .await
                .map_err(|err| err.to_string())?;
            if response.status().as_u16() != 200 {
                return Ok(false);
            }
            let mut file = create_file(dest).map_err(|err| err.to_string())?;
            while let Some(chunk) = response.chunk().await.map_err(|err| err.to_string())? {
                if !chunk.is_empty() {
                    file.write_all(&chunk)
                        .await
                        .map_err(|err| err.to_string())?;
                }
            }
            file.flush().await.map_err(|err| err.to_string())?;
            Ok(true)
        })
    }
}

/// 新建文件，权限 `0o666 & ~umask`（Python 建临时文件后 `chmod(0o666 & ~umask)`）。
///
/// 同步创建：调用方被中断时，文件要么已经归 [`TempFile`] 清理，要么还没有创建。
pub fn create_file(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o666);
    options.open(path).map(tokio::fs::File::from_std)
}

/// 临时文件，用完或中断时删除；文件可以还没有创建，也可以已被取走。
#[derive(Debug)]
pub struct TempFile(PathBuf);

impl TempFile {
    /// 在 `dir` 下选一个尚不存在的路径（`tmp<随机>` + 后缀，同 `NamedTemporaryFile`），不创建文件。
    #[must_use]
    pub fn reserve(dir: &Path, suffix: &str) -> Self {
        Self(temp_path(dir, suffix))
    }

    /// 新建临时文件并写入内容。
    pub async fn write(dir: &Path, suffix: &str, content: &[u8]) -> std::io::Result<Self> {
        loop {
            let path = temp_path(dir, suffix);
            match create_file(&path) {
                Ok(mut file) => {
                    let temp = Self(path);
                    file.write_all(content).await?;
                    file.flush().await?;
                    return Ok(temp);
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
    }

    /// 文件路径。
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFile {
    /// `_cleanup_temp_file`：存在则删除，失败只记警告。
    fn drop(&mut self) {
        match std::fs::remove_file(&self.0) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => tracing::warn!("临时文件清理失败：{} - {err}", self.0.display()),
        }
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_path(dir: &Path, suffix: &str) -> PathBuf {
    loop {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("tmp{:x}{:x}{:x}{suffix}", std::process::id(), nanos, count);
        let path = dir.join(name);
        if !path.exists() {
            return path;
        }
    }
}
