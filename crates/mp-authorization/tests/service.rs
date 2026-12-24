//! 渠道授权在临时库上的并发、限次与时效；与 Python 的逐步对拍见 `crates/mp-api/tests/user_http.rs`。
//!
//! 需要环境变量 `MOVIEPILOT_TEST_PG_URL`（见 `crates/mp-db/tests/support`）。

#[path = "../../mp-db/tests/support/mod.rs"]
mod support;

use std::sync::{Arc, Mutex};

use jiff::{SignedDuration, Timestamp};
use mp_auth::throttle::LoginThrottle;
use mp_auth::users;
use mp_authorization::{AuthorizationError, ChannelAuthorization, Member, MemberChange};
use mp_runtime::clock::ManualClock;
use serde_json::json;
use sqlx::PgPool;
use support::TestDb;

const TG: &str = "Telegram";

struct Fixture {
    service: Arc<ChannelAuthorization>,
    pool: PgPool,
    clock: Arc<ManualClock>,
    /// 限次器的单调秒数。
    ticks: Arc<Mutex<f64>>,
    _db: TestDb,
}

impl Fixture {
    async fn new(label: &str) -> Self {
        let db = TestDb::create(label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.unwrap();
        for (id, name, superuser) in [(1, "admin", true), (2, "alice", false), (3, "bob", false)] {
            sqlx::query(
                "INSERT INTO \"user\" (id, name, account_type, hashed_password, is_active, is_superuser, is_otp, \
                 permissions, notification_identity) OVERRIDING SYSTEM VALUE \
                 VALUES ($1, $2, 'local', 'hash', TRUE, $3, FALSE, '{\"search\": true}', 'identity-' || $2)",
            )
            .bind(id)
            .bind(name)
            .bind(superuser)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query("SELECT setval(pg_get_serial_sequence('\"user\"', 'id'), 10)")
            .execute(&pool)
            .await
            .unwrap();
        let channels = json!([
            {"id": "tg-a", "name": "A", "type": "telegram", "enabled": true},
            {"id": "tg-b", "name": "B", "type": "telegram", "enabled": true},
        ]);
        sqlx::query("INSERT INTO systemconfig (key, value) VALUES ('Notifications', $1::json)")
            .bind(channels.to_string())
            .execute(&pool)
            .await
            .unwrap();
        let clock = Arc::new(ManualClock::new(
            Timestamp::from_second(1_772_716_029).unwrap(),
        ));
        let ticks = Arc::new(Mutex::new(1000.0));
        let now = Arc::clone(&ticks);
        let throttle = LoginThrottle::with_clock(100, move || *now.lock().unwrap());
        let service =
            ChannelAuthorization::new(pool.clone(), clock.clone()).with_throttle(throttle);
        Self {
            service: Arc::new(service),
            pool,
            clock,
            ticks,
            _db: db,
        }
    }

    async fn count(&self, table: &str) -> i64 {
        let sql = format!("SELECT count(*) FROM {table}");
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn code(&self, user_id: i64) -> String {
        self.service.create_binding(user_id).await.unwrap().code
    }

    async fn bind(&self, sender: &str, code: &str) -> Result<Member, AuthorizationError> {
        self.service.bind(TG, "A", sender, "昵称", code).await
    }
}

fn message<T: std::fmt::Debug>(result: Result<T, AuthorizationError>) -> String {
    result.unwrap_err().to_string()
}

const INVALID: &str = "关联码无效、已使用或已过期，请在 MoviePilot 中重新生成";

/// 同一发送者并发申请只登记一次，也不留下多余的内部账号。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_requests_register_once() {
    let f = Fixture::new("authz_request").await;
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let service = Arc::clone(&f.service);
        tasks.spawn(async move { service.request(TG, "A", "42", "x").await.unwrap().id });
    }
    let ids = tasks.join_all().await;
    assert!(ids.iter().all(|id| *id == ids[0]));
    assert_eq!(f.count("channelauthorization").await, 1);
    assert_eq!(f.count("\"user\"").await, 4);
}

/// 一个关联码被多个发送者同时提交时只有一个成功。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_code_links_one_sender_only() {
    let f = Fixture::new("authz_once").await;
    let code = f.code(2).await;
    // 两个服务实例没有共用的进程内锁，只靠数据库保证一次性。
    let other = Arc::new(ChannelAuthorization::new(f.pool.clone(), f.clock.clone()));
    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..6 {
        let service = Arc::clone(if index % 2 == 0 { &f.service } else { &other });
        let code = code.clone();
        tasks.spawn(async move {
            service
                .bind(TG, "A", &format!("sender-{index}"), "x", &code)
                .await
        });
    }
    let results = tasks.join_all().await;
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    for error in results.into_iter().filter_map(Result::err) {
        assert_eq!(error.to_string(), INVALID);
    }
    assert_eq!(f.count("channelbinding").await, 0);
}

/// 关联码五分钟内有效，到期的那一刻起不再接受；重新生成后旧码作废。
#[tokio::test]
async fn codes_expire_and_are_replaced() {
    let f = Fixture::new("authz_expire").await;
    let binding = f.service.create_binding(2).await.unwrap();
    assert!((binding.expires_at - 1_772_716_329.0).abs() < 1e-6);
    assert_eq!(binding.code.len(), 24);
    f.clock.advance(SignedDuration::from_secs(300));
    assert_eq!(message(f.bind("1", &binding.code).await), INVALID);
    let old = f.code(2).await;
    let new = f.code(2).await;
    assert_eq!(message(f.bind("1", &old).await), INVALID);
    f.clock.advance(SignedDuration::from_secs(299));
    let member = f.bind("1", &new).await.unwrap();
    assert_eq!(member.linked_username.as_deref(), Some("alice"));
    assert_eq!(member.status, "pending", "关联不等于批准");
}

