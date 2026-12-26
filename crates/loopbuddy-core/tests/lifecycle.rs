use loopbuddy_core::{BridgeManager, config::ConfigStore};
use std::net::{Ipv4Addr, TcpListener};
use std::time::Duration;

#[tokio::test]
async fn changing_to_busy_port_preserves_working_listener() {
    let tmp = tempfile::tempdir().unwrap();
    let store = ConfigStore::with_dir(tmp.path());
    let manager = BridgeManager::init_with_store(store.clone()).unwrap();
    let reserve = || TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let busy = reserve();
    let to = busy.local_addr().unwrap().port();
    let from = reserve().local_addr().unwrap().port();
    manager.set_port(from).await.unwrap();
    manager.start_server().await.unwrap();
    let url = format!("http://127.0.0.1:{from}/health");
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    assert_eq!(client.get(&url).send().await.unwrap().status(), 200);
    let result = manager.set_port(to).await;
    let online = client
        .get(&url)
        .send()
        .await
        .is_ok_and(|r| r.status() == 200);
    let mem_ok = manager.config().await.port == from;
    let disk_ok = store.load_or_init().unwrap().port == from;
    println!(
        "before=200 change_rejected={} old_health_200={} config_memory_unchanged={} config_disk_unchanged={}",
        result.is_err(),
        online,
        mem_ok,
        disk_ok
    );
    manager.stop_server().await.unwrap();
    assert!(result.is_err() && online && mem_ok && disk_ok);
}

#[tokio::test]
async fn saving_failed_settings_preserves_runtime_state() {
    use loopbuddy_core::config::Variant;
    let tmp = tempfile::tempdir().unwrap();
    let store = ConfigStore::with_dir(tmp.path());
    let manager = BridgeManager::init_with_store(store.clone()).unwrap();
    let old = manager.config().await;
    std::fs::remove_file(store.config_path()).unwrap();
    std::fs::create_dir(store.config_path()).unwrap();
    assert!(manager.set_variant(Variant::Global).await.is_err());
    assert_eq!(manager.config().await, old);
    assert!(manager.rotate_api_key().await.is_err());
    assert_eq!(manager.config().await, old);
}

#[tokio::test(flavor = "current_thread")]
async fn rapid_a_b_a_switches_release_each_previous_listener() {
    let tmp = tempfile::tempdir().unwrap();
    let store = ConfigStore::with_dir(tmp.path());
    let manager = BridgeManager::init_with_store(store.clone()).unwrap();
    let reserved = [0, 1].map(|_| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
    let [a, b] = reserved.map(|listener| listener.local_addr().unwrap().port());
    manager.set_port(a).await.unwrap();
    manager.start_server().await.unwrap();
    // No sleeps or explicit yields. The old port must be available upon return.
    for port in [b, a, b, a] {
        manager.set_port(port).await.unwrap();
        assert_eq!(manager.server().bound_port().await, Some(port));
        assert_eq!(store.load_or_init().unwrap().port, port);
    }
    manager.stop_server().await.unwrap();
    for port in [a, b] {
        TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
    }
}

#[tokio::test]
async fn invalid_bodies_keep_http_status_and_count_once() {
    let tmp = tempfile::tempdir().unwrap();
    let store = ConfigStore::with_dir(tmp.path());
    let manager = BridgeManager::init_with_store(store.clone()).unwrap();
    let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    manager.set_port(port).await.unwrap();
    manager.start_server().await.unwrap();
    let url = format!("http://127.0.0.1:{port}/v1/chat/completions");
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let request = || http.post(&url);
    assert_eq!(request().send().await.unwrap().status(), 401);
    let config = manager.config().await;
    for (body, mime, status) in [
        ("{".to_owned(), "application/json", 400),
        ("{}".to_owned(), "text/plain", 415),
        (" ".repeat(2 * 1024 * 1024 + 1), "application/json", 413),
    ] {
        let res = request()
            .bearer_auth(&config.api_key)
            .header("Content-Type", mime)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), status);
        assert_eq!(
            res.json::<serde_json::Value>().await.unwrap()["error"]["type"],
            "invalid_request_error"
        );
    }
    manager.stop_server().await.unwrap();
    let metrics = manager.server().app_state().metrics.snapshot();
    assert_eq!(
        (
            metrics.requests_total,
            metrics.chat_requests,
            metrics.errors_total
        ),
        (3, 3, 3)
    );
    let usage = store.usage().unwrap();
    assert_eq!(
        (usage.requests, usage.failed, usage.unknown_usage),
        (3, 3, 3)
    );
}

#[tokio::test]
async fn stalled_json_upload_is_cancelled_and_flushed_on_stop() {
    use futures_util::{StreamExt, stream};
    let tmp = tempfile::tempdir().unwrap();
    let store = ConfigStore::with_dir(tmp.path());
    let manager = BridgeManager::init_with_store(store.clone()).unwrap();
    let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    manager.set_port(port).await.unwrap();
    manager.start_server().await.unwrap();
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(8))
        .build()
        .unwrap();
    let url = format!("http://127.0.0.1:{port}/v1/chat/completions");
    let partial = stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"{"))])
        .chain(stream::pending());
    let request = http
        .post(url)
        .bearer_auth(manager.config().await.api_key)
        .header("Content-Type", "application/json")
        .body(reqwest::Body::wrap_stream(partial));
    let client = tokio::spawn(request.send());
    tokio::time::timeout(Duration::from_secs(2), async {
        while manager
            .server()
            .app_state()
            .metrics
            .snapshot()
            .chat_requests
            == 0
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(4), manager.stop_server())
        .await
        .unwrap()
        .unwrap();
    client.abort();
    let _ = client.await;
    let usage = store.usage().unwrap();
    assert_eq!(
        (usage.requests, usage.cancelled, usage.completed),
        (1, 1, 0)
    );
}

#[tokio::test]
async fn stale_desktop_cannot_undo_another_process_settings_or_key_rotation() {
    use loopbuddy_core::config::{Preferences, Variant};
    let temp = tempfile::tempdir().unwrap();
    let store = ConfigStore::with_dir(temp.path());
    let a = BridgeManager::init_with_store(store.clone()).unwrap();
    let b = BridgeManager::init_with_store(store.clone()).unwrap();
    let old = b.config().await;
    a.set_preferences(
        Preferences {
            tray_quota: true,
            ..Preferences::default()
        },
        false,
    )
    .await
    .unwrap();
    let saved = a.rotate_api_key().await.unwrap();
    assert!(b.set_variant(Variant::Global).await.is_err());
    let other = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    assert!(b.set_port(other).await.is_err());
    assert_eq!(store.load_or_init().unwrap(), saved);
    assert_eq!(b.config().await, old);
}
