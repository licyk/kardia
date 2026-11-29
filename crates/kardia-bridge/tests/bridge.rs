//! The bridge driven as a client would drive it, over an in-memory transport.

use std::sync::Arc;
use std::time::Duration;

use kardia_bridge::{Bridge, BridgeError, BridgeExt, BridgeOptions, Outbox, RemoteService};
use kardia_core::{Context, FiberState, PluginDef, Service};
use serde_json::{Value, json};
use tokio::sync::mpsc;

/// The client's end of a session's message stream.
struct Stream(mpsc::UnboundedSender<Value>);

impl Outbox for Stream {
    fn send(&self, message: Value) -> bool {
        self.0.send(message).is_ok()
    }
}

struct Client {
    bridge: Bridge,
    session: u64,
    messages: mpsc::UnboundedReceiver<Value>,
    opened: Value,
}

impl Client {
    async fn open(bridge: &Bridge, name: &str) -> Client {
        let (tx, messages) = mpsc::unbounded_channel();
        let opened = bridge
            .handle(json!({ "type": "open", "protocol": 1, "client": name }), Some(Arc::new(Stream(tx))))
            .await
            .expect("open");
        Client { bridge: bridge.clone(), session: opened["session"].as_u64().unwrap(), messages, opened }
    }

    async fn request(&self, mut request: Value) -> Result<Value, BridgeError> {
        request["session"] = json!(self.session);
        self.bridge.handle(request, None).await
    }

    async fn next(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(5), self.messages.recv())
            .await
            .expect("a message")
            .expect("open stream")
    }

    /// The names in the next `services` message.
    async fn next_services(&mut self) -> Vec<String> {
        let message = self.next().await;
        assert_eq!(message["type"], "services", "{message}");
        names(&message["services"])
    }
}

fn names(services: &Value) -> Vec<String> {
    services.as_array().unwrap().iter().map(|service| service["name"].as_str().unwrap().to_string()).collect()
}

/// A root running the bridge.
async fn host(options: BridgeOptions) -> (Context, Bridge) {
    let root = Context::new();
    let bridge = Bridge::new(options);
    root.plugin_def(&bridge.plugin(), Value::Null).unwrap().settled().await.unwrap();
    (root, bridge)
}

/// A plugin exposing `echo`, whose `echo` method returns its arguments.
fn echo_plugin() -> PluginDef {
    PluginDef::new(|ctx, _| async move {
        let bridge = ctx.get::<Bridge>()?;
        bridge.expose("echo", |method: String, args: Value| async move {
            match method.as_str() {
                "echo" => Ok(args),
                _ => Err(BridgeError::failed(format!("no {method}"))),
            }
        })?;
        Ok(())
    })
    .name("echo")
    .inject([Bridge::NAME])
}

#[tokio::test]
async fn requests_fail_while_the_bridge_is_not_running() {
    let bridge = Bridge::default();
    let error = bridge.handle(json!({ "type": "open", "protocol": 1, "client": "main" }), None).await.unwrap_err();
    assert_eq!(error, BridgeError::unavailable("the bridge is not running"));
}

#[tokio::test]
async fn open_checks_the_protocol_and_needs_a_stream() {
    let (_root, bridge) = host(BridgeOptions::default()).await;
    let (tx, _rx) = mpsc::unbounded_channel();
    let stream: Arc<dyn Outbox> = Arc::new(Stream(tx));
    let error =
        bridge.handle(json!({ "type": "open", "protocol": 2, "client": "main" }), Some(stream)).await.unwrap_err();
    assert!(matches!(error, BridgeError::Invalid { .. }), "{error:?}");
    let error = bridge.handle(json!({ "type": "open", "protocol": 1, "client": "main" }), None).await.unwrap_err();
    assert!(matches!(error, BridgeError::Invalid { .. }), "{error:?}");
    let error = bridge.handle(json!({ "type": "nonsense" }), None).await.unwrap_err();
    assert!(matches!(error, BridgeError::Invalid { .. }), "{error:?}");
}

