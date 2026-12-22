use mp_config::{PyValue, Settings};
use serde_json::json;

use super::*;
use crate::config_reload::tests::{TempConfig, open};

/// 媒体扩展名变更后，整理工作流按新配置判定文件类型；无关的键不触发。
#[tokio::test(flavor = "multi_thread")]
async fn media_extensions_reload_the_transfer_flow() {
    let config = TempConfig::new();
    let (_db, state, auth) = open("reload_extensions", &config).await;
    let bus = EventBus::new();
    bus.start();
    state.set_event_bus(bus.clone());
    let clock = Arc::new(mp_runtime::clock::SystemClock);
    let messages = mp_api::messaging::compose(&state, &auth, None, clock)
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
    let messenger = Messenger::new(messages, Arc::clone(auth.settings_handle()));
    let hooks = mp_api::transfer_flow::result_hooks(&state, &auth, Arc::new(messenger), None)
        .unwrap_or_else(|error| panic!("{}", error.message));
    let flow = mp_api::transfer_flow::compose(&state, &auth, hooks.settlement())
        .await
        .unwrap_or_else(|error| panic!("{}", error.message));
    register_extensions(&bus, Arc::clone(&auth), Arc::clone(&flow), hooks.effects);

    let save = |key: &str, value: &[&str]| {
        let list = PyValue::List(value.iter().map(|item| PyValue::str(*item)).collect());
        let handle = Arc::clone(auth.settings_handle());
        let result = handle
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .update_setting(key, &list);
        assert_eq!(result.success, Some(true), "{}", result.message);
    };
    let publish = async |key: &str| {
        state
            .publish_config_changed([key], json!(null))
            .await
            .unwrap_or_else(|error| panic!("{}", error.message));
    };
    let before = flow.file_rules();
    save("RMT_MEDIAEXT", &[".xyz"]);
    publish("PORT").await;
    assert_eq!(flow.file_rules().media_exts, before.media_exts);
    publish("RMT_MEDIAEXT").await;
    assert_eq!(flow.file_rules().media_exts, [".xyz"]);
    save("RMT_SUBEXT", &[".sub"]);
    publish("RMT_SUBEXT").await;
    assert_eq!(flow.file_rules().subtitle_exts, [".sub"]);
    bus.stop().await;
    // 只写了临时目录里的配置文件。
    let saved = Settings::load_with(config.environment(), Vec::new()).unwrap();
    assert_eq!(saved.rmt_mediaext, [".xyz"]);
}
