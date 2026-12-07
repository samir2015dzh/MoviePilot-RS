//! 事件总线：广播优先级队列、链式事件串行与优先级、启停用、错误通知与 `SystemError` 广播、
//! 严格投递、封口与停止。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use mp_runtime::event::{
    BusState, ChainEventType, EventBus, EventBusError, EventHandler, EventType, HandlerError,
};
use serde_json::{Value, json};

type Log = Arc<Mutex<Vec<String>>>;

fn recorder(id: &str, log: &Log) -> EventHandler {
    let log = log.clone();
    let name = id.to_owned();
    EventHandler::blocking(id, move |event| {
        let tag = event
            .event_data
            .get("tag")
            .and_then(Value::as_str)
            .unwrap_or("");
        log.lock()
            .unwrap()
            .push(format!("{name}:{}:{tag}", event.event_type.value()));
        Ok(())
    })
}

/// 广播处理器各自在独立任务中并发执行，执行顺序本身不保证；单线程运行时里任务按出队顺序开始，
/// 用异步处理器在开始时记录即可观察出队顺序。
#[tokio::test(flavor = "current_thread")]
async fn broadcast_events_follow_priority_then_order() {
    let bus = EventBus::new();
    let log: Log = Arc::default();
    let sink = log.clone();
    bus.add_listener(
        EventType::PluginReload,
        EventHandler::asynchronous("app.a.A.on", move |event| {
            let tag = event.event_data["tag"].as_str().unwrap_or("").to_owned();
            sink.lock()
                .unwrap()
                .push(format!("app.a.A.on:plugin.reload:{tag}"));
            Box::pin(async { Ok(()) })
        }),
        None,
    );
    // 启动前入队，按优先级（小者先）出队，同优先级按入队顺序。
    for (tag, priority) in [("p5", 5), ("p1", 1), ("p10a", 10), ("p10b", 10)] {
        bus.post(
            EventType::PluginReload,
            Some(json!({"tag": tag})),
            Some(priority),
        );
    }
    assert_eq!(bus.state(), BusState::New);
    bus.start();
    assert!(bus.drain(Some(Duration::from_secs(5)), false).await);
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "app.a.A.on:plugin.reload:p1",
            "app.a.A.on:plugin.reload:p5",
            "app.a.A.on:plugin.reload:p10a",
            "app.a.A.on:plugin.reload:p10b",
        ]
    );
    assert_eq!(
        bus.broadcast_handler_ids(EventType::PluginReload).unwrap(),
        vec!["app.a.A.on"]
    );
    bus.stop().await;
    assert_eq!(bus.state(), BusState::Stopped);
}

#[tokio::test(flavor = "multi_thread")]
async fn chain_handlers_run_serially_by_priority() {
    let bus = EventBus::new();
    bus.start();
    let append = |id: &str, suffix: &'static str| {
        EventHandler::asynchronous(id, move |event| {
            Box::pin(async move {
                let current = event.event_data["name"].as_str().unwrap_or("").to_owned();
                event.event_data["name"] = json!(format!("{current}{suffix}"));
                Ok(())
            })
        })
    };
    bus.add_listener(
        ChainEventType::NameRecognize,
        append("m.late", "-late"),
        Some(20),
    );
    bus.add_listener(
        ChainEventType::NameRecognize,
        append("m.early", "-early"),
        Some(5),
    );
    bus.add_listener(
        ChainEventType::NameRecognize,
        append("m.off", "-off"),
        Some(1),
    );
    bus.disable_handler("m.off");
    let event = bus
        .send_event(
            ChainEventType::NameRecognize,
            Some(json!({"name": "x"})),
            None,
        )
        .await
        .expect("有启用的处理器时返回事件");
    assert_eq!(event.event_data["name"], json!("x-early-late"));
    assert!(bus.check(ChainEventType::NameRecognize));
    bus.enable_handler("m.off");
    let event = bus
        .send_event(
            ChainEventType::NameRecognize,
            Some(json!({"name": ""})),
            None,
        )
        .await
        .unwrap();
    assert_eq!(event.event_data["name"], json!("-off-early-late"));
    bus.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn handler_errors_notify_and_broadcast_system_error() {
    let bus = EventBus::new();
    let notices: Log = Arc::default();
    let sink = notices.clone();
    bus.set_error_notifier(Some(Arc::new(move |title: &str, body: &str| {
        sink.lock().unwrap().push(format!("{title}|{body}"));
    })));
    let errors: Arc<Mutex<Vec<Value>>> = Arc::default();
    let error_sink = errors.clone();
    bus.add_listener(
        EventType::SystemError,
        EventHandler::blocking("host.errors.on_error", move |event| {
            error_sink.lock().unwrap().push(event.event_data.clone());
            Ok(())
        }),
        None,
    );
    bus.add_listener(
        EventType::SiteUpdated,
        EventHandler::blocking("app.plugins.demo.Demo.on_site", |_event| {
            Err(HandlerError::new("站点刷新失败"))
        })
        .with_class("app.plugins.demo.Demo")
        .with_owner("Demo"),
        None,
    );
    bus.start();
    bus.post(EventType::SiteUpdated, Some(json!({"site_id": 1})), None);
    assert!(bus.drain(Some(Duration::from_secs(5)), false).await);
    let notices = notices.lock().unwrap().clone();
    assert_eq!(notices.len(), 1);
    assert!(
        notices[0].contains("Demo.on_site：站点刷新失败"),
        "{notices:?}"
    );
    let errors = errors.lock().unwrap().clone();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["type"], json!("event"));
    assert_eq!(errors[0]["event_type"], json!("site.updated"));
    assert_eq!(errors[0]["event_handle"], json!("Demo.on_site"));
    assert_eq!(errors[0]["error"], json!("站点刷新失败"));

    // 严格投递：错误直接返回；指定的处理器未注册时报错或跳过。
    let err = bus
        .send_event_strict(EventType::SiteUpdated, None, None, None)
        .await
        .unwrap_err();
    assert_eq!(
        err,
        EventBusError::Handler(HandlerError::new("站点刷新失败"))
    );
    let err = bus
        .send_event_strict(EventType::SiteUpdated, None, None, Some("missing.handler"))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        EventBusError::HandlerNotRegistered("missing.handler".into())
    );
    assert!(
        bus.send_event_strict_skip_missing(EventType::SiteUpdated, None, None, Some("missing"))
            .await
            .is_ok()
    );
    bus.disable_class("app.plugins.demo.Demo");
    assert!(
        bus.send_event_strict(EventType::SiteUpdated, None, None, None)
            .await
            .is_ok()
    );
    bus.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sealed_bus_rejects_new_broadcasts() {
    let bus = EventBus::new();
    let log: Log = Arc::default();
    bus.add_listener(EventType::ConfigChanged, recorder("cfg", &log), None);
    bus.start();
    bus.post(
        EventType::ConfigChanged,
        Some(json!({"tag": "before"})),
        None,
    );
    assert!(bus.drain(Some(Duration::from_secs(5)), true).await);
    assert_eq!(bus.state(), BusState::Sealed);
    bus.post(
        EventType::ConfigChanged,
        Some(json!({"tag": "after"})),
        None,
    );
    assert!(matches!(
        bus.send_event_strict(EventType::ConfigChanged, None, None, None)
            .await,
        Err(EventBusError::NotRunning(BusState::Sealed))
    ));
    bus.stop().await;
    assert_eq!(*log.lock().unwrap(), vec!["cfg:config.updated:before"]);
}
