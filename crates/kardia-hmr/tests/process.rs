//! Process guests (`fixtures/rust-guest`): the spawner and the command, the
//! metadata given from outside, call deadlines and cancellation, exit
//! reports, typed failures, panics in the I/O threads, the frame limit and
//! protocol version 1.

mod common;

use std::env::consts::EXE_SUFFIX;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use common::{App, Kind, fiber, install, scratch};
use kardia_core::{Context, Fiber, FiberState, Svc};
use kardia_hmr::{
    ExitCause, GuestCommand, GuestExited, GuestFailure, GuestFailureKind, GuestMeta, GuestProcess, GuestService,
    GuestStarted, ProcessGuest, ProcessSource, Spawner, StdSpawner, is_panic_contained,
};
use parking_lot::Mutex;
use serde_json::{Value, json};

fn executable(dir: &Path) -> PathBuf {
    install(dir, &format!("greeter{EXE_SUFFIX}"), "v1", Kind::Process)
}

fn greeter_meta() -> GuestMeta {
    GuestMeta::new("greeter").provide("greeter")
}

/// Records what it spawns, and adds a variable to the environment.
#[derive(Default)]
struct Recorder(Mutex<Vec<GuestCommand>>);

impl Spawner for Recorder {
    fn spawn(&self, command: &GuestCommand) -> io::Result<GuestProcess> {
        self.0.lock().push(command.clone());
        StdSpawner.spawn(&command.clone().env("SPAWNED_BY", "recorder"))
    }
}

async fn start(root: &Context, guest: &ProcessGuest) -> (Fiber, Svc<GuestService>) {
    let fiber = root.plugin_def(&guest.plugin(greeter_meta()), json!({})).unwrap();
    fiber.settled().await.unwrap();
    (fiber, root.get_as::<GuestService>("greeter").unwrap())
}

