//! 参数、输出格式与退出码；不需要数据库。

use std::path::PathBuf;

use mp_config::{Environment, SettingValues};

use super::*;

/// 合成密钥，任何输出里都不能出现。
const SECRETS: [&str; 3] = [
    "synthetic-Pa55:w/rd",
    "synthetic-api-token-93",
    "synthetic-proxy-pw",
];

struct Sandbox(PathBuf);

impl Sandbox {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("mp93-cli-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(path.join("config")).unwrap();
        Self(path)
    }

    fn settings(&self, token: &str) -> Settings {
        let config = self.0.join("config").display().to_string();
        let env = Environment::new([
            ("CONFIG_DIR".to_owned(), config.clone()),
            (
                "SITEBRIDGE_PYTHON".to_owned(),
                self.0.join("missing-python").display().to_string(),
            ),
        ]);
        let mut values = SettingValues::defaults(&env);
        SECRETS[0].clone_into(&mut values.db_postgresql_password);
        values.api_token = Some(token.to_owned());
        values.proxy_host = Some(format!("user:{}@127.0.0.1:1", SECRETS[2]));
        values.config_dir = Some(config);
        values.db_backup_path = Some(self.0.join("backup").display().to_string());
        Settings::from_values(env, values)
    }

    async fn run(&self, token: &str, options: Options) -> (String, u8) {
        let result = run(options, self.settings(token)).await.unwrap();
        for secret in SECRETS {
            assert!(!result.0.contains(secret), "{}", result.0);
        }
        result
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn arguments_follow_the_python_command() {
    let parse = |line: &str| {
        let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        parse(&args)
    };
    let options = |json, fix, deep| Ok(Some(Options { json, fix, deep }));
    assert_eq!(parse(""), options(false, false, false));
    assert_eq!(parse("--json --deep"), options(true, false, true));
    assert_eq!(parse("--fix"), options(false, true, false));
    assert_eq!(parse("--json --help"), Ok(None));
    for bad in ["now", "--json=1", "--Fix", "--deep extra"] {
        assert_eq!(parse(bad), Err(()), "{bad}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn reports_as_text_or_json_and_changes_nothing() {
    let sandbox = Sandbox::new("report");
    let (text, code) = sandbox.run(SECRETS[1], Options::default()).await;
    // 解释器与前端都不存在。
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("API_TOKEN 已配置"), "{text}");
    assert!(text.contains("PROXY_HOST=***@127.0.0.1:1"), "{text}");
    assert!(
        !text.contains("宿主模块"),
        "命令行没有正在运行的模块：{text}"
    );

    let options = Options {
        json: true,
        ..Options::default()
    };
    let (text, code) = sandbox.run(SECRETS[1], options).await;
    let report: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!((&report["status"], code), (&"failed".into(), 2));
    let left: Vec<_> = std::fs::read_dir(&sandbox.0).unwrap().flatten().collect();
    assert_eq!(left.len(), 1, "只有事先建好的配置目录：{left:?}");
    let config = std::fs::read_dir(sandbox.0.join("config")).unwrap();
    assert_eq!(config.count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_fix_option_writes_the_token() {
    let sandbox = Sandbox::new("fix");
    let find = |text: &str| {
        let report: serde_json::Value = serde_json::from_str(text).unwrap();
        let findings = report["findings"].as_array().unwrap().clone();
        findings
            .into_iter()
            .find(|item| item["id"] == "config.api_token_invalid")
            .unwrap()
    };
    let mut options = Options {
        json: true,
        ..Options::default()
    };
    let before = find(&sandbox.run("", options).await.0);
    assert_eq!(
        (&before["fixable"], &before["fixed"]),
        (&true.into(), &false.into())
    );
    assert!(!sandbox.0.join("config/app.env").exists());
    options.fix = true;
    let after = find(&sandbox.run("", options).await.0);
    assert_eq!(
        (&after["status"], &after["fixed"]),
        (&"fixed".into(), &true.into())
    );
    // 真的生成了令牌并写入 `app.env`；报告里没有原文。
    let file = std::fs::read_to_string(sandbox.0.join("config/app.env")).unwrap();
    let token = file
        .lines()
        .find_map(|line| line.strip_prefix("API_TOKEN="))
        .unwrap()
        .trim_matches(['\'', '"']);
    assert!(token.len() >= 16, "{file}");
    assert!(!after.to_string().contains(token));
}
