//! `moviepilot precheck` 的整体测试：直接运行程序，核对只读、不带密钥和各项结论（工单 #109）。
//!
//! 需要 `MOVIEPILOT_TEST_PG_URL`，账号要能建库和建用户（一次性实例）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod test_db;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use mp_db::{BASELINE_SQL, baseline_revision};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, Connection, Executor, PgConnection};
use test_db::TestDb;

/// 合成密钥的标记；出现在任何输出里都算泄漏。
const MARK: &str = "Mk109Zq";

/// 造一个像密钥的合成值：标记、编号和足够长的字母数字。
fn secret(index: usize) -> String {
    format!("{MARK}{index:02}aB3dE5gH7jK9")
}

async fn exec(conn: &mut PgConnection, sql: &str) {
    conn.execute(AssertSqlSafe(sql.to_owned()))
        .await
        .unwrap_or_else(|error| panic!("执行失败：{error}\n{sql}"));
}

/// 一次性数据库用户；要在库删掉之后才能删，所以声明在库的前面。
struct Role {
    name: String,
    password: String,
}

impl Role {
    async fn create() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "pc_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let role = Self {
            password: secret(90),
            name,
        };
        let mut conn = PgConnection::connect_with(&test_db::admin_options())
            .await
            .unwrap();
        let sql = format!(
            "CREATE ROLE {} LOGIN PASSWORD '{}'",
            role.name, role.password
        );
        exec(&mut conn, &sql).await;
        role
    }

    async fn grant(&self, db: &TestDb, privileges: &str) {
        let sql = format!(
            "GRANT {privileges} ON ALL TABLES IN SCHEMA public TO {}",
            self.name
        );
        exec(&mut db.connect().await, &sql).await;
    }
}

impl Drop for Role {
    fn drop(&mut self) {
        let sql = format!("DROP ROLE IF EXISTS {}", self.name);
        let _ = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let options = test_db::admin_options();
                    let mut conn = PgConnection::connect_with(&options).await.unwrap();
                    exec(&mut conn, &sql).await;
                });
        })
        .join();
    }
}

/// 运行环境：配置目录、工作目录与主目录都在同一个临时目录下，整个目录一起核对。
struct Site {
    root: PathBuf,
    vars: BTreeMap<String, String>,
}

