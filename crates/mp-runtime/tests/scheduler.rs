//! 调度器行为测试：可控时钟推进，不真实等待计划时间。

#![allow(clippy::too_many_lines)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use mp_runtime::clock::{Clock, ManualClock};
use mp_runtime::event::{EventBus, EventHandler, EventType};
use mp_runtime::progress::ProgressStore;
use mp_runtime::scheduler::{
    CatalogEntry, CronTrigger, JobFailure, JobFn, JobSchedule, JobSpec, Lifecycle, Scheduler,
    SchedulerConfig, SchedulerError,
};
use serde_json::{Map, Value, json};

fn config() -> SchedulerConfig {
    SchedulerConfig {
        timezone: TimeZone::get("Asia/Shanghai").unwrap(),
        workers: 4,
        dev: false,
        default_job_timeout: 3600,
    }
}

fn setup(
    entries: impl Fn() -> Vec<CatalogEntry> + Send + Sync + 'static,
) -> (Scheduler, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new("2026-12-07T00:00:00Z".parse().unwrap()));
    let scheduler = Scheduler::new(config(), clock.clone(), ProgressStore::new());
    scheduler.add_catalog(Arc::new(move |_| entries()));
    (scheduler, clock)
}

async fn wait_until(mut cond: impl FnMut() -> bool) {
    for _ in 0..500 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("条件在 5 秒内未满足");
}

