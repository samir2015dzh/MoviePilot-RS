//! 浏览器仿真的组装（工单 #70）：渲染站点页面与仿真登录。
//!
//! 工作进程的解释器与站点资源辅助进程相同（环境变量 `SITEBRIDGE_PYTHON`，默认 `python3.14`），其环境里需要装有
//! `cloakbrowser`、`lxml`，容器内另需 `pyvirtualdisplay` 与 `Xvfb`；浏览器内核目录取 `CLOAKBROWSER_CACHE_DIR`。
//! 缺少时只有用到浏览器的功能返回说明，其他功能不受影响；`BROWSER_EMULATION=flaresolverr` 的页面渲染不需要解释器。

use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock};

use mp_config::Settings;
use mp_site_access::{EmulatedBrowser, EmulationSettings, HttpSite};
use mp_sitebridge::browser::{BrowserLimits, BrowserPool, BrowserSettings};

/// 组合浏览器任务池与仿真入口；第一次用到前不启动任何进程。
pub fn assemble(settings: &Arc<RwLock<Settings>>) -> (BrowserPool, EmulatedBrowser) {
    let python =
        PathBuf::from(std::env::var_os("SITEBRIDGE_PYTHON").unwrap_or_else(|| "python3.14".into()));
    let helper_dir = settings
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .temp_path()
        .join("browser");
    let handle = Arc::clone(settings);
    let pool = BrowserPool::new(
        BrowserSettings::new(python, helper_dir),
        Arc::new(move || {
            BrowserLimits::from_settings(&handle.read().unwrap_or_else(PoisonError::into_inner))
        }),
    );
    let handle = Arc::clone(settings);
    let browser = EmulatedBrowser::new(
        Arc::new(pool.clone()),
        Arc::new(HttpSite),
        Arc::new(move || {
            EmulationSettings::from_settings(&handle.read().unwrap_or_else(PoisonError::into_inner))
        }),
    );
    (pool, browser)
}
