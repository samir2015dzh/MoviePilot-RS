//! 随二进制发布的辅助进程脚本与替身包：编译时嵌入，启动时写到 [`crate::SiteBridgeSettings::helper_dir`]。

use std::io;
use std::path::{Path, PathBuf};

macro_rules! helper_file {
    ($path:literal) => {
        ($path, include_str!(concat!("../helper/", $path)))
    };
}

/// 相对路径与内容。
pub const HELPER_FILES: &[(&str, &str)] = &[
    helper_file!("sitebridge_helper.py"),
    helper_file!("_sitebridge_rpc.py"),
    helper_file!("browser_worker.py"),
    helper_file!("_browser_login.py"),
    helper_file!("_browser_tree.py"),
    helper_file!("app/__init__.py"),
    helper_file!("app/runtime/__init__.py"),
    helper_file!("app/runtime/config.py"),
    helper_file!("app/runtime/log.py"),
    helper_file!("app/db/__init__.py"),
    helper_file!("app/db/site_oper.py"),
    helper_file!("app/db/models/__init__.py"),
    helper_file!("app/db/models/site.py"),
    helper_file!("app/adapters/__init__.py"),
    helper_file!("app/adapters/network/__init__.py"),
    helper_file!("app/adapters/network/http.py"),
    helper_file!("app/domain/__init__.py"),
    helper_file!("app/domain/string.py"),
    helper_file!("app/application/__init__.py"),
    helper_file!("app/application/site/__init__.py"),
];

/// 入口脚本名。
pub const HELPER_ENTRY: &str = "sitebridge_helper.py";

/// 浏览器工作进程的入口脚本名。
pub const BROWSER_ENTRY: &str = "browser_worker.py";

/// 把辅助进程文件写到 `dir`（覆盖旧版本），返回入口脚本路径。
///
/// # Errors
///
/// 目录或文件写入失败。
pub fn install_helper(dir: &Path) -> io::Result<PathBuf> {
    for (relative, content) in HELPER_FILES {
        let path = dir.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let unchanged = std::fs::read(&path).is_ok_and(|current| current == content.as_bytes());
        if !unchanged {
            std::fs::write(&path, content)?;
        }
    }
    Ok(dir.join(HELPER_ENTRY))
}