fn counting(counter: &Arc<AtomicUsize>) -> JobFn {
    let counter = counter.clone();
    JobFn::blocking(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok(())
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn interval_job_runs_now_and_coalesces_missed_runs() {
    let counter = Arc::new(AtomicUsize::new(0));
    let job_counter = counter.clone();
    let (scheduler, clock) = setup(move || {
        vec![CatalogEntry::scheduled(
            JobSpec::new(
                "outbox_dispatch",
                "重试未完成的后台处理",
                counting(&job_counter),
                "outbox",
            ),
            JobSchedule::Interval {
                every: SignedDuration::from_secs(30),
                run_now: true,
            },
        )]
    });
    scheduler.init().await.unwrap();
    assert_eq!(scheduler.lifecycle(), Lifecycle::Running);
    scheduler.process_due();
    wait_until(|| counter.load(Ordering::SeqCst) == 1).await;
    let start: Timestamp = "2026-12-07T00:00:00Z".parse().unwrap();
    assert_eq!(
        scheduler.next_run_time("outbox_dispatch"),
        Some(start + SignedDuration::from_secs(30))
    );
    wait_until(|| {
        scheduler
            .get_progress("outbox_dispatch")
            .is_some_and(|p| p.status.as_deref() == Some("success"))
    })
    .await;

    // 错过 5 轮：合并成一次执行，下次时间从最后一个错过的触发点往后排。
    clock.advance(SignedDuration::from_secs(155));
    scheduler.process_due();
    wait_until(|| counter.load(Ordering::SeqCst) == 2).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(counter.load(Ordering::SeqCst), 2);
    assert_eq!(
        scheduler.next_run_time("outbox_dispatch"),
        Some(start + SignedDuration::from_secs(180))
    );

    let list = scheduler.list();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id.as_deref(), Some("outbox_dispatch"));
    assert_eq!(list[0].provider.as_deref(), Some("[系统]"));
    assert_eq!(list[0].next_run.as_deref(), Some("25秒"));
    scheduler.stop().await;
    assert_eq!(scheduler.lifecycle(), Lifecycle::Stopped);
    assert!(scheduler.list().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn interval_job_can_delay_first_run() {
    let counter = Arc::new(AtomicUsize::new(0));
    let job_counter = counter.clone();
    let (scheduler, clock) = setup(move || {
        vec![CatalogEntry::scheduled(
            JobSpec::new("sync", "同步", counting(&job_counter), "test"),
            JobSchedule::IntervalAfter {
                every: SignedDuration::from_mins(60),
                first_after: SignedDuration::from_mins(5),
            },
        )]
    });
    scheduler.init().await.unwrap();
    clock.advance(SignedDuration::from_secs(299));
    scheduler.process_due();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(counter.load(Ordering::SeqCst), 0);
    clock.advance(SignedDuration::from_secs(1));
    scheduler.process_due();
    wait_until(|| counter.load(Ordering::SeqCst) == 1).await;
    // 之后从首次执行的时刻起按间隔推进。
    clock.advance(SignedDuration::from_secs(3599));
    scheduler.process_due();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(counter.load(Ordering::SeqCst), 1);
    clock.advance(SignedDuration::from_secs(1));
    scheduler.process_due();
    wait_until(|| counter.load(Ordering::SeqCst) == 2).await;
    scheduler.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn running_instance_blocks_next_trigger_and_manual_start() {
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
    let counter = Arc::new(AtomicUsize::new(0));
    let job_counter = counter.clone();
    let (scheduler, clock) = setup(move || {
        let counter = job_counter.clone();
        let rx = release_rx.clone();
        vec![CatalogEntry::scheduled(
            JobSpec::new(
                "slow",
                "慢任务",
                JobFn::blocking(move |_| {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let _ = rx.lock().unwrap().recv();
                    Ok(())
                }),
                "test",
            ),
            JobSchedule::Interval {
                every: SignedDuration::from_secs(10),
                run_now: true,
            },
        )]
    });
    scheduler.init().await.unwrap();
    scheduler.process_due();
    wait_until(|| counter.load(Ordering::SeqCst) == 1).await;
    // 运行中：再次到期被 max_instances 跳过，手动触发被重入策略拒绝。
    clock.advance(SignedDuration::from_secs(10));
    scheduler.process_due();
    assert!(!scheduler.start("slow", None).await);
    let progress = scheduler.get_progress("slow").unwrap();
    assert_eq!(progress.status.as_deref(), Some("running"));
    assert_eq!(progress.text.as_deref(), Some("慢任务 开始执行 ..."));
    assert_eq!(scheduler.list()[0].status.as_deref(), Some("正在运行"));
    release_tx.send(()).unwrap();
    wait_until(|| {
        scheduler
            .get_progress("slow")
            .is_some_and(|p| p.status.as_deref() == Some("success"))
    })
    .await;
    assert_eq!(counter.load(Ordering::SeqCst), 1);
    let progress = scheduler.get_progress("slow").unwrap();
    assert_eq!(progress.value, Some(100.0));
    assert_eq!(progress.text.as_deref(), Some("慢任务 执行完成"));
    assert_eq!(progress.enable, Some(false));
    release_tx.send(()).unwrap();
    scheduler.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_timeouts_and_system_error_events() {
    let bus = EventBus::new();
    bus.start();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let sink = seen.clone();
    bus.add_listener(
        EventType::SystemError,
        EventHandler::blocking("collector", move |event| {
            sink.lock().unwrap().push(event.event_data.clone());
            Ok(())
        }),
        None,
    );
    let messages = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let (scheduler, _clock) = setup(|| {
        vec![
            CatalogEntry::unscheduled(
                JobSpec::new(
                    "returns_false",
                    "返回失败",
                    JobFn::blocking(|_| Err(JobFailure::Returned(None))),
                    "test",
                )
                .manual(),
            ),
            CatalogEntry::unscheduled(
                JobSpec::new(
                    "raises",
                    "抛出异常",
                    JobFn::blocking(|_| Err(JobFailure::error("磁盘已满"))),
                    "test",
                )
                .manual(),
            ),
            CatalogEntry::unscheduled(
                JobSpec::new(
                    "too_slow",
                    "超时任务",
                    JobFn::asynchronous(|_| async {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        Ok(())
                    }),
                    "test",
                )
                .with_timeout(Some(1)),
            ),
        ]
    });
    scheduler.set_event_bus(Some(bus.clone()));
    let message_sink = messages.clone();
    scheduler.set_message_sink(Some(Arc::new(move |title: &str, message: &str| {
        message_sink
            .lock()
            .unwrap()
            .push((title.to_owned(), message.to_owned()));
    })));
    scheduler.init().await.unwrap();

    assert!(scheduler.start("returns_false", None).await);
    let progress = scheduler.get_progress("returns_false").unwrap();
    assert_eq!(progress.status.as_deref(), Some("failed"));
    assert_eq!(progress.error.as_deref(), Some("定时任务返回失败"));
    assert_eq!(progress.text.as_deref(), Some("返回失败 执行失败"));
    assert_eq!(progress.value, Some(0.0));

    assert!(scheduler.start("raises", None).await);
    assert_eq!(
        scheduler.get_progress("raises").unwrap().error.as_deref(),
        Some("磁盘已满")
    );

    assert!(scheduler.start("too_slow", None).await);
    wait_until(|| {
        scheduler
            .get_progress("too_slow")
            .is_some_and(|p| p.status.as_deref() == Some("failed"))
    })
    .await;
    assert_eq!(
        scheduler.get_progress("too_slow").unwrap().error.as_deref(),
        Some("任务执行超时（1 秒）")
    );
    wait_until(|| seen.lock().unwrap().len() == 2).await;
    let events = seen.lock().unwrap().clone();
    assert_eq!(
        events[0],
        json!({
            "type": "scheduler",
            "scheduler_id": "raises",
            "scheduler_name": "抛出异常",
            "error": "磁盘已满",
            "traceback": "磁盘已满",
        })
    );
    assert_eq!(events[1]["error"], "任务执行超时（1 秒）");
    assert_eq!(
        messages.lock().unwrap()[0],
        ("抛出异常 执行失败".to_owned(), "磁盘已满".to_owned())
    );

    // 只手动执行的任务出现在列表末尾，没有下次运行时间；未声明 manual 的不出现。
    let list = scheduler.list();
    let ids: Vec<_> = list.iter().map(|i| i.id.clone().unwrap()).collect();
    assert_eq!(ids, ["returns_false", "raises"]);
    assert_eq!(list[0].next_run, None);
    assert_eq!(list[0].status.as_deref(), Some("等待"));
    scheduler.stop().await;
    bus.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_cancels_async_jobs_and_once_jobs_fire_once() {
    let counter = Arc::new(AtomicUsize::new(0));
    let (scheduler, clock) = setup(|| {
        vec![CatalogEntry::unscheduled(JobSpec::new(
            "forever",
            "长任务",
            JobFn::asynchronous(|_| async {
                tokio::time::sleep(Duration::from_hours(1)).await;
                Ok(())
            }),
            "test",
        ))]
    });
    scheduler.init().await.unwrap();
    let mut kwargs = Map::new();
    kwargs.insert("force".into(), json!(true));
    let job_counter = counter.clone();
    assert!(scheduler.add_once_job(
        "DemoPlugin",
        "refresh",
        JobFn::blocking(move |ctx| {
            assert_eq!(ctx.kwargs["force"], json!(true));
            ctx.progress(Some(50.0), Some("半程"), None);
            job_counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }),
        "刷新",
        5.0,
        Some(kwargs),
        Some("演示插件"),
    ));
    assert!(!scheduler.add_once_job(
        "DemoPlugin",
        "a|b",
        JobFn::blocking(|_| Ok(())),
        "无效",
        0.0,
        None,
        None
    ));
    let runtime_id = Scheduler::once_job_id("DemoPlugin", "refresh");
    assert_eq!(runtime_id, "DemoPlugin_once_refresh");
    scheduler.process_due();
    assert_eq!(counter.load(Ordering::SeqCst), 0);
    clock.advance(SignedDuration::from_secs(5));
    scheduler.process_due();
    wait_until(|| counter.load(Ordering::SeqCst) == 1).await;
    assert_eq!(scheduler.next_run_time(&runtime_id), None);
    wait_until(|| {
        scheduler
            .get_progress(&runtime_id)
            .is_some_and(|p| p.status.as_deref() == Some("success"))
    })
    .await;
    assert_eq!(
        scheduler
            .get_progress(&runtime_id)
            .unwrap()
            .provider
            .as_deref(),
        Some("演示插件")
    );

    assert!(scheduler.start("forever", None).await);
    scheduler.stop().await;
    let progress = scheduler.get_progress("forever").unwrap();
    assert_eq!(progress.status.as_deref(), Some("failed"));
    assert_eq!(progress.error.as_deref(), Some("任务已取消"));
    assert!(!scheduler.start("forever", None).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn cron_dev_mode_and_duplicates() {
    let cron =
        CronTrigger::from_crontab("0 3 * * *", TimeZone::get("Asia/Shanghai").unwrap()).unwrap();
    let (scheduler, clock) = setup(move || {
        vec![CatalogEntry::scheduled(
            JobSpec::new("backup", "备份", JobFn::blocking(|_| Ok(())), "database"),
            JobSchedule::Cron(cron.clone()),
        )]
    });
    scheduler.init().await.unwrap();
    assert_eq!(
        scheduler.next_run_time("backup"),
        Some("2026-12-07T19:00:00Z".parse().unwrap())
    );
    assert_eq!(scheduler.list()[0].next_run.as_deref(), Some("19小时"));
    let _ = clock.now();
    scheduler.stop().await;

    let mut dev = config();
    dev.dev = true;
    let dev_scheduler = Scheduler::new(
        dev,
        Arc::new(ManualClock::new(Timestamp::UNIX_EPOCH)),
        ProgressStore::new(),
    );
    dev_scheduler.init().await.unwrap();
    assert_eq!(dev_scheduler.lifecycle(), Lifecycle::Stopped);
    assert!(dev_scheduler.list().is_empty());

    let (dup, _clock) = setup(|| {
        vec![
            CatalogEntry::unscheduled(JobSpec::new("a", "A", JobFn::blocking(|_| Ok(())), "x")),
            CatalogEntry::unscheduled(JobSpec::new("a", "A", JobFn::blocking(|_| Ok(())), "x")),
        ]
    });
    assert_eq!(
        dup.init().await,
        Err(SchedulerError::DuplicateJob("a".into()))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reload_keeps_snapshot_and_bumps_generation() {
    let (scheduler, _clock) = setup(|| {
        vec![CatalogEntry::unscheduled(
            JobSpec::new("manual", "手动", JobFn::blocking(|_| Ok(())), "x").manual(),
        )]
    });
    scheduler.init().await.unwrap();
    assert!(scheduler.start("manual", None).await);
    let before = scheduler.get_progress("manual").unwrap();
    assert_eq!(before.status.as_deref(), Some("success"));
    scheduler.reload(config()).await.unwrap();
    // 新代际：旧进度快照不再归属当前任务。
    let after = scheduler.get_progress("manual").unwrap();
    assert_eq!(after.status.as_deref(), Some("waiting"));
    assert_eq!(after.value, Some(0.0));
    scheduler.stop().await;
}

/// 轮询式计划：到点时带自己的参数，手动启动不带；上一次仍在运行时合并本次，不改动它的进度。
#[tokio::test(flavor = "multi_thread")]
async fn polling_jobs_pass_their_arguments_and_merge_overlaps() {
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let job_seen = Arc::clone(&seen);
    let (scheduler, clock) = setup(move || {
        let (seen, rx) = (Arc::clone(&job_seen), Arc::clone(&release_rx));
        let func = JobFn::blocking(move |ctx| {
            seen.lock().unwrap().push(Value::Object(ctx.kwargs));
            let _ = rx.lock().unwrap().recv();
            Ok(())
        });
        let schedule = JobSchedule::Interval {
            every: SignedDuration::from_mins(1),
            run_now: false,
        };
        let kwargs = Map::from_iter([("scheduled".to_owned(), json!(true))]);
        let spec = JobSpec::new("poll", "轮询", func, "test");
        vec![CatalogEntry::scheduled(spec, schedule).polling(kwargs)]
    });
    scheduler.init().await.unwrap();
    let count = || seen.lock().unwrap().len();
    let finished = || {
        let progress = scheduler.get_progress("poll");
        progress.is_some_and(|p| p.status.as_deref() == Some("success"))
    };
    clock.advance(SignedDuration::from_mins(1));
    scheduler.process_due();
    wait_until(|| count() == 1).await;
    // 仍在运行：到点被合并
    for _ in 0..3 {
        clock.advance(SignedDuration::from_mins(1));
        scheduler.process_due();
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(count(), 1);
    let progress = scheduler.get_progress("poll").unwrap();
    assert_eq!(progress.status.as_deref(), Some("running"));
    release_tx.send(()).unwrap();
    wait_until(finished).await;

    // 手动启动不带轮询参数；它运行期间到点同样合并
    let manual = {
        let scheduler = scheduler.clone();
        tokio::spawn(async move { scheduler.start("poll", None).await })
    };
    wait_until(|| count() == 2).await;
    clock.advance(SignedDuration::from_mins(1));
    scheduler.process_due();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(count(), 2);
    release_tx.send(()).unwrap();
    assert!(manual.await.unwrap());

    release_tx.send(()).unwrap();
    clock.advance(SignedDuration::from_mins(1));
    scheduler.process_due();
    wait_until(|| count() == 3).await;
    assert_eq!(
        json!(*seen.lock().unwrap()),
        json!([{"scheduled": true}, {}, {"scheduled": true}])
    );
    scheduler.stop().await;
}

/// 保存设置会重载调度器：正在跑的任务接着跑完，不被中断。
#[tokio::test(flavor = "multi_thread")]
async fn reload_lets_running_async_jobs_finish() {
    let finished = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Notify::new());
    let (counter, release) = (finished.clone(), gate.clone());
    let (scheduler, _clock) = setup(move || {
        let (counter, release) = (counter.clone(), release.clone());
        vec![CatalogEntry::unscheduled(JobSpec::new(
            "long",
            "长任务",
            JobFn::asynchronous(move |_| {
                let (counter, release) = (counter.clone(), release.clone());
                async move {
                    release.notified().await;
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            }),
            "test",
        ))]
    });
    scheduler.init().await.unwrap();
    assert!(scheduler.start("long", None).await);
    scheduler.reload(config()).await.unwrap();
    gate.notify_one();
    wait_until(|| finished.load(Ordering::SeqCst) == 1).await;
    // 旧的一次收尾之后可以再启动。
    for _ in 0..500 {
        if scheduler.start("long", None).await {
            gate.notify_one();
            wait_until(|| finished.load(Ordering::SeqCst) == 2).await;
            scheduler.stop().await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("旧的一次结束后仍无法启动");
}

/// 异步任务崩溃后按失败收尾，之后还能再启动。
#[tokio::test(flavor = "multi_thread")]
async fn panicking_async_jobs_can_run_again() {
    let runs = Arc::new(AtomicUsize::new(0));
    let counter = runs.clone();
    let (scheduler, _clock) = setup(move || {
        let counter = counter.clone();
        vec![CatalogEntry::unscheduled(JobSpec::new(
            "crash",
            "崩溃",
            JobFn::asynchronous(move |_| {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    panic!("测试用的崩溃")
                }
            }),
            "test",
        ))]
    });
    scheduler.init().await.unwrap();
    for round in 1..=2 {
        assert!(scheduler.start("crash", None).await);
        wait_until(|| {
            runs.load(Ordering::SeqCst) == round
                && scheduler
                    .get_progress("crash")
                    .is_some_and(|p| p.status.as_deref() == Some("failed"))
        })
        .await;
    }
    scheduler.stop().await;
}
