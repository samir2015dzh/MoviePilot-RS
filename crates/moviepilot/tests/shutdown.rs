//! 停止信号的整体测试：直接运行程序并发信号，核对收尾、在途任务与退出码（工单 #108）。
//!
//! 需要 `MOVIEPILOT_TEST_PG_URL`。站点资源辅助进程不启动，webhook 接收方与卡住的数据库都是本机替身。

#[path = "../../mp-db/tests/support/mod.rs"]
mod test_db;

use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use sqlx::{ConnectOptions as _, Connection as _};
use test_db::TestDb;

/// 等待外部条件的上限；机器忙时启动可能要十几秒。
const PATIENCE: Duration = Duration::from_mins(1);
/// 收到信号后故意让在途任务继续的时间。
const HOLD: Duration = Duration::from_secs(2);

/// 运行中的程序；没有正常退出时离开作用域会被杀掉。
struct App {
    child: Child,
    port: u16,
    root: PathBuf,
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// 本机的空闲端口。
fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let begun = Instant::now();
    while !done() {
        assert!(begun.elapsed() < PATIENCE, "没有等到：{what}");
        thread::sleep(Duration::from_millis(50));
    }
}

impl App {
    fn spawn(label: &str, database: (&str, u16, &TestDb), extra: &[(&str, &str)]) -> Self {
        let root = std::env::temp_dir().join(format!("mp-shutdown-{}-{label}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("config")).unwrap();
        let (host, db_port, db) = database;
        let options = db.options();
        let url = options.to_url_lossy();
        let port = free_port();
        let child = Command::new(env!("CARGO_BIN_EXE_moviepilot"))
            .env_clear()
            .env("HOME", &root)
            .env("CONFIG_DIR", root.join("config"))
            .env("MOVIEPILOT_SECRETS_DIR", "off")
            .env("SITEBRIDGE_PYTHON", root.join("no-python"))
            .env("HOST", "127.0.0.1")
            .env("PORT", port.to_string())
            .env("DB_POSTGRESQL_HOST", host)
            .env("DB_POSTGRESQL_PORT", db_port.to_string())
            .env("DB_POSTGRESQL_DATABASE", db.name())
            .env("DB_POSTGRESQL_USERNAME", options.get_username())
            .env("DB_POSTGRESQL_PASSWORD", url.password().unwrap_or_default())
            .envs(extra.iter().copied())
            .current_dir(&root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self { child, port, root }
    }

    fn start(label: &str, db: &TestDb, extra: &[(&str, &str)]) -> Self {
        let options = db.options();
        let mut app = Self::spawn(label, (options.get_host(), options.get_port(), db), extra);
        wait_until("服务就绪", || {
            if let Some(status) = app.child.try_wait().unwrap() {
                panic!("启动时退出：{status}\n{}", app.log());
            }
            app.ready()
        });
        app
    }

    fn signal(&self, signal: Signal) {
        let pid = Pid::from_raw(i32::try_from(self.child.id()).unwrap()).unwrap();
        kill_process(pid, signal).unwrap();
    }

    fn connect(&self) -> std::io::Result<TcpStream> {
        let stream = TcpStream::connect(("127.0.0.1", self.port))?;
        stream.set_read_timeout(Some(PATIENCE))?;
        Ok(stream)
    }

    fn ready(&self) -> bool {
        let Ok(mut stream) = self.connect() else {
            return false;
        };
        let request = "GET /health/ready HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
        let mut answer = String::new();
        stream.write_all(request.as_bytes()).is_ok()
            && stream.read_to_string(&mut answer).is_ok()
            && answer.starts_with("HTTP/1.1 200")
    }

    fn log(&self) -> String {
        fs::read_to_string(self.root.join("config/logs/moviepilot.log")).unwrap_or_default()
    }

    /// 等到日志里出现某段文字。
    fn logged(&self, text: &str) {
        wait_until(text, || self.log().contains(text));
    }

    fn wait(&mut self) -> ExitStatus {
        let begun = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(begun.elapsed() < PATIENCE, "没有退出\n{}", self.log());
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// 建好结构的库，并留一条待投递的 webhook；程序一启动就会投递。
async fn database_with_webhook(label: &str) -> TestDb {
    let db = TestDb::create(label).await;
    let pool = db.pool().await;
    mp_db::prepare_database(&pool).await.unwrap();
    let payload = json!({"event": "transfer.failed", "delivery_id": "d-1", "data": {"n": 1}});
    sqlx::query(
        "INSERT INTO outboxmessage (event_key, topic, payload_version, payload, status, attempt, \
         next_retry_at, created_at) VALUES ('webhook:t108', 'webhook.delivery', 1, $1::json, 'pending', \
         0, '2026-01-01T00:00:00.000000Z', '2026-01-01T00:00:00.000000Z')",
    )
    .bind(payload)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    db
}

/// 消息的状态与投递次数。
async fn delivery(db: &TestDb) -> (String, i32) {
    let mut conn = db.connect().await;
    let row = sqlx::query_as("SELECT status, attempt FROM outboxmessage")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();
    row
}

/// 读完一个请求（按 `Content-Length`），返回正文。
fn read_request(stream: &TcpStream) -> Value {
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let line = line.trim_end().to_lowercase();
        if let Some(value) = line.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
        if line.is_empty() {
            break;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// 信号到达时，正在投递的后台消息与正在上传的请求都要做完，然后以 0 退出。
async fn finishes_what_it_started(label: &str, signals: &[Signal]) {
    let db = database_with_webhook(label).await;
    let receiver = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/hook", receiver.local_addr().unwrap());
    let mut app = App::start(label, &db, &[("TRANSFER_WEBHOOK_URL", &url)]);

    // 后台消息已经发出，接收方还没有答复
    let (mut hook, _) = receiver.accept().unwrap();
    assert_eq!(read_request(&hook)["delivery_id"], "d-1");
    // 请求只到了一半
    let body = json!({"username": "nobody", "password": "Wr0ng-pass"}).to_string();
    let (first, rest) = body.split_at(10);
    let mut request = app.connect().unwrap();
    write!(
        request,
        "POST /api/v1/login/initialization HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{first}",
        body.len()
    )
    .unwrap();
    thread::sleep(Duration::from_millis(500));

    for signal in signals {
        app.signal(*signal);
        app.logged("开始停机");
    }
    thread::sleep(HOLD);
    assert!(app.child.try_wait().unwrap().is_none(), "没有等在途任务");
    assert!(app.connect().is_err(), "停机开始后仍接受新连接");
    if signals.len() > 1 {
        app.logged("忽略再次收到的");
    }

    // 缺字段的请求得到正常答复，而不是断开
    request.write_all(rest.as_bytes()).unwrap();
    let mut answer = String::new();
    request.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 422"), "{answer}");
    hook.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
        .unwrap();
    drop(hook);

    assert_eq!(app.wait().code(), Some(0), "{}", app.log());
    assert!(app.log().contains("停机完成"));
    assert_eq!(delivery(&db).await, ("completed".to_owned(), 1));
    receiver.set_nonblocking(true).unwrap();
    assert!(receiver.accept().is_err(), "同一条消息投递了两次");
}

/// `docker stop` 与 systemd 发的信号。
#[tokio::test]
async fn sigterm_finishes_in_flight_work() {
    finishes_what_it_started("term", &[Signal::TERM]).await;
}

/// 终端 Ctrl+C。
#[tokio::test]
async fn sigint_finishes_in_flight_work() {
    finishes_what_it_started("int", &[Signal::INT]).await;
}

/// 停机中再次收到信号：不缩短等待，也不改变退出码。
#[tokio::test]
async fn repeated_signals_do_not_cut_the_shutdown_short() {
    let signals = [Signal::TERM, Signal::TERM, Signal::INT];
    finishes_what_it_started("twice", &signals).await;
}

/// 数据库连得上却不答复时，停止信号不必等连接超时。
#[tokio::test]
async fn sigterm_while_waiting_for_the_database() {
    let db = TestDb::create("stuck").await;
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = silent.local_addr().unwrap().port();
    let mut app = App::spawn("stuck", ("127.0.0.1", port, &db), &[]);
    let (_held, _) = silent.accept().unwrap();
    let begun = Instant::now();
    app.signal(Signal::TERM);
    assert_eq!(app.wait().code(), Some(0), "{}", app.log());
    assert!(begun.elapsed() < Duration::from_secs(15), "等了连接超时");
    app.logged("放弃启动");
}