/// 连续五次无效后锁定，锁定期间正确的码也不处理、不消耗；按发送者分别计数，成功后清零。
#[tokio::test]
async fn invalid_codes_are_limited_per_sender() {
    let f = Fixture::new("authz_limit").await;
    let code = f.code(2).await;
    for _ in 0..5 {
        assert_eq!(message(f.bind("1", "guess").await), INVALID);
    }
    assert!(matches!(
        f.bind("1", &code).await,
        Err(AuthorizationError::Throttled(30))
    ));
    assert_eq!(f.count("channelbinding").await, 1);
    // 其他发送者与同一编号在其他实例里的发送者不受影响。
    assert_eq!(message(f.bind("2", "guess").await), INVALID);
    let elsewhere = f.service.bind(TG, "B", "1", "x", "guess").await;
    assert_eq!(message(elsewhere), INVALID);
    *f.ticks.lock().unwrap() += 30.0;
    assert_eq!(message(f.bind("1", "guess").await), INVALID);
    assert!(matches!(
        f.bind("1", &code).await,
        Err(AuthorizationError::Throttled(60))
    ));
    *f.ticks.lock().unwrap() += 60.0;
    f.bind("1", &code).await.unwrap();
    for _ in 0..4 {
        assert_eq!(message(f.bind("1", "guess").await), INVALID);
    }
    let code = f.code(2).await;
    f.bind("1", &code).await.unwrap();
}

/// 改密码、停用、降权或删除账号都作废它还没有使用的关联码；只改资料不影响。
#[tokio::test]
async fn account_changes_revoke_unused_codes() {
    let f = Fixture::new("authz_revoke").await;
    let code = f.code(2).await;
    users::update_user(&f.pool, 2, |user| user.email = Some("a@example.com".into()))
        .await
        .unwrap();
    f.bind("1", &code).await.unwrap();
    for change in [
        (|user| user.hashed_password = Some("other".into())) as fn(&mut mp_auth::store::UserRecord),
        |user| user.is_superuser = true,
        |user| user.is_superuser = false,
        |user| user.is_active = false,
    ] {
        f.code(2).await;
        users::update_user(&f.pool, 2, change).await.unwrap();
        assert_eq!(f.count("channelbinding").await, 0);
    }
    f.code(3).await;
    assert!(users::delete_user(&f.pool, 3).await.unwrap());
    assert_eq!(f.count("channelbinding").await, 0);
}

/// 改密码与兑换并发时，兑换要么在改密码之前完成，要么因码已作废而失败，不会死锁。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn binding_races_with_password_changes() {
    let f = Fixture::new("authz_race").await;
    for round in 0..20 {
        let code = f.code(2).await;
        let sender = format!("sender-{round}");
        let (bound, changed) = tokio::join!(
            f.bind(&sender, &code),
            users::update_user(&f.pool, 2, |user| {
                user.hashed_password = Some(format!("hash-{round}"));
            })
        );
        assert!(changed.unwrap().is_some());
        if let Err(error) = bound {
            assert_eq!(error.to_string(), INVALID);
        }
        assert_eq!(f.count("channelbinding").await, 0);
    }
}

/// 关联账号停用、降权后，成员的权限随之收回，恢复后重新按当前权限计算。
#[tokio::test]
async fn linked_account_limits_the_member() {
    let f = Fixture::new("authz_linked").await;
    let code = f.code(2).await;
    let member = f.bind("1", &code).await.unwrap();
    let approve = MemberChange {
        status: "approved".into(),
        role: "admin".into(),
        scopes: Vec::new(),
    };
    f.service.update(&member.id, &approve, 1).await.unwrap();
    let admin = async || {
        f.service
            .principal(&member.id, None)
            .await
            .map(|principal| principal.user.is_superuser)
    };
    assert!(!admin().await.unwrap(), "关联普通账号的成员不能成为管理员");
    let set = async |change: fn(&mut mp_auth::store::UserRecord)| {
        users::update_user(&f.pool, 2, change).await.unwrap();
    };
    set(|user| user.is_superuser = true).await;
    assert!(admin().await.unwrap());
    set(|user| user.is_superuser = false).await;
    assert!(!admin().await.unwrap());
    set(|user| user.is_active = false).await;
    assert_eq!(message(admin().await), "渠道成员关联的账号不存在或已停用");
}

/// 官方版授予的能力（`agent_chat`）改动后还在，但不能凭空加上。
#[tokio::test]
async fn official_scopes_are_kept_not_granted() {
    let f = Fixture::new("authz_scopes").await;
    let code = f.code(2).await;
    let member = f.bind("1", &code).await.unwrap();
    let change = |scopes: &[&str]| MemberChange {
        status: "approved".into(),
        role: "member".into(),
        scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
    };
    let refused = f
        .service
        .update(&member.id, &change(&["agent_chat"]), 1)
        .await;
    assert_eq!(message(refused), "包含未知的授权能力");
    sqlx::query("UPDATE channelauthorization SET scopes = '[\"agent_chat\", \"search\"]'")
        .execute(&f.pool)
        .await
        .unwrap();
    f.service
        .update(&member.id, &change(&["download"]), 1)
        .await
        .unwrap();
    let (scopes, aliases): (serde_json::Value, serde_json::Value) =
        sqlx::query_as("SELECT scopes, aliases FROM channelauthorization")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(scopes, json!(["agent_chat", "download"]));
    assert_eq!(aliases, json!([]));
}
