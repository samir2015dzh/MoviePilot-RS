//! 下载应用服务共享的输入校验（Python `app/application/download/validation.py`）。

/// `validate_torrent_hash`：`BitTorrent` v1 哈希（40 位十六进制）。
pub fn validate_torrent_hash(hash: &str) -> Result<(), String> {
    if hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err("hash 格式无效".to_owned())
    }
}
