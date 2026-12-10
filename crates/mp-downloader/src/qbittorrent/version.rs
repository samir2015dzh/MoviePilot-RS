//! Web API 版本比较（`packaging.version.Version` 的子集）。
//!
//! 支持首尾空白、可选 `v` 前缀、`N!` 纪元与点分数字发行段；预发布、后发布、开发版和本地版本段
//! （qBittorrent 从不返回）按无效版本处理，Python 会接受它们。

use std::cmp::Ordering;

/// 已解析的版本号。
#[derive(Debug, Clone, Eq)]
pub struct ApiVersion {
    epoch: u64,
    release: Vec<u64>,
}

/// `InvalidVersion`。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Invalid version: {0}")]
pub struct InvalidVersion(pub String);

impl ApiVersion {
    /// 由纪元为 0 的点分数字段构造（常量版本号用）。
    #[must_use]
    pub fn from_release(release: &[u64]) -> Self {
        Self {
            epoch: 0,
            release: release.to_vec(),
        }
    }

    /// 解析版本文本。
    pub fn parse(text: &str) -> Result<Self, InvalidVersion> {
        let invalid = || InvalidVersion(mp_config::str_repr(text));
        let trimmed = mp_config::py_strip(text).to_lowercase();
        let body = trimmed.strip_prefix('v').unwrap_or(&trimmed);
        let (epoch, release) = match body.split_once('!') {
            Some((epoch, release)) => (epoch.parse::<u64>().map_err(|_| invalid())?, release),
            None => (0, body),
        };
        if release.is_empty() {
            return Err(invalid());
        }
        let release = release
            .split('.')
            .map(|part| {
                if part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()) {
                    return Err(invalid());
                }
                part.parse::<u64>().map_err(|_| invalid())
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { epoch, release })
    }

    fn key(&self) -> (u64, &[u64]) {
        let mut end = self.release.len();
        while end > 0 && self.release[end - 1] == 0 {
            end -= 1;
        }
        (self.epoch, &self.release[..end])
    }
}

impl PartialEq for ApiVersion {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl PartialOrd for ApiVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ApiVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key().cmp(&other.key())
    }
}

/// `v(a) >= v(b)`。
pub fn at_least(version: &str, minimum: &str) -> Result<bool, InvalidVersion> {
    Ok(ApiVersion::parse(version)? >= ApiVersion::parse(minimum)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_release_segments() {
        assert!(at_least("2.11.2", "2.11.0").unwrap());
        assert!(at_least("2.11", "2.11.0").unwrap());
        assert!(!at_least("2.9.3", "2.11.0").unwrap());
        assert!(at_least(" v2.15.1 ", "2.11.3").unwrap());
        assert!(ApiVersion::parse("abc").is_err());
        assert!(ApiVersion::parse("").is_err());
    }
}