impl Drop for Site {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct Output {
    code: i32,
    text: String,
    errors: String,
}

impl Site {
    /// `extra` 是 `app.env` 里另加的几行。
    fn new(label: &str, extra: &str) -> Self {
        let root = std::env::temp_dir().join(format!("mp-precheck-{}-{label}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for dir in [
            "config/temp",
            "config/logs",
            "config/cookies",
            "media",
            "home",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        // 不带引号的真假值、末尾空格都是正式加载时会改写回去的写法。
        let env = format!("SECRET_KEY={}\nPORT= 3001 \nDEBUG=0\n{extra}", secret(91));
        fs::write(root.join("config/app.env"), env).unwrap();
        let mut site = Self {
            root,
            vars: BTreeMap::new(),
        };
        let path = |name: &str| site.root.join(name).display().to_string();
        let (config, home) = (path("config"), path("home"));
        site.set("CONFIG_DIR", &config).set("HOME", &home);
        site
    }

    fn set(&mut self, name: &str, value: &str) -> &mut Self {
        self.vars.insert(name.to_owned(), value.to_owned());
        self
    }

    fn connect(&mut self, db: &TestDb, role: &Role) -> &mut Self {
        let options = db.options();
        self.set("DB_POSTGRESQL_HOST", options.get_host())
            .set("DB_POSTGRESQL_PORT", &options.get_port().to_string())
            .set("DB_POSTGRESQL_DATABASE", db.name())
            .set("DB_POSTGRESQL_USERNAME", &role.name)
            .set("DB_POSTGRESQL_PASSWORD", &role.password)
    }

    fn run(&self, args: &[&str]) -> Output {
        let output = Command::new(env!("CARGO_BIN_EXE_moviepilot"))
            .arg("precheck")
            .args(args)
            .env_clear()
            .envs(&self.vars)
            .current_dir(&self.root)
            .output()
            .unwrap();
        let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
        Output {
            code: output.status.code().unwrap(),
            text: text(output.stdout),
            errors: text(output.stderr),
        }
    }

    fn json(&self) -> (i32, Value) {
        let output = self.run(&["--json"]);
        assert_eq!(output.errors, "");
        (output.code, serde_json::from_str(&output.text).unwrap())
    }

    /// 目录树的完整快照：路径、权限、所有者、修改与状态时间、内容。
    fn snapshot(&self) -> Vec<String> {
        fn walk(path: &Path, out: &mut Vec<String>) {
            let meta = path.symlink_metadata().unwrap();
            let content = if meta.is_file() {
                fs::read(path).unwrap()
            } else {
                Vec::new()
            };
            out.push(format!(
                "{} {:o} {}:{} {}.{} {}.{} {content:?}",
                path.display(),
                meta.permissions().mode(),
                meta.uid(),
                meta.gid(),
                meta.mtime(),
                meta.mtime_nsec(),
                meta.ctime(),
                meta.ctime_nsec(),
            ));
            if meta.is_dir() {
                for entry in fs::read_dir(path).unwrap() {
                    walk(&entry.unwrap().path(), out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.root, &mut out);
        out.sort();
        out
    }
}

/// 库的完整快照：结构、每张表的全部行（含物理位置与事务号，原样改写也看得出）、序列当前值。
async fn database_snapshot(db: &TestDb) -> Vec<String> {
    let mut conn = db.connect().await;
    let mut out = test_db::schema_fingerprint(&mut conn).await;
    let relations: Vec<(String, String)> = sqlx::query_as(
        "SELECT relname::text, relkind::text FROM pg_class \
         WHERE relnamespace = 'public'::regnamespace AND relkind IN ('r', 'S') ORDER BY 1",
    )
    .fetch_all(&mut conn)
    .await
    .unwrap();
    for (name, kind) in relations {
        let sql = if kind == "S" {
            format!("SELECT ROW(last_value, is_called)::text FROM public.{name}")
        } else {
            format!("SELECT ROW(ctid, xmin, xmax, t.*)::text FROM public.{name} t")
        };
        let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(sql))
            .fetch_all(&mut conn)
            .await
            .unwrap();
        out.push(format!("{name}：{rows:?}"));
    }
    out
}

/// Python 版建好的库。
async fn python_database(label: &str) -> TestDb {
    let db = TestDb::create(label).await;
    let mut conn = db.connect().await;
    conn.execute(sqlx::raw_sql(BASELINE_SQL)).await.unwrap();
    let revision = baseline_revision();
    exec(
        &mut conn,
        &format!("INSERT INTO public.alembic_version VALUES ('{revision}')"),
    )
    .await;
    db
}

async fn save(conn: &mut PgConnection, key: &str, value: &Value) {
    sqlx::query("INSERT INTO public.systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
        .bind(key)
        .bind(value.to_string())
        .execute(conn)
        .await
        .unwrap();
}

async fn outbox(conn: &mut PgConnection, index: usize, status: &str) {
    sqlx::query(
        "INSERT INTO public.outboxmessage (event_key, topic, payload_version, payload, status, \
         attempt, next_retry_at, created_at) VALUES ($1, 't', 1, CAST($2 AS json), $3, 0, '', '')",
    )
    .bind(format!("e{index}"))
    .bind(json!({"token": secret(80 + index)}).to_string())
    .bind(status)
    .execute(conn)
    .await
    .unwrap();
}

fn item<'a>(report: &'a Value, id: &str) -> &'a Value {
    let mut items = report["items"].as_array().unwrap().iter();
    items.find(|item| item["id"] == id).unwrap()
}

/// 一项里某种性质的全部文字。
fn texts(report: &Value, id: &str, level: &str) -> String {
    let findings = item(report, id)["findings"].as_array().unwrap();
    let texts = findings
        .iter()
        .filter(|finding| finding["level"] == level)
        .map(|finding| finding["text"].as_str().unwrap());
    texts.collect::<Vec<_>>().join("\n")
}

#[track_caller]
fn assert_contains(text: &str, expected: &[&str]) {
    for expected in expected {
        assert!(text.contains(expected), "没有「{expected}」：\n{text}");
    }
}

#[tokio::test]
async fn a_clean_database_passes_and_nothing_is_touched() {
    let role = Role::create().await;
    let db = python_database("pcclean").await;
    let mut site = Site::new("clean", "");
    let mut conn = db.connect().await;
    let media = site.root.join("media").display().to_string();
    save(
        &mut conn,
        "Directories",
        &json!([{"name": "电影", "storage": "local",
        "download_path": media, "library_path": media, "library_storage": "local"}]),
    )
    .await;
    save(
        &mut conn,
        "CustomIdentifiers",
        &json!(["旧名 => 新名", "# 注释", ""]),
    )
    .await;
    save(
        &mut conn,
        "Notifications",
        &json!([{"name": "tg", "type": "telegram", "enabled": true}]),
    )
    .await;
    save(
        &mut conn,
        "MediaServers",
        &json!([{"name": "e", "type": "emby", "enabled": true}]),
    )
    .await;
    save(
        &mut conn,
        "Downloaders",
        &json!([{"name": "q", "type": "qbittorrent", "enabled": true}]),
    )
    .await;
    save(
        &mut conn,
        "Storages",
        &json!([{"name": "本地", "type": "local"}]),
    )
    .await;
    outbox(&mut conn, 1, "completed").await;
    // 让写入有权限成功：真的写了就会被下面的比较发现，而不是被权限挡住。
    role.grant(&db, "ALL").await;
    exec(
        &mut conn,
        &format!("GRANT ALL ON SCHEMA public TO {}", role.name),
    )
    .await;
    exec(
        &mut conn,
        &format!(
            "GRANT ALL ON ALL SEQUENCES IN SCHEMA public TO {}",
            role.name
        ),
    )
    .await;
    // 缺少的子目录不能被建出来。
    fs::remove_dir(site.root.join("config/cookies")).unwrap();
    site.connect(&db, &role);

    let (files, rows) = (site.snapshot(), database_snapshot(&db).await);
    let text = site.run(&[]);
    let (code, report) = site.json();
    assert_eq!(site.snapshot(), files, "配置目录或工作目录被改动");
    assert_eq!(database_snapshot(&db).await, rows, "数据库被改动");

    assert_eq!((text.code, code), (0, 0), "{}", text.text);
    assert_eq!(text.errors, "");
    assert_contains(
        &text.text,
        &["全部通过", "【通过】数据库", "还不存在，启动时会自动新建"],
    );
    let items = report["items"].as_array().unwrap();
    assert_eq!(items.len(), 9);
    assert!(
        items.iter().all(|item| item["status"] == "pass"),
        "{report:#}"
    );

    // 正式加载会改写这份 app.env 并建目录，说明上面的比较抓得住写入。
    let env = mp_config::Environment::new(site.vars.clone());
    mp_config::Settings::load_with(env, Vec::new()).unwrap();
    assert_ne!(site.snapshot(), files);
}

#[tokio::test]
async fn a_role_that_can_only_read_is_enough() {
    let role = Role::create().await;
    let db = python_database("pcselect").await;
    role.grant(&db, "SELECT").await;
    let mut site = Site::new("select", "");
    site.connect(&db, &role);
    let (code, report) = site.json();
    assert_eq!(code, 0, "{report:#}");

    // 一张表没有权限时只影响用到它的地方，并且不算通过。
    let revoke = format!(
        "REVOKE ALL ON public.transferpending, public.subscribe FROM {}",
        role.name
    );
    exec(&mut db.connect().await, &revoke).await;
    let (code, report) = site.json();
    assert_eq!(code, 2);
    assert_contains(
        &texts(&report, "queues", "unknown"),
        &["整理队列没能查到", "42501"],
    );
    assert_contains(
        &texts(&report, "queues", "info"),
        &["下载确认队列已排空", "后台消息队列已排空"],
    );
    for id in ["queues", "words", "rules", "removed"] {
        assert_eq!(item(&report, id)["status"], "unknown", "{id}");
    }
    for id in ["database", "keys", "templates", "storage"] {
        assert_eq!(item(&report, id)["status"], "pass", "{id}");
    }
}

/// 在库的每个角落放上带标记的密钥，再让尽量多的检查报出问题。
#[allow(clippy::too_many_lines)] // 逐项列出数据
async fn fill_with_problems(db: &TestDb, media: &str) {
    let mut conn = db.connect().await;
    let passkey = format!("https://site.example/rss?passkey={}", secret(1));
    exec(
        &mut conn,
        &format!(
            "INSERT INTO public.site (name, domain, url, rss, cookie, apikey, token) VALUES \
         ('样例', 'site.example', '{passkey}', '{passkey}', 'uid=1; pass={}', '{}', '{}')",
            secret(2),
            secret(3),
            secret(4)
        ),
    )
    .await;
    save(&mut conn, "Notifications", &json!([
        {"name": format!("tg {}", secret(5)), "type": "slack", "enabled": true,
         "config": {"SLACK_OAUTH_TOKEN": secret(6)}},
        {"name": "停用的", "type": "vocechat", "enabled": false, "config": {"api_key": secret(7)}},
        {"name": "tg", "type": "telegram", "enabled": true, "config": {"TELEGRAM_TOKEN": secret(8)}}])).await;
    save(
        &mut conn,
        "MediaServers",
        &json!([
        {"name": "plex", "type": "plex", "enabled": true, "config": {"token": secret(9)}}]),
    )
    .await;
    save(&mut conn, "Downloaders", &json!([
        {"name": "tr", "type": "transmission", "enabled": true,
         "config": {"host": format!("http://u:{}@tr.example", secret(10)), "password": secret(11)}}])).await;
    save(
        &mut conn,
        "Storages",
        &json!([
        {"name": "网盘", "type": "alist", "config": {"password": secret(12)}},
            {"name": "没配置过", "type": "rclone", "config": {}}]),
    )
    .await;
    save(
        &mut conn,
        "Directories",
        &json!([
        {"name": "云", "storage": "alist", "download_path": "/x", "library_path": media}]),
    )
    .await;
    save(
        &mut conn,
        "GithubAuth",
        &json!({"access_token": secret(13)}),
    )
    .await;
    save(
        &mut conn,
        "UserInstalledPlugins",
        &json!([
            "AutoSignIn",
            "EpisodeGroupMeta",
            "SiteRefresh",
            "SomePlugin",
            "AIRecognizerEnhancer",
            "DownloaderHelper",
            "DownloadSiteTag",
            "EpisodeGroupMeta",
            "SiteStatistic",
            "USyncIdentifiers",
            "RemoteIdentifiers",
            "SubscribeGroup"
        ]),
    )
    .await;
    save(
        &mut conn,
        "CustomIdentifiers",
        &json!([
            r"(?a)\d+ => x",
            format!("[[【]{} => {}", secret(14), secret(15)),
            format!("[[【]{passkey}"),
            format!("[[【]passkey={MARK}1"),
            format!("[[【]{} {}", "字".repeat(56), secret(16)),
            r"片名 => \1",
            "正常 => 替换"
        ]),
    )
    .await;
    save(
        &mut conn,
        "CustomReleaseGroups",
        &json!([format!("(GRP{}", secret(17))]),
    )
    .await;
    save(
        &mut conn,
        "Customization",
        &json!([format!("[[a]{}", secret(18))]),
    )
    .await;
    save(
        &mut conn,
        "TransferExcludeWords",
        &json!([format!("*{}", secret(19))]),
    )
    .await;
    save(
        &mut conn,
        "CustomFilterRules",
        &json!([
        {"id": "A", "name": "甲", "include": format!("({}", secret(20)), "size_range": secret(21),
         "publish_time": secret(22), "seeders": secret(23)}]),
    )
    .await;
    save(
        &mut conn,
        "UserFilterRuleGroups",
        &json!([
        {"name": "组", "rule_string": format!("A & Missing{}", secret(24))}]),
    )
    .await;
    save(
        &mut conn,
        "NotificationTemplates",
        &json!({
        "organizeSuccess": format!("{{'title': '{{{{ {} | nofilter }}}}'}}", secret(25)),
        "downloadAdded": format!("{{'title': '{}'", secret(26)),
        secret(27): "x"}),
    )
    .await;
    for (key, value) in [("include", secret(28)), ("exclude", secret(29))] {
        exec(&mut conn, &format!(
            "INSERT INTO public.subscribe (name, season, state, media_source, media_id, {key}, custom_words) \
             VALUES ('订阅{value}', 2, 'R', 'bangumi', '{key}', '({value}', '好 => 坏\n[[【]{value}')")).await;
    }
    for (index, status) in ["pending", "processing", "dead", "completed", "strange"]
        .iter()
        .enumerate()
    {
        outbox(&mut conn, index, status).await;
    }
    exec(&mut conn, &format!(
        "INSERT INTO public.downloadpending (pending_key, target_key, submitted_at, expires_at) \
         VALUES ('{0}', '{0}', '', '')", secret(30))).await;
    for (index, state) in ["queued", "running", "completed", "failed"]
        .iter()
        .enumerate()
    {
        exec(&mut conn, &format!(
            "INSERT INTO public.subscriptionsearchtask (task_id, batch_id, subscription_id, source, \
             priority, position, state, phase, attempt_count, cancel_requested, created_at, updated_at) \
             VALUES ('t{index}', 'b', {index}, 's', 0, {index}, '{state}', 'p', 0, 0, '', '')")).await;
    }
    for (index, state) in ["running", "manual_review"].iter().enumerate() {
        exec(&mut conn, &format!(
            "INSERT INTO public.transferpending (task_id, storage, src_path, state, updated_at, \
             input_version, planning_input, input_fingerprint, attempt_count, execution_state, \
             retry_generation, retry_count, settlement_revision, manual_review_revision) \
             VALUES ('t{index}', 'local', '/{secret}/{index}', 'planned', '', 1, '{{\"token\": \"{secret}\"}}', \
             'f', 0, '{state}', 0, 0, 0, 0)", secret = secret(31))).await;
    }
}

/// `app.env` 里的密钥，外加会报错的命名模板。
fn secret_settings() -> String {
    let template = format!("{{{{ title }}}}{{{{ '%02d' % {} }}}}", secret(40));
    format!(
        "API_TOKEN={}\nTMDB_API_KEY={}\nGITHUB_TOKEN={}\nSUPERUSER_PASSWORD={}\nPROXY_HOST=http://u:{}@proxy.example:1\n\
         MOVIE_RENAME_FORMAT={template}\nTV_RENAME_FORMAT={{{{ title | {} }}}}\nCACHE_BACKEND_URL=redis://:{}@r.example\n\
         CACHE_BACKEND_TYPE=redis\nSEARCH_SOURCE=themoviedb,bangumi\n",
        secret(41),
        secret(42),
        secret(43),
        secret(44),
        secret(45),
        secret(46),
        secret(47)
    )
}

#[track_caller]
fn assert_no_secret(output: &Output) {
    for (name, text) in [("标准输出", &output.text), ("标准错误", &output.errors)] {
        if let Some(at) = text.find(MARK) {
            let line = text[..at].rfind('\n').map_or(0, |start| start + 1);
            let line = text[line..].lines().next().unwrap_or_default();
            panic!("{name}带出了密钥：{line}");
        }
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // 逐项列出预期
async fn every_problem_is_listed_without_any_secret() {
    let role = Role::create().await;
    let db = python_database("pcproblem").await;
    let mut site = Site::new("problem", &secret_settings());
    fs::write(site.root.join("config/.credential_key"), secret(50)).unwrap();
    let media = site.root.join("media").display().to_string();
    fill_with_problems(&db, &media).await;
    role.grant(&db, "SELECT").await;
    site.connect(&db, &role);

    let (files, rows) = (site.snapshot(), database_snapshot(&db).await);
    let text = site.run(&[]);
    let json = site.run(&["--json"]);
    assert_eq!(site.snapshot(), files);
    assert_eq!(database_snapshot(&db).await, rows);
    assert_no_secret(&text);
    assert_no_secret(&json);
    assert_eq!((text.code, json.code), (1, 1), "{}", text.text);
    assert_eq!((text.errors.as_str(), json.errors.as_str()), ("", ""));

    let report: Value = serde_json::from_str(&json.text).unwrap();
    let action = |id: &str| texts(&report, id, "action");
    assert_contains(
        &action("queues"),
        &[
            "整理队列有 1 条正在整理（状态 running）",
            "整理队列有 1 条等人工复核（状态 manual_review）",
            "下载确认队列有 1 条",
            "订阅搜索队列有 1 条等着搜索",
            "订阅搜索队列有 1 条正在搜索",
            "后台消息队列有 1 条等着处理",
            "后台消息队列有 1 条正在处理",
            "后台消息队列有 1 条多次失败",
            "后台消息队列有 1 条检查工具不认识的状态（状态 strange）",
        ],
    );
    assert_eq!(
        item(&report, "queues")["summary"],
        "整理 2 条未完成，下载确认 1 条未完成，订阅搜索 2 条未完成，后台消息 4 条未完成"
    );
    assert_contains(&action("keys"), &[".credential_key"]);
    assert_contains(&texts(&report, "keys", "info"), &["SECRET_KEY 已经固定"]);
    assert_contains(
        &action("words"),
        &[
            r"自定义识别词第 1 条「(?a)\d+ => x」",
            "自定义识别词第 2 条",
            "自定义识别词第 3 条",
            "自定义识别词第 4 条",
            "自定义识别词第 5 条",
            "自定义制作组第 1 条",
            "自定义占位符第 1 条",
            "整理屏蔽词第 1 条",
            "」第 2 季自带的识别词第 2 条",
        ],
    );
    assert!(!action("words").contains("自定义识别词第 7 条"));
    assert_contains(
        &texts(&report, "words", "review"),
        &["自定义识别词第 6 条", "不存在的括号 1"],
    );
    assert_contains(
        &action("rules"),
        &[
            "自定义规则「甲」的包含条件",
            "大小范围",
            "发布时间",
            "最少做种人数",
            "规则组第 1 组",
            "的包含条件",
            "的排除条件",
        ],
    );
    assert_contains(
        &action("templates"),
        &[
            "电影命名模板：用了 '…' % 变量",
            "电视剧命名模板：用了 Rust 版没有的过滤器",
            "通知模板「入库成功」：用了 Rust 版没有的过滤器 nofilter",
            "通知模板「开始下载」：不是有效的模板",
        ],
    );
    assert_contains(
        &action("removed"),
        &[
            "类型 slack",
            "类型 plex",
            "类型 transmission",
            "类型 alist",
            "的下载目录放在存储 alist 上",
            "这些插件切换后不可用：SomePlugin",
            "刚切换时不可用：AIRecognizerEnhancer",
            "已经去掉的来源 bangumi",
            "GitHub 授权登录",
        ],
    );
    assert_contains(
        &texts(&report, "removed", "info"),
        &[
            "类型 vocechat）在 Rust 版里不可用（没有启用）",
            "类型 rclone）在 Rust 版里不可用（没有启用）",
            "bangumi",
            "redis",
            "切换后可用，设置与数据直接沿用：AutoSignIn、DownloadSiteTag、DownloaderHelper、EpisodeGroupMeta、RemoteIdentifiers、SiteStatistic、SubscribeGroup、USyncIdentifiers",
            "插件 SiteRefresh（站点自动更新）已经去掉",
        ],
    );
}

/// 内置浏览器去掉以后（#118）：还开着浏览器仿真的站点与还在自动登录的账号，切换前请人看一眼；账号密码不显示。
#[tokio::test]
async fn sites_that_relied_on_the_browser_are_listed() {
    let role = Role::create().await;
    let db = python_database("pcbrowser").await;
    role.grant(&db, "SELECT").await;
    let mut conn = db.connect().await;
    exec(
        &mut conn,
        "INSERT INTO public.site (name, domain, url, render) VALUES ('甲站', 'a.example', 'https://a.example/', 1), \
         ('乙站', 'b.example', 'https://b.example/', 0), ('丙站', 'c.example', 'https://c.example/', NULL), \
         ('丁站', 'd.example', 'https://d.example/', 1)",
    )
    .await;
    let accounts = format!(
        "a.example|{}|{}\n\n  \nb.example|{}|{}|{}\n",
        secret(1),
        secret(2),
        secret(3),
        secret(4),
        secret(5)
    );
    let refresh = async |enabled: bool, switched_on: bool, siteconf: &str| {
        let mut conn = db.connect().await;
        let config = json!({"enabled": switched_on, "notify": true, "siteconf": siteconf});
        sqlx::query("DELETE FROM public.plugininstance")
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO public.plugininstance (instance_id, source_plugin_id, is_enabled, config_data, \
             created_at, updated_at) VALUES ('SiteRefresh', 'SiteRefresh', $1, $2, '', '')",
        )
        .bind(enabled)
        .bind(config)
        .execute(&mut conn)
        .await
        .unwrap();
    };
    let review = |settings: &str, label: &str| {
        let mut site = Site::new(label, settings);
        site.connect(&db, &role);
        assert_no_secret(&site.run(&[]));
        let (_, report) = site.json();
        assert_eq!(
            item(&report, "removed")["findings"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|finding| finding["level"] == "action")
                .count(),
            0,
            "{report:#}"
        );
        texts(&report, "removed", "review")
    };

    refresh(true, true, &accounts).await;
    let shown = review(
        "BROWSER_EMULATION=flaresolverr\nFLARESOLVERR_URL=\n",
        "browser1",
    );
    assert_contains(
        &shown,
        &["「甲站」、「丁站」", "填了 2 行账号", "不会再自动登录"],
    );
    assert!(
        !shown.contains("乙站") && !shown.contains("丙站"),
        "{shown}"
    );

    // 填了地址就能打开，与仿真方式无关。
    let shown = review(
        "BROWSER_EMULATION=cloakbrowser\nFLARESOLVERR_URL=http://solver.example:8191\n",
        "browser2",
    );
    assert!(
        !shown.contains("甲站") && shown.contains("填了 2 行账号"),
        "{shown}"
    );

    // 插件停用、开关没开或没有账号时不提醒。
    for (index, (enabled, switched_on, siteconf)) in [
        (false, true, accounts.as_str()),
        (true, false, &accounts),
        (true, true, " \n"),
    ]
    .into_iter()
    .enumerate()
    {
        refresh(enabled, switched_on, siteconf).await;
        let shown = review(
            "FLARESOLVERR_URL=http://solver.example:8191\n",
            &format!("browser3{index}"),
        );
        assert_eq!(shown, "");
    }
}

#[tokio::test]
async fn an_unreachable_database_is_never_a_pass() {
    let mut site = Site::new("offline", &secret_settings());
    // 端口绑定后立刻放开，没有程序在听。
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    site.set("DB_POSTGRESQL_HOST", "127.0.0.1")
        .set("DB_POSTGRESQL_PORT", &port.to_string())
        .set("DB_POSTGRESQL_PASSWORD", &secret(60));
    let check = |site: &Site, expected: &str| {
        let text = site.run(&[]);
        assert_no_secret(&text);
        assert_eq!((text.code, text.errors.as_str()), (2, ""), "{}", text.text);
        assert_contains(&text.text, &["检查没有全部完成"]);
        let (code, report) = site.json();
        assert_eq!(code, 2);
        assert_contains(&texts(&report, "database", "unknown"), &[expected]);
        for id in ["database", "queues", "words", "rules", "removed", "storage"] {
            assert_ne!(item(&report, id)["status"], "pass", "{id}");
        }
        assert_contains(
            &texts(&report, "templates", "unknown"),
            &["没能读到通知模板"],
        );
    };
    check(&site, "连不上数据库：网络连接失败");

    // 数据库自己返回的错误里带着库名和用户名。
    let role = Role::create().await;
    let options = test_db::admin_options();
    site.set("DB_POSTGRESQL_HOST", options.get_host())
        .set("DB_POSTGRESQL_PORT", &options.get_port().to_string())
        .set("DB_POSTGRESQL_USERNAME", &role.name)
        .set("DB_POSTGRESQL_DATABASE", &secret(61));
    check(&site, "库不存在（错误代码 3D000）");
    // 连接参数里夹带的口令写错位置时，解析错误不能带出原文。
    site.set(
        "DB_CONNECT_ARGS",
        &format!("{{\"sslmode\": \"{}\"}}", secret(62)),
    );
    let output = site.run(&[]);
    assert_no_secret(&output);
    assert_eq!(output.code, 2);
}

#[tokio::test]
async fn wrong_databases_are_explained() {
    let role = Role::create().await;
    let db = TestDb::create("pcwrong").await;
    let mut site = Site::new("wrong", "");
    site.connect(&db, &role);
    let (code, report) = site.json();
    assert_eq!(code, 2);
    assert_contains(&texts(&report, "database", "action"), &["空库"]);
    assert_eq!(item(&report, "queues")["status"], "unknown");

    let mut conn = db.connect().await;
    conn.execute(sqlx::raw_sql(BASELINE_SQL)).await.unwrap();
    exec(
        &mut conn,
        "INSERT INTO public.alembic_version VALUES ('c3e8b5a1d942')",
    )
    .await;
    exec(&mut conn, "DROP TABLE public.outboxmessage").await;
    role.grant(&db, "SELECT").await;
    let (code, report) = site.json();
    assert_eq!(code, 2);
    assert_contains(
        &texts(&report, "database", "action"),
        &[
            "c3e8b5a1d942",
            baseline_revision(),
            "缺少 1 张表：outboxmessage",
        ],
    );
    assert_contains(
        &texts(&report, "queues", "unknown"),
        &["后台消息队列没能查到：表不存在"],
    );
}

/// 版本号对得上还不够：缺列、类型或可空性不同都要指出来；多出来的列只有挡住写入时才算问题。
#[tokio::test]
async fn structure_differences_are_listed() {
    let role = Role::create().await;
    let db = python_database("pccolumns").await;
    let mut site = Site::new("columns", "");
    site.connect(&db, &role);
    role.grant(&db, "SELECT").await;
    let (_, report) = site.json();
    assert_eq!(item(&report, "database")["status"], "pass");
    assert_contains(
        &texts(&report, "database", "info"),
        &[
            "类型和可空性都对",
            "官方版没有表 transferaiqueue、列 mcpapikey.operations，Rust 版第一次启动时会自动补上",
        ],
    );

    let mut conn = db.connect().await;
    for sql in [
        "ALTER TABLE public.site DROP COLUMN rss",
        "ALTER TABLE public.subscribe ALTER COLUMN name TYPE text",
        "ALTER TABLE public.downloadpending ALTER COLUMN target_key DROP NOT NULL",
        "ALTER TABLE public.message ADD COLUMN must integer NOT NULL",
        "ALTER TABLE public.message ADD COLUMN spare text",
        "ALTER TABLE public.message ADD COLUMN filled integer NOT NULL DEFAULT 0",
    ] {
        exec(&mut conn, sql).await;
    }
    let (code, report) = site.json();
    assert_eq!(code, 1);
    assert_contains(
        &texts(&report, "database", "action"),
        &[
            "有 4 列和 Rust 版要求的结构不同",
            "缺少 site.rss",
            "subscribe.name 的类型是 text，应为 character varying",
            "downloadpending.target_key 是可空，应为不可空",
            "message.must 是多出来的，不可空又没有默认值",
        ],
    );
    assert_contains(
        &texts(&report, "database", "info"),
        &["多出来的列，Rust 版不使用，原样保留：message.filled、message.spare"],
    );
}

/// 官方版独有的功能：音乐与「关键词」分类条件。
#[tokio::test]
async fn official_only_features_are_listed() {
    let role = Role::create().await;
    let db = python_database("pcofficial").await;
    let mut site = Site::new("official", "");
    let mut conn = db.connect().await;
    exec(
        &mut conn,
        "INSERT INTO public.subscribe (name, type, state) VALUES ('甲', '音乐', 'R'), ('乙', '电影', 'R')",
    )
    .await;
    let media = site.root.join("media").display().to_string();
    let directory = |kind: &str| {
        json!({"name": kind, "storage": "local", "media_type": kind,
               "download_path": media, "library_path": media, "library_storage": "local"})
    };
    save(
        &mut conn,
        "Directories",
        &json!([directory("电影"), directory("音乐")]),
    )
    .await;
    let category = |id: &str, field: &str| {
        json!({"id": id, "name": id, "kind": "category", "media_types": ["电影"],
               "when": {"all": [{"field": field, "operator": "exists", "value": null}]},
               "target": {"category_id": null, "labels": []}})
    };
    save(
        &mut conn,
        "MediaClassificationPolicy",
        &json!({"active": {"rules": [category("一", "media.keywords"), category("二", "media.title")]}}),
    )
    .await;
    role.grant(&db, "SELECT").await;
    site.connect(&db, &role);
    let (_, report) = site.json();
    assert_contains(
        &texts(&report, "removed", "action"),
        &[
            "音乐订阅 1 条、音乐目录 1 条",
            "有 1 条分类规则用了「关键词」条件",
        ],
    );
}

#[test]
fn sqlite_and_broken_settings_stop_early() {
    let mut site = Site::new("sqlite", "");
    site.set("DB_TYPE", "sqlite");
    let files = site.snapshot();
    let (code, report) = site.json();
    assert_eq!(code, 2);
    assert_contains(&texts(&report, "config", "action"), &["不支持 SQLite"]);
    let items = report["items"].as_array().unwrap();
    assert_eq!(items.len(), 9);
    assert!(items[1..].iter().all(|item| item["status"] == "unknown"));

    site.set("DB_TYPE", "").set("DB_CONNECT_ARGS", &secret(70));
    let output = site.run(&[]);
    assert_no_secret(&output);
    assert_eq!(output.code, 2);
    assert_contains(
        &output.text,
        &["DB_CONNECT_ARGS 的值不是正确的 JSON（写在环境变量里）"],
    );
    assert_eq!(site.snapshot(), files);
}

#[test]
fn usage_is_explained() {
    let site = Site::new("usage", "");
    let help = site.run(&["--help"]);
    assert_eq!((help.code, help.errors.as_str()), (0, ""));
    assert_contains(&help.text, &["只读", "--json", "  0  ", "  1  ", "  2  "]);
    let wrong = site.run(&["--fix"]);
    assert_eq!((wrong.code, wrong.text.as_str()), (2, ""));
    assert_contains(&wrong.errors, &["用法"]);
}