#[tokio::test]
async fn mirrors_exposed_services_and_calls_them() {
    let (root, bridge) = host(BridgeOptions::default()).await;
    let mut client = Client::open(&bridge, "main").await;
    assert_eq!(client.opened["services"], json!([]));

    let echo = root.plugin_def(&echo_plugin(), Value::Null).unwrap();
    echo.settled().await.unwrap();
    assert_eq!(client.next_services().await, ["echo"]);

    let call = json!({ "type": "call", "service": "echo", "method": "echo", "args": { "a": 1 } });
    assert_eq!(client.request(call.clone()).await.unwrap(), json!({ "a": 1 }));
    let failing = json!({ "type": "call", "service": "echo", "method": "nope" });
    assert_eq!(client.request(failing).await.unwrap_err(), BridgeError::failed("no nope"));

    echo.dispose().await.unwrap();
    assert!(client.next_services().await.is_empty());
    assert_eq!(client.request(call).await.unwrap_err(), BridgeError::unavailable("service echo is not available"));

    // a new session starts from the current snapshot
    let other = Client::open(&bridge, "other").await;
    assert_eq!(other.opened["services"], json!([]));
}

#[tokio::test]
async fn exposes_values_with_a_new_id_per_exposure() {
    let (root, bridge) = host(BridgeOptions::default()).await;
    let mut client = Client::open(&bridge, "main").await;
    let status = PluginDef::new(|ctx, config| async move {
        ctx.get::<Bridge>()?.expose("status", config)?;
        Ok(())
    })
    .inject([Bridge::NAME]);
    let fiber = root.plugin_def(&status, json!({ "ready": true })).unwrap();
    fiber.settled().await.unwrap();
    let first = client.next().await;
    assert_eq!(first["services"][0]["value"], json!({ "ready": true }));
    fiber.update(json!({ "ready": false })).unwrap().await.unwrap();
    assert!(client.next_services().await.is_empty());
    let second = client.next().await;
    assert_eq!(second["services"][0]["value"], json!({ "ready": false }));
    assert_ne!(first["services"][0]["id"], second["services"][0]["id"]);
}

#[tokio::test]
async fn delivers_events_to_every_session() {
    let (_root, bridge) = host(BridgeOptions::default()).await;
    let mut a = Client::open(&bridge, "a").await;
    let mut b = Client::open(&bridge, "b").await;
    bridge.emit("agent/status", &json!({ "busy": true }));
    let expected = json!({ "type": "event", "name": "agent/status", "payload": { "busy": true } });
    assert_eq!(a.next().await, expected);
    assert_eq!(b.next().await, expected);
}

#[tokio::test]
async fn client_services_run_host_consumers_while_the_session_lasts() {
    let (root, bridge) = host(BridgeOptions::default()).await;
    let mut client = Client::open(&bridge, "main").await;

    let consumer = root.plugin_def(&PluginDef::new(|_, _| async { Ok(()) }).inject(["picker"]), Value::Null).unwrap();
    client.request(json!({ "type": "provide", "service": "picker", "value": { "kind": "files" } })).await.unwrap();
    consumer.settled().await.unwrap();
    assert_eq!(consumer.state(), FiberState::Active);
    assert_eq!(root.view("picker").unwrap(), json!({ "kind": "files" }));

    // the host calls into the client, which answers
    let picker = root.get_as::<RemoteService>("picker").unwrap();
    let call = tokio::spawn(async move { picker.call("pick", json!({ "multiple": true })).await });
    let request = client.next().await;
    assert_eq!(request["type"], "request");
    assert_eq!(
        (&request["service"], &request["method"], &request["args"]),
        (&json!("picker"), &json!("pick"), &json!({ "multiple": true }))
    );
    client.request(json!({ "type": "resolve", "id": request["id"], "value": ["a.txt"] })).await.unwrap();
    assert_eq!(call.await.unwrap().unwrap(), json!(["a.txt"]));

    // a rejection reaches the host caller
    let picker = root.get_as::<RemoteService>("picker").unwrap();
    let call = tokio::spawn(async move { picker.call("pick", Value::Null).await });
    let request = client.next().await;
    let error = json!({ "type": "failed", "message": "cancelled by the user" });
    client.request(json!({ "type": "reject", "id": request["id"], "error": error })).await.unwrap();
    assert_eq!(call.await.unwrap().unwrap_err(), BridgeError::failed("cancelled by the user"));

    client.request(json!({ "type": "withdraw", "service": "picker" })).await.unwrap();
    consumer.settled().await.unwrap();
    assert_eq!(consumer.state(), FiberState::Pending);

    client.request(json!({ "type": "provide", "service": "picker" })).await.unwrap();
    consumer.settled().await.unwrap();
    assert_eq!(consumer.state(), FiberState::Active);
    client.request(json!({ "type": "close" })).await.unwrap();
    consumer.settled().await.unwrap();
    assert_eq!(consumer.state(), FiberState::Pending);
}

