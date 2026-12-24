//! 外部运行组件：站点资源使用的解释器、模块与资源包。
//!
//! 对应 Python `_check_dependencies`。Python 检查后端自己的依赖包，本版本没有这些依赖，只剩站点资源包由独立
//! 解释器加载的部分。只定位模块，不导入，也不读取资源包内容。

use std::path::PathBuf;
use std::time::Duration;

use mp_config::Settings;
use mp_maintenance::backup::{ToolCommand, ToolRunner};
use mp_resource::ResourcePlatform;
use serde_json::{Value, json};

use super::report::Finding;

/// 解释器的执行时限。
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
/// 站点资源包需要的模块。
const MODULES: [&str; 4] = ["Crypto", "cryptography", "requests", "ruamel.yaml"];
/// 输出解释器标签、系统、架构与缺少的模块；`-I` 与正式的辅助进程相同，不受当前目录和环境变量影响。
const SCRIPT: &str = "\
import importlib.util as u, json, platform, sys, sysconfig
def absent(n):
    try: return u.find_spec(n) is None
    except ImportError: return True
v = sys.version_info
t = 't' if sysconfig.get_config_var('Py_GIL_DISABLED') else ''
print(json.dumps({'tag': f'cp{v[0]}{v[1]}{t}', 'system': platform.system().lower(), 'machine': platform.machine(), \
'missing': [n for n in sys.argv[1:] if absent(n)]}))";

/// 组件的位置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Components {
    /// 解释器名称或路径（`SITEBRIDGE_PYTHON`）
    pub python: String,
    /// 站点资源目录（`SITE_RESOURCE_PATH`）
    pub site_dir: PathBuf,
    /// 资源包的版本标识
    pub version_flag: String,
}

impl Components {
    /// 与正式服务使用相同的默认值。
    #[must_use]
    pub fn from_settings(settings: &Settings) -> Self {
        let var = |name| settings.environment().var(name).map(str::to_owned);
        Self {
            python: var("SITEBRIDGE_PYTHON").unwrap_or_else(|| "python3.14".to_owned()),
            site_dir: var("SITE_RESOURCE_PATH").map_or_else(
                || settings.root_path().join("app/application/site"),
                PathBuf::from,
            ),
            version_flag: settings.resource_version_flag().to_owned(),
        }
    }

    /// 检查组件；`problem` 为正在运行的服务里辅助进程的故障。
    pub async fn check(&self, tools: &dyn ToolRunner, problem: Option<String>) -> Finding {
        let mut missing = Vec::new();
        let mut problems = Vec::new();
        match self.probe(tools).await {
            Ok((platform, modules)) => {
                if !modules.is_empty() {
                    problems.push(format!("缺少 Python 模块：{}", modules.join(", ")));
                    missing.extend(modules);
                }
                let files = platform.needed_files(&self.version_flag);
                let absent: Vec<String> = files
                    .into_iter()
                    .filter(|name| !self.site_dir.join(name).is_file())
                    .collect();
                if !absent.is_empty() {
                    let directory = self.site_dir.display();
                    problems.push(format!(
                        "站点资源目录 {directory} 缺少文件：{}",
                        absent.join(", ")
                    ));
                    missing.extend(absent);
                }
            }
            Err(error) => {
                problems.push(error);
                missing.push(self.python.clone());
            }
        }
        problems.extend(problem.map(|text| format!("站点资源辅助进程未就绪：{text}")));
        if problems.is_empty() {
            return Finding::ok(
                "dependencies.core",
                "外部运行组件可用",
                format!(
                    "解释器：{}；模块：{}；站点资源目录：{}。",
                    self.python,
                    MODULES.join(", "),
                    self.site_dir.display()
                ),
                "无需处理。",
            );
        }
        Finding::error(
            "dependencies.core_missing",
            "外部运行组件不可用",
            format!("{}。", problems.join("；")),
            "站点索引与认证会受影响，其他功能照常。请检查 SITEBRIDGE_PYTHON 指定的解释器及其模块，站点资源可在系统设置里更新；Docker 环境建议重新拉取镜像。",
        )
        .context(json!({"missing": missing}))
    }

    async fn probe(
        &self,
        tools: &dyn ToolRunner,
    ) -> Result<(ResourcePlatform, Vec<String>), String> {
        let python = &self.python;
        let program = tools
            .resolve(python)
            .ok_or_else(|| format!("解释器 {python} 不存在或不可执行"))?;
        let mut args = vec!["-I".into(), "-B".into(), "-c".into(), SCRIPT.into()];
        args.extend(MODULES.map(Into::into));
        let output = tools
            .run(ToolCommand {
                program,
                args,
                env: Vec::new(),
                env_remove: Vec::new(),
                stdin: None,
                timeout: PROBE_TIMEOUT,
            })
            .await
            .map_err(|error| format!("解释器 {python} 无法运行：{error}"))?;
        // 解释器自己的报错不写进报告。
        let parse = || {
            let value: Value = serde_json::from_str(output.stdout.trim()).ok()?;
            let text = |key: &str| value[key].as_str().map(str::to_owned);
            let missing = value["missing"].as_array()?.iter();
            Some((
                ResourcePlatform {
                    python_tag: text("tag")?,
                    system: text("system")?,
                    machine: text("machine")?,
                },
                missing
                    .filter_map(|name| name.as_str().map(str::to_owned))
                    .collect(),
            ))
        };
        parse()
            .filter(|_| output.code == 0)
            .ok_or_else(|| format!("解释器 {python} 无法运行，退出码 {}", output.code))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真的运行一次检查脚本：上级包都没有的模块（没装 `ruamel` 时的 `ruamel.yaml`）算缺少，不会报错退出。
    #[test]
    fn the_script_reports_missing_modules() {
        let output = std::process::Command::new("python3")
            .args(["-I", "-B", "-c", SCRIPT])
            .args([
                "json",
                "json.decoder",
                "mp_missing",
                "mp_missing.child",
                "json.child",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        let missing = json!(["mp_missing", "mp_missing.child", "json.child"]);
        assert_eq!(value["missing"], missing);
    }
}