/// Waits for the exit watcher to fail the fiber.
async fn failed(fiber: &Fiber) -> String {
    for _ in 0..500 {
        if let Some(error) = fiber.error() {
            fiber.settled().await.unwrap_err();
            return error.to_string();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{fiber:?} did not fail")
}

/// Whether a process with this id is still around, zombies included; `None`
/// where the test cannot tell (Windows).
fn process_exists(pid: &Value) -> Option<bool> {
    if cfg!(target_os = "linux") {
        return Some(Path::new(&format!("/proc/{pid}")).exists());
    }
    if cfg!(unix) {
        let probe = std::process::Command::new("kill").args(["-0", &pid.to_string()]).output().unwrap();
        return Some(probe.status.success());
    }
    None
}

#[tokio::test]
async fn spawns_the_command_through_the_spawner_only_when_a_fiber_starts() {
    let dir = scratch("process-spawner");
    let recorder = Arc::new(Recorder::default());
    let command =
        GuestCommand::new(executable(&dir)).args(["--flag", "two words"]).env("GREETING", "hi").current_dir(&dir);
    let guest = ProcessGuest::new(command).spawner(recorder.clone());
    let root = Context::new();
    let def = guest.plugin(greeter_meta());
    assert!(recorder.0.lock().is_empty());

    root.plugin_def(&def, json!({})).unwrap().settled().await.unwrap();
    let greeter = root.get_as::<GuestService>("greeter").unwrap();
    assert_eq!(greeter.call("args", json!(null)).unwrap(), json!(["--flag", "two words"]));
    assert_eq!(greeter.call("env", json!("GREETING")).unwrap(), json!("hi"));
    assert_eq!(greeter.call("env", json!("SPAWNED_BY")).unwrap(), json!("recorder"));
    let cwd = greeter.call("cwd", json!(null)).unwrap();
    assert_eq!(Path::new(cwd.as_str().unwrap()).canonicalize().unwrap(), dir.canonicalize().unwrap());
    assert_eq!(recorder.0.lock().len(), 1);
    assert_eq!(greeter.handle().unwrap().protocol(), 3);
}

#[tokio::test]
async fn fails_a_guest_whose_metadata_differs_from_its_definition() {
    let dir = scratch("process-meta");
    let guest = ProcessGuest::new(GuestCommand::new(executable(&dir)).env("GREETER_NAME", "impostor"));
    let root = Context::new();
    let fiber = root.plugin_def(&guest.plugin(greeter_meta()), json!({})).unwrap();
    let error = fiber.settled().await.unwrap_err().to_string();
    assert!(error.contains("impostor"), "{error}");
    assert_eq!(fiber.state(), FiberState::Failed);
    assert!(root.get_as::<GuestService>("greeter").is_err());
}

#[tokio::test]
async fn a_call_past_its_deadline_kills_the_guest_and_fails_its_fiber() {
    let dir = scratch("process-deadline");
    let root = Context::new();
    let exits = Arc::new(Mutex::new(Vec::new()));
    let seen = exits.clone();
    root.on(move |event: &GuestExited| seen.lock().push((event.fiber.clone(), event.exit.cause.clone()))).unwrap();
    let (fiber, greeter) = start(&root, &ProcessGuest::new(GuestCommand::new(executable(&dir)))).await;
    let (pid, handle) = (greeter.call("pid", json!(null)).unwrap(), greeter.handle().unwrap());

    let error = greeter.call_timeout("hang", json!(null), Duration::from_millis(200)).unwrap_err();
    assert_eq!(error.to_string(), "the guest did not answer in time");
    assert_eq!(GuestFailure::of(&error).unwrap().kind, GuestFailureKind::Timeout);
    // the process is killed and reaped before the call returns
    let exit = handle.exit().unwrap();
    assert_eq!(exit.cause, ExitCause::Killed("the guest did not answer in time".into()));
    assert!(exit.status.is_some_and(|status| !status.success()));
    assert_ne!(process_exists(&pid), Some(true));
    let error = greeter.call("hello", json!(null)).unwrap_err();
    assert_eq!(error.to_string(), "the guest process exited");
    assert_eq!(GuestFailure::of(&error).unwrap().kind, GuestFailureKind::Exited);
    assert!(!greeter.is_available());

    failed(&fiber).await;
    assert_eq!(GuestFailure::of(&fiber.error().unwrap()).unwrap().kind, GuestFailureKind::Killed);
    assert_eq!(fiber.state(), FiberState::Failed);
    assert_eq!(*exits.lock(), vec![(fiber.clone(), handle.exit().unwrap().cause.clone())]);
    assert!(root.get_as::<GuestService>("greeter").is_err());
    // an update starts the guest again
    fiber.update(json!({})).unwrap().await.unwrap();
    let greeter = root.get_as::<GuestService>("greeter").unwrap();
    assert_eq!(greeter.call("hello", json!(null)).unwrap()["calls"], 1);
}

#[tokio::test]
async fn the_default_timeout_bounds_calls_without_a_deadline() {
    let dir = scratch("process-timeout");
    let guest = ProcessGuest::new(GuestCommand::new(executable(&dir))).timeout(Duration::from_millis(300));
    let (_, greeter) = start(&Context::new(), &guest).await;
    assert_eq!(greeter.call("sleep", json!(10)).unwrap(), json!("slept"));
    let error = greeter.call_async("hang", json!(null), None).await.unwrap_err();
    assert_eq!(error.to_string(), "the guest did not answer in time");
}

#[tokio::test]
async fn dropping_an_async_call_cancels_it_in_the_guest() {
    let dir = scratch("process-cancel");
    let (_, greeter) = start(&Context::new(), &ProcessGuest::new(GuestCommand::new(executable(&dir)))).await;
    let call = greeter.call_async("sleep", json!(10_000), None);
    assert!(tokio::time::timeout(Duration::from_millis(200), call).await.is_err());
    // the guest ends the cancelled call early; it polls for the cancellation,
    // and under kardia-guest/3 the next call need not wait for it
    let mut counted = 0;
    for _ in 0..200 {
        counted = greeter.call("cancelled", json!(null)).unwrap().as_u64().unwrap();
        if counted == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(counted, 1);
    assert!(greeter.is_available());
}

#[test]
fn a_soft_deadline_frees_the_host_worker_even_when_the_guest_ignores_cancel() {
    let runtime = tokio::runtime::Builder::new_current_thread().max_blocking_threads(1).enable_all().build().unwrap();
    runtime.block_on(async {
        let dir = scratch("process-soft-deadline");
        let root = Context::new();
        let (_, greeter) = start(&root, &ProcessGuest::new(GuestCommand::new(executable(&dir)))).await;
        let handle = greeter.handle().unwrap();
        let call = greeter.call_async("hang", Value::Null, None);
        assert!(tokio::time::timeout(Duration::from_millis(200), call).await.is_err());
        // With a single blocking worker, the next call can only run after
        // cancellation releases the worker of the unresponsive export.
        let pid = tokio::time::timeout(Duration::from_secs(5), greeter.call_async("pid", Value::Null, None)).await;
        handle.kill();
        handle.exited().await;
        assert_eq!(pid.unwrap().unwrap(), json!(handle.id().unwrap()));
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn answers_pings_while_a_call_runs() {
    let dir = scratch("process-ping");
    let (_, greeter) = start(&Context::new(), &ProcessGuest::new(GuestCommand::new(executable(&dir)))).await;
    let handle = greeter.handle().unwrap();
    let call = tokio::spawn(greeter.call_async("sleep", json!(1000), None));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let round_trip = handle.ping(Duration::from_secs(5)).await.unwrap();
    assert!(round_trip < Duration::from_millis(800), "{round_trip:?}");
    assert!(!call.is_finished());
    assert_eq!(call.await.unwrap().unwrap(), json!("slept"));
}

#[tokio::test]
async fn reports_a_guest_that_exits_with_its_stderr_tail() {
    let dir = scratch("process-exit");
    let root = Context::new();
    let started = Arc::new(Mutex::new(Vec::new()));
    let seen = started.clone();
    root.on(move |event: &GuestStarted| seen.lock().push(event.handle.clone())).unwrap();
    let (fiber, greeter) = start(&root, &ProcessGuest::new(GuestCommand::new(executable(&dir)))).await;
    let handle = started.lock().pop().unwrap();
    assert_eq!(handle.id(), greeter.handle().unwrap().id());

    greeter.call("exit_later", json!(null)).unwrap();
    let exit = tokio::time::timeout(Duration::from_secs(5), handle.exited()).await.unwrap();
    assert_eq!(exit.cause, ExitCause::Exited);
    assert_eq!(exit.status.unwrap().code(), Some(3));
    let tail = String::from_utf8_lossy(&exit.stderr_tail);
    assert!(tail.contains("greeter v1 started") && tail.contains("greeter v1 dying"), "{tail}");

    assert_eq!(failed(&fiber).await, exit.to_string());
    assert_eq!(GuestFailure::of(&fiber.error().unwrap()).unwrap().kind, GuestFailureKind::Exited);
    assert_eq!(fiber.state(), FiberState::Failed);
    assert!(!greeter.is_available());
    assert_eq!(greeter.call("hello", json!(null)).unwrap_err().to_string(), "the guest process exited");
}

#[tokio::test]
async fn reports_a_killed_guest_with_its_stderr_tail() {
    let dir = scratch("process-killed");
    let (fiber, greeter) = start(&Context::new(), &ProcessGuest::new(GuestCommand::new(executable(&dir)))).await;
    greeter.call("stderr", json!("last words")).unwrap();
    let handle = greeter.handle().unwrap();
    handle.kill();
    let exit = tokio::time::timeout(Duration::from_secs(5), handle.exited()).await.unwrap();
    assert_eq!(exit.cause, ExitCause::Killed("killed by the host".into()));
    assert!(!exit.status.unwrap().success());
    assert!(String::from_utf8_lossy(&exit.stderr_tail).contains("last words"));
    failed(&fiber).await;
    assert_eq!(fiber.state(), FiberState::Failed);
}

#[tokio::test]
async fn a_message_over_the_frame_limit_kills_the_guest() {
    let dir = scratch("process-frame");
    let guest = ProcessGuest::new(GuestCommand::new(executable(&dir))).frame_limit(4096);
    let (_, greeter) = start(&Context::new(), &guest).await;
    assert_eq!(greeter.call("big", json!(100)).unwrap().as_str().unwrap().len(), 100);
    let error = greeter.call("big", json!(10_000)).unwrap_err();
    assert_eq!(GuestFailure::of(&error).unwrap().kind, GuestFailureKind::Killed);
    let error = error.to_string();
    assert_eq!(error, "a message from the guest exceeds the limit of 4096 bytes");
    let exit = greeter.handle().unwrap().exit().unwrap();
    assert_eq!(exit.cause, ExitCause::Killed(error));
    assert_eq!(greeter.call("hello", json!(null)).unwrap_err().to_string(), "the guest process exited");
}

#[tokio::test]
async fn disposing_reports_a_disposed_guest_without_failing_its_fiber() {
    let dir = scratch("process-disposed");
    let root = Context::new();
    let exits = Arc::new(Mutex::new(0));
    let seen = exits.clone();
    root.on(move |_: &GuestExited| *seen.lock() += 1).unwrap();
    let guest = ProcessGuest::new(GuestCommand::new(executable(&dir)));
    // a disposed guest exits by itself: its reader must not report that first
    for _ in 0..10 {
        let (fiber, greeter) = start(&root, &guest).await;
        let (pid, handle) = (greeter.call("pid", json!(null)).unwrap(), greeter.handle().unwrap());
        fiber.dispose().await.unwrap();
        let exit = handle.exit().unwrap();
        assert_eq!(exit.cause, ExitCause::Disposed);
        assert!(exit.status.is_some());
        assert_ne!(process_exists(&pid), Some(true));
        let error = greeter.call("hello", json!(null)).unwrap_err();
        assert_eq!(error.to_string(), "the guest instance is disposed");
        assert!(GuestFailure::of(&error).is_none());
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(*exits.lock(), 0);
}

#[tokio::test]
async fn serves_a_guest_speaking_protocol_version_1() {
    let dir = scratch("process-v1");
    let app = App::setup(ProcessSource).await;
    let entry = app.load(&install(&dir, &format!("legacy{EXE_SUFFIX}"), "v1", Kind::V1), json!({})).await;
    assert_eq!(fiber(&entry).state(), FiberState::Active);
    assert_eq!(app.view("legacy"), json!({ "protocol": 1 }));
    let legacy = app.root.get_as::<GuestService>("legacy").unwrap();
    let request = json!({ "key": "legacy", "method": "echo", "args": [1] });
    assert_eq!(legacy.call_async("echo", json!([1]), Some(Duration::from_secs(5))).await.unwrap(), request);
    let handle = legacy.handle().unwrap();
    assert_eq!(handle.protocol(), 1);
    assert!(handle.ping(Duration::from_secs(1)).await.is_err());
    app.loader.remove(&entry.id()).unwrap();
    app.loader.settled().await;
    assert_eq!(handle.exit().unwrap().cause, ExitCause::Disposed);
}

#[tokio::test]
async fn serves_a_guest_speaking_kardia_guest_2() {
    let dir = scratch("process-v2");
    let app = App::setup(ProcessSource).await;
    let entry = app.load(&install(&dir, &format!("tagged{EXE_SUFFIX}"), "v1", Kind::V2), json!({})).await;
    assert_eq!(fiber(&entry).state(), FiberState::Active);
    assert_eq!(app.view("legacy"), json!({ "protocol": 2 }));
    let legacy = app.root.get_as::<GuestService>("legacy").unwrap();
    let request = json!({ "key": "legacy", "method": "echo", "args": [1] });
    assert_eq!(legacy.call_async("echo", json!([1]), Some(Duration::from_secs(5))).await.unwrap(), request);
    let handle = legacy.handle().unwrap();
    assert_eq!(handle.protocol(), 2);
    // version 2 answers pings, but has no events
    assert!(handle.ping(Duration::from_secs(1)).await.is_ok());
    assert!(legacy.emit("settings", json!(null)).is_err());
    app.loader.remove(&entry.id()).unwrap();
    app.loader.settled().await;
    assert_eq!(handle.exit().unwrap().cause, ExitCause::Disposed);
}

#[tokio::test]
async fn an_error_of_the_guest_is_not_a_failure_of_its_instance() {
    let dir = scratch("process-guest-error");
    let (_, greeter) = start(&Context::new(), &ProcessGuest::new(GuestCommand::new(executable(&dir)))).await;
    let error = greeter.call("fail", json!(null)).unwrap_err();
    assert!(GuestFailure::of(&error).is_none(), "{error}");
    assert!(greeter.is_available());
}

#[tokio::test(flavor = "multi_thread")]
async fn calls_of_one_instance_run_at_the_same_time() {
    let dir = scratch("process-concurrent");
    let (_, greeter) = start(&Context::new(), &ProcessGuest::new(GuestCommand::new(executable(&dir)))).await;
    // two calls that each wait for the host's view: the host answers both while
    // both are in flight, which a serial exchange could not do
    let (first, second) = (
        tokio::spawn(greeter.call_async("sleep", json!(400), None)),
        tokio::spawn(greeter.call_async("sleep", json!(400), None)),
    );
    let start = std::time::Instant::now();
    assert_eq!(first.await.unwrap().unwrap(), json!("slept"));
    assert_eq!(second.await.unwrap().unwrap(), json!("slept"));
    assert!(start.elapsed() < Duration::from_millis(750), "{:?}", start.elapsed());
    // the guest counted both, in whichever order they arrived
    assert_eq!(greeter.call("hello", json!(null)).unwrap()["calls"], 3);
}

#[tokio::test]
async fn an_event_reaches_the_guest_between_exports() {
    let dir = scratch("process-event");
    let (_, greeter) = start(&Context::new(), &ProcessGuest::new(GuestCommand::new(executable(&dir)))).await;
    greeter.emit("settings", json!({ "theme": "dark" })).unwrap();
    // an event that arrives while a call runs waits for it, then is delivered
    let sleeping = tokio::spawn(greeter.call_async("sleep", json!(200), None));
    tokio::time::sleep(Duration::from_millis(50)).await;
    greeter.emit("settings", json!({ "theme": "light" })).unwrap();
    assert_eq!(sleeping.await.unwrap().unwrap(), json!("slept"));
    let events = greeter.call("events", json!(null)).unwrap();
    let view = greeter.value().clone();
    assert_eq!(
        events,
        json!([
            ["settings", { "payload": { "theme": "dark" }, "seen": view }],
            ["settings", { "payload": { "theme": "light" }, "seen": view }],
        ])
    );
}

#[tokio::test]
async fn a_guest_calls_the_host_from_outside_its_export() {
    let dir = scratch("process-detached");
    let (_, greeter) = start(&Context::new(), &ProcessGuest::new(GuestCommand::new(executable(&dir)))).await;
    // the guest kept its host from `apply`: its view of the host comes back
    // through a channel that is not the export's, by the call's own `seq`
    assert_eq!(greeter.call("detach", json!(null)).unwrap(), greeter.value().clone());
}

/// The pipe of a guest whose thread panics once the test arms it.
#[derive(Clone, Copy, PartialEq)]
enum Pipe {
    Stdin,
    Stdout,
    Stderr,
}

/// Spawns the guest with one pipe wrapped in a [`Tripwire`].
struct Tripping {
    pipe: Pipe,
    wire: Tripwire<()>,
}

impl Spawner for Tripping {
    fn spawn(&self, command: &GuestCommand) -> io::Result<GuestProcess> {
        let mut child = command.to_std().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let (stdin, stdout, stderr) = (child.stdin.take().unwrap(), child.stdout.take().unwrap(), child.stderr.take());
        let (wire, stderr) = (&self.wire, stderr.unwrap());
        Ok(match self.pipe {
            Pipe::Stdin => GuestProcess::new(wire.wrap(stdin), stdout, child).stderr(stderr),
            Pipe::Stdout => GuestProcess::new(stdin, wire.wrap(stdout), child).stderr(stderr),
            Pipe::Stderr => GuestProcess::new(stdin, stdout, child).stderr(wire.wrap(stderr)),
        })
    }
}

/// A pipe that panics on its next read or write once armed, recording
/// whether kardia-hmr contains the panic.
#[derive(Clone, Default)]
struct Tripwire<P> {
    pipe: P,
    armed: Arc<AtomicBool>,
    contained: Arc<AtomicBool>,
}

impl Tripwire<()> {
    fn wrap<P>(&self, pipe: P) -> Tripwire<P> {
        Tripwire { pipe, armed: self.armed.clone(), contained: self.contained.clone() }
    }
}

impl<P> Tripwire<P> {
    fn trip(&self) {
        if self.armed.load(Ordering::Acquire) {
            self.contained.store(is_panic_contained(), Ordering::Release);
            panic!("tripped");
        }
    }
}

impl<P: Read> Read for Tripwire<P> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.pipe.read(buf)?;
        self.trip();
        Ok(read)
    }
}

impl<P: Write> Write for Tripwire<P> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.trip();
        self.pipe.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.pipe.flush()
    }
}

#[tokio::test]
async fn a_panic_in_an_io_thread_kills_the_guest_with_the_panic_as_its_reason() {
    let dir = scratch("process-io-panic");
    assert!(!is_panic_contained());
    for (pipe, thread) in [(Pipe::Stdin, "guest-stdin"), (Pipe::Stdout, "guest-stdout"), (Pipe::Stderr, "guest-stderr")]
    {
        let wire = Tripwire::default();
        let spawner = Tripping { pipe, wire: wire.clone() };
        let guest = ProcessGuest::new(GuestCommand::new(executable(&dir))).spawner(spawner);
        let (fiber, greeter) = start(&Context::new(), &guest).await;
        let handle = greeter.handle().unwrap();
        wire.armed.store(true, Ordering::Release);
        let reason = format!("the {thread} thread panicked: tripped");

        // the stderr thread trips on what the call writes there, maybe after the call is answered
        let called = greeter.call_timeout("stderr", json!("trip"), Duration::from_secs(5));
        if pipe != Pipe::Stderr {
            let error = called.unwrap_err();
            assert_eq!(error.to_string(), reason);
            assert_eq!(GuestFailure::of(&error).unwrap().kind, GuestFailureKind::Killed);
        }
        let exit = tokio::time::timeout(Duration::from_secs(5), handle.exited()).await.unwrap();
        assert_eq!(exit.cause, ExitCause::Killed(reason.clone()));
        assert!(wire.contained.load(Ordering::Acquire), "{thread}");
        assert!(failed(&fiber).await.contains(&reason));
        assert_eq!(GuestFailure::of(&fiber.error().unwrap()).unwrap().kind, GuestFailureKind::Killed);
        // the reason, if the instance has not heard it yet, else that the process exited
        let error = greeter.call("hello", json!(null)).unwrap_err();
        assert!(GuestFailure::of(&error).is_some(), "{error}");
    }
}

struct WaitingAction {
    entered: Arc<tokio::sync::Notify>,
    dropped: Arc<tokio::sync::Notify>,
}

impl kardia_hmr::HostAction for WaitingAction {
    fn call(&self, _: &str, args: Value) -> kardia_core::Result<Value> {
        Ok(args)
    }

    fn call_async<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> futures::future::BoxFuture<'a, kardia_core::Result<Value>> {
        Box::pin(async move {
            if method == "wait" {
                let _drop = NotifyDrop(&self.dropped);
                self.entered.notify_one();
                std::future::pending().await
            } else {
                self.call(method, args)
            }
        })
    }
}

struct NotifyDrop<'a>(&'a tokio::sync::Notify);

impl Drop for NotifyDrop<'_> {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[tokio::test]
async fn a_cancelled_export_releases_its_host_action_while_other_actions_and_pings_continue() {
    let dir = scratch("process-cancel-action");
    let root = Context::new();
    let entered = Arc::new(tokio::sync::Notify::new());
    let dropped = Arc::new(tokio::sync::Notify::new());
    kardia_hmr::register_action(&root, "native", WaitingAction { entered: entered.clone(), dropped: dropped.clone() })
        .unwrap();
    let command = GuestCommand::new(install(&dir, &format!("greeter{EXE_SUFFIX}"), "native", Kind::Process));
    let fiber =
        root.plugin_def(&ProcessGuest::new(command).plugin(greeter_meta().inject("native")), json!({})).unwrap();
    fiber.settled().await.unwrap();
    let service = root.get_as::<GuestService>("greeter").unwrap();
    let handle = service.handle().unwrap();
    let ask = |method| json!({ "key": "native", "method": method, "args": 42 });
    let wait = Duration::from_secs(5);
    let call = tokio::spawn(service.call_async("invoke", ask("wait"), None));
    tokio::time::timeout(wait, entered.notified()).await.unwrap();
    handle.ping(wait).await.unwrap();
    assert_eq!(service.call_async("invoke", ask("echo"), Some(wait)).await.unwrap(), json!(42));
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    tokio::time::timeout(wait, dropped.notified()).await.unwrap();
    assert_eq!(service.call_async("invoke", ask("echo"), Some(wait)).await.unwrap(), json!(42));
    assert!(handle.exit().is_none());

    // An action sent through a detached host belongs to the instance. It
    // outlives the calling export and is dropped when the process exits.
    let detached = tokio::spawn(service.call_async("detached_invoke", Value::Null, None));
    tokio::time::timeout(wait, entered.notified()).await.unwrap();
    detached.abort();
    assert!(detached.await.unwrap_err().is_cancelled());
    assert_eq!(service.call_async("invoke", ask("echo"), Some(wait)).await.unwrap(), json!(42));
    assert!(tokio::time::timeout(Duration::from_millis(50), dropped.notified()).await.is_err());
    handle.kill();
    handle.exited().await;
    tokio::time::timeout(wait, dropped.notified()).await.unwrap();
}