#[tokio::test]
async fn calls_into_a_client_time_out() {
    let (root, bridge) = host(BridgeOptions { timeout: Duration::from_millis(50), ..Default::default() }).await;
    let client = Client::open(&bridge, "main").await;
    client.request(json!({ "type": "provide", "service": "slow" })).await.unwrap();
    let slow = root.get_as::<RemoteService>("slow").unwrap();
    let error = slow.call("never", Value::Null).await.unwrap_err();
    assert!(matches!(error, BridgeError::Timeout { .. }), "{error:?}");
}

#[tokio::test(start_paused = true)]
async fn host_endpoint_deadlines_drop_only_the_expired_call() {
    let root = Context::new();
    let seconds = Duration::from_secs;
    let bridge = Bridge::with_endpoint_timeout(BridgeOptions::default(), Some(seconds(1)));
    root.plugin_def(&bridge.plugin(), Value::Null).unwrap().settled().await.unwrap();
    let permit = Arc::new(tokio::sync::Semaphore::new(1));
    let installed = permit.clone();
    let plugin = PluginDef::new(move |ctx, _| {
        let permit = installed.clone();
        async move {
            let bridge = ctx.get::<Bridge>()?;
            let wait = move |method: String, _: Value| {
                let permit = permit.clone();
                async move {
                    let _permit = permit.acquire().await.unwrap();
                    if method == "never" {
                        std::future::pending::<()>().await;
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    Ok(Value::Null)
                }
            };
            bridge.expose("default", wait.clone())?;
            bridge.expose_within("extended", wait, Duration::from_secs(3))?;
            Ok(())
        }
    })
    .inject([Bridge::NAME]);
    root.plugin_def(&plugin, Value::Null).unwrap().settled().await.unwrap();
    let client = Client::open(&bridge, "main").await;
    for (service, elapsed) in [("default", seconds(1)), ("extended", seconds(3))] {
        let start = tokio::time::Instant::now();
        let result = client.request(json!({ "type": "call", "service": service, "method": "never" })).await;
        assert!(matches!(result, Err(BridgeError::Timeout { .. })), "{result:?}");
        assert_eq!(start.elapsed(), elapsed);
        assert_eq!(permit.available_permits(), 1);
    }
    let result = client.request(json!({ "type": "call", "service": "extended", "method": "finish" })).await;
    assert_eq!(result.unwrap(), Value::Null);
}

#[tokio::test]
async fn a_new_session_of_the_same_client_replaces_the_old_one() {
    let (root, bridge) = host(BridgeOptions::default()).await;
    let mut old = Client::open(&bridge, "main").await;
    old.request(json!({ "type": "provide", "service": "picker" })).await.unwrap();
    let picker = root.get_as::<RemoteService>("picker").unwrap();

    let new = Client::open(&bridge, "main").await;
    assert_eq!(old.next().await, json!({ "type": "closed", "reason": "replaced" }));
    assert_eq!(
        picker.call("pick", Value::Null).await.unwrap_err(),
        BridgeError::unavailable("the client of picker is gone")
    );
    assert!(matches!(
        old.request(json!({ "type": "provide", "service": "x" })).await,
        Err(BridgeError::Unavailable { .. })
    ));
    // the realm is free for the new session
    new.request(json!({ "type": "provide", "service": "picker" })).await.unwrap();
}

#[tokio::test]
async fn closes_sessions_when_the_bridge_stops() {
    let root = Context::new();
    let bridge = Bridge::default();
    let fiber = root.plugin_def(&bridge.plugin(), Value::Null).unwrap();
    fiber.settled().await.unwrap();
    let mut client = Client::open(&bridge, "main").await;
    fiber.dispose().await.unwrap();
    assert_eq!(client.next().await, json!({ "type": "closed", "reason": "stopped" }));
    let error = client.request(json!({ "type": "call", "service": "echo", "method": "echo" })).await.unwrap_err();
    assert_eq!(error, BridgeError::unavailable("the bridge is not running"));
}

#[tokio::test]
async fn close_client_ends_its_sessions() {
    let (root, bridge) = host(BridgeOptions::default()).await;
    let client = Client::open(&bridge, "main").await;
    let consumer = root.plugin_def(&PluginDef::new(|_, _| async { Ok(()) }).inject(["picker"]), Value::Null).unwrap();
    client.request(json!({ "type": "provide", "service": "picker" })).await.unwrap();
    consumer.settled().await.unwrap();
    bridge.close_client("main");
    tokio::time::timeout(Duration::from_secs(5), async {
        while consumer.state() != FiberState::Pending {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_saturated_bridge_times_out_instead_of_queueing_without_limit() {
    // One call may be in flight and the client never answers, so the second call
    // finds no slot and fails instead of waiting for one without bound.
    let (root, bridge) = host(BridgeOptions { timeout: Duration::from_millis(50), max_in_flight: Some(1) }).await;
    let client = Client::open(&bridge, "main").await;
    client.request(json!({ "type": "provide", "service": "slow" })).await.unwrap();
    let slow = root.get_as::<RemoteService>("slow").unwrap();

    let first = tokio::spawn({
        let slow = slow.clone();
        async move { slow.call("never", Value::Null).await }
    });
    // The first call holds the only slot while it waits for its answer.
    tokio::time::sleep(Duration::from_millis(10)).await;
    let second = slow.call("never", Value::Null).await.unwrap_err();
    assert!(matches!(second, BridgeError::Timeout { .. }), "a saturated call times out: {second:?}");

    assert!(matches!(first.await.unwrap(), Err(BridgeError::Timeout { .. })));
}

#[tokio::test]
async fn a_session_carries_the_owner_the_host_assigned() {
    let (_root, bridge) = host(BridgeOptions::default()).await;
    let (tx, mut messages) = mpsc::unbounded_channel();
    let opened = bridge
        .handle_with(
            json!({ "type": "open", "protocol": 1, "client": "frame" }),
            "frame",
            Some("extension-a"),
            Some(Arc::new(Stream(tx))),
        )
        .await
        .expect("open");
    // The reply names the owner, so the client can see what the host assigned.
    assert_eq!(opened["owner"], "extension-a");

    // The predicate sees the owner, so an owner addresses its sessions without
    // the host keeping a client-to-owner map.
    let seen = std::sync::Mutex::new(Vec::new());
    bridge.emit_scoped("tick", &json!({}), |session| {
        seen.lock().unwrap().push((session.client.to_owned(), session.owner.map(str::to_owned)));
        session.owner == Some("extension-a")
    });
    assert_eq!(*seen.lock().unwrap(), vec![("frame".to_owned(), Some("extension-a".to_owned()))]);
    let message = messages.recv().await.expect("the scoped event");
    assert_eq!(message["name"], "tick");
}

#[tokio::test]
async fn emit_scoped_reaches_only_the_selected_sessions() {
    let (_root, bridge) = host(BridgeOptions::default()).await;
    let mut first = Client::open(&bridge, "first").await;
    let mut second = Client::open(&bridge, "second").await;
    bridge.emit_scoped("tick", &json!({ "n": 1 }), |session| session.client == "first");
    let message = first.next().await;
    assert_eq!(message["type"], "event");
    assert_eq!(message["name"], "tick");
    assert_eq!(message["payload"], json!({ "n": 1 }));
    // The other session receives nothing: the next message it sees is the one an
    // unscoped emit sends afterwards.
    bridge.emit("all", &json!({}));
    let message = second.next().await;
    assert_eq!(message["name"], "all", "{message}");
}

#[tokio::test]
async fn handle_as_uses_the_identity_the_host_knows() {
    let (_root, bridge) = host(BridgeOptions::default()).await;
    let (tx, _messages) = mpsc::unbounded_channel();
    let opened = bridge
        .handle_as(json!({ "type": "open", "protocol": 1, "client": "forged" }), "real", Some(Arc::new(Stream(tx))))
        .await
        .expect("open");
    let session = opened["session"].as_u64().unwrap();
    // The session belongs to the name the host gave: closing the claimed one
    // leaves it open, and closing the host's name ends it.
    bridge.close_client("forged");
    let alive = bridge.handle(json!({ "type": "resolve", "session": session, "id": 0, "value": null }), None).await;
    assert!(alive.is_ok(), "the session is still open: {alive:?}");
    bridge.close_client("real");
    let closed = bridge.handle(json!({ "type": "resolve", "session": session, "id": 0, "value": null }), None).await;
    assert!(closed.is_err(), "the session is closed: {closed:?}");
}

#[test]
fn handle_runs_on_the_bridge_runtime_from_any_thread() {
    let host_runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let (_root, bridge) = host_runtime.block_on(host(BridgeOptions::default()));
    let echo_root = _root.clone();
    host_runtime
        .block_on(async { echo_root.plugin_def(&echo_plugin(), Value::Null).unwrap().settled().await.unwrap() });

    // a caller on another runtime, as a Tauri command would be
    let caller = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let result = caller.block_on(async {
        let client = Client::open(&bridge, "main").await;
        client.request(json!({ "type": "call", "service": "echo", "method": "echo", "args": 7 })).await
    });
    assert_eq!(result.unwrap(), json!(7));
}
