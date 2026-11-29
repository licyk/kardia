//! Guest plugins written with `kardia-guest` (`fixtures/rust-guest`), as
//! dynamic libraries, as processes and as WASM modules.

mod common;

use std::env::consts::{DLL_SUFFIX, EXE_SUFFIX};
use std::path::{Path, PathBuf};

use common::{App, Kind, artifact, fiber, install, scratch};
use kardia_hmr::{DylibSource, ProcessSource, WasmSource};
use serde_json::{Value, json};

fn dylib(dir: &Path, version: &str) -> PathBuf {
    install(dir, &format!("greeter{DLL_SUFFIX}"), version, Kind::Dylib)
}

fn process(dir: &Path, version: &str) -> PathBuf {
    install(dir, &format!("greeter{EXE_SUFFIX}"), version, Kind::Process)
}

#[tokio::test]
async fn runs_a_dylib_plugin() {
    let dir = scratch("dylib-runs");
    let app = App::setup(DylibSource).await;
    app.load(&dylib(&dir, "v1"), json!({ "name": "alice" })).await;
    let input = json!({ "config": { "name": "alice" }, "imports": {} });
    assert_eq!(app.view("greeter"), json!({ "version": "v1", "input": input }));
    let greeter = app.service("greeter");
    let request = json!({ "key": "greeter", "method": "hello", "args": null });
    assert_eq!(greeter.call("hello", json!(null)).unwrap(), json!({ "version": "v1", "calls": 1, "request": request }));
    assert_eq!(greeter.call("hello", json!(null)).unwrap()["calls"], 2);
    assert!(app.logs().contains(&"greeter v1 applied".to_string()));
}

#[tokio::test]
async fn reports_guest_errors_and_panics_of_calls() {
    let dir = scratch("dylib-errors");
    let app = App::setup(DylibSource).await;
    app.load(&dylib(&dir, "v1"), json!({})).await;
    let greeter = app.service("greeter");
    assert_eq!(greeter.call("fail", json!(null)).unwrap_err().to_string(), "greeter refuses");
    let error = greeter.call("panic", json!(null)).unwrap_err();
    assert_eq!(error.to_string(), "the guest panicked: greeter panics");
    // the instance survives both
    assert_eq!(greeter.call("hello", json!(null)).unwrap()["calls"], 3);
}

#[tokio::test]
async fn reloads_a_rebuilt_library_in_place() {
    let dir = scratch("dylib-reload");
    let app = App::setup(DylibSource).await;
    let path = dylib(&dir, "v1");
    let entry = app.load(&path, json!({})).await;
    let inner = fiber(&entry);
    app.service("greeter").call("hello", json!(null)).unwrap();

    dylib(&dir, "v2");
    let result = app.reconcile(&[&path]).await.unwrap();
    assert_eq!(result.settled_fibers, vec![inner.clone()]);
    assert_eq!(fiber(&entry), inner);
    assert_eq!(app.view("greeter")["version"], "v2");
    // a new instance with fresh state
    assert_eq!(app.service("greeter").call("hello", json!(null)).unwrap()["calls"], 1);
    assert!(app.logs().contains(&"greeter v1 disposed".to_string()));
}

#[tokio::test]
async fn disposing_the_fiber_frees_the_guest_state() {
    let dir = scratch("dylib-dispose");
    let app = App::setup(DylibSource).await;
    let entry = app.load(&dylib(&dir, "v1"), json!({})).await;
    let greeter = app.service("greeter");

    app.loader.remove(&entry.id()).unwrap();
    app.loader.settled().await;
    assert!(app.logs().contains(&"greeter v1 disposed".to_string()));
    assert!(greeter.call("hello", json!(null)).unwrap_err().to_string().contains("disposed"));
}

#[tokio::test]
async fn runs_the_same_guest_as_a_wasm_module() {
    let dir = scratch("rust-wasm");
    let app = App::setup(WasmSource::new()).await;
    let path = dir.join("greeter.wasm");
    std::fs::copy(artifact("v1", Kind::Wasm), &path).unwrap();
    let entry = app.load(&path, json!({ "name": "alice" })).await;
    let input = json!({ "config": { "name": "alice" }, "imports": {} });
    assert_eq!(app.view("greeter"), json!({ "version": "v1", "input": input }));
    let greeter = app.service("greeter");
    assert_eq!(greeter.call("hello", json!(null)).unwrap()["calls"], 1);
    assert_eq!(greeter.call("fail", json!(null)).unwrap_err().to_string(), "greeter refuses");

    std::fs::copy(artifact("v2", Kind::Wasm), &path).unwrap();
    app.reconcile(&[&path]).await.unwrap();
    assert_eq!(app.view("greeter")["version"], "v2");
    app.loader.remove(&entry.id()).unwrap();
    app.loader.settled().await;
    assert!(app.logs().contains(&"greeter v2 disposed".to_string()));
}

#[tokio::test]
async fn runs_a_process_plugin() {
    let dir = scratch("process-runs");
    let app = App::setup(ProcessSource).await;
    app.load(&process(&dir, "v1"), json!({ "name": "alice" })).await;
    let input = json!({ "config": { "name": "alice" }, "imports": {} });
    assert_eq!(app.view("greeter"), json!({ "version": "v1", "input": input }));
    let greeter = app.service("greeter");
    let request = json!({ "key": "greeter", "method": "hello", "args": [1] });
    assert_eq!(greeter.call("hello", json!([1])).unwrap(), json!({ "version": "v1", "calls": 1, "request": request }));
    assert_eq!(greeter.call("hello", json!(null)).unwrap()["calls"], 2);
    assert_eq!(greeter.call("fail", json!(null)).unwrap_err().to_string(), "greeter refuses");
    let error = greeter.call("panic", json!(null)).unwrap_err();
    assert_eq!(error.to_string(), "the guest panicked: greeter panics");
    assert_eq!(greeter.call("hello", json!(null)).unwrap()["calls"], 5);
    assert!(app.logs().contains(&"greeter v1 applied".to_string()));
}

/// The host calls a guest makes during a call, through either transport.
fn check_host_calls(app: &App) {
    let greeter = app.service("greeter");
    assert_eq!(greeter.call("view", json!("greeter")).unwrap()["version"], "v1");
    let error = greeter.call("view", json!("missing")).unwrap_err().to_string();
    assert!(error.contains("missing"), "{error}");
    let request = json!({ "key": "greeter", "method": "hello", "args": null });
    let error = greeter.call("invoke", request).unwrap_err().to_string();
    assert_eq!(error, "re-entrant call into a guest instance");
}

#[tokio::test]
async fn a_process_guest_calls_the_host() {
    let dir = scratch("process-host-calls");
    let app = App::setup(ProcessSource).await;
    app.load(&process(&dir, "v1"), json!({})).await;
    check_host_calls(&app);
}

#[tokio::test]
async fn a_dylib_guest_calls_the_host() {
    let dir = scratch("dylib-host-calls");
    let app = App::setup(DylibSource).await;
    app.load(&dylib(&dir, "v1"), json!({})).await;
    check_host_calls(&app);
}

#[tokio::test]
async fn a_process_that_breaks_the_protocol_fails_its_later_calls() {
    let dir = scratch("process-protocol");
    let app = App::setup(ProcessSource).await;
    app.load(&process(&dir, "v1"), json!({})).await;
    let greeter = app.service("greeter");
    let error = greeter.call("print", json!(null)).unwrap_err().to_string();
    assert!(error.starts_with("invalid message from guest"), "{error}");
    assert_eq!(greeter.call("hello", json!(null)).unwrap_err().to_string(), "the guest process exited");
}

#[tokio::test]
async fn reloads_a_replaced_executable_by_respawning_it() {
    let dir = scratch("process-reload");
    let app = App::setup(ProcessSource).await;
    let path = process(&dir, "v1");
    let entry = app.load(&path, json!({})).await;
    let inner = fiber(&entry);
    let old = app.service("greeter").call("pid", json!(null)).unwrap();

    process(&dir, "v2");
    let result = app.reconcile(&[&path]).await.unwrap();
    assert_eq!(result.settled_fibers, vec![inner.clone()]);
    assert_eq!(fiber(&entry), inner);
    assert_eq!(app.view("greeter")["version"], "v2");
    // a new process with fresh state
    let greeter = app.service("greeter");
    assert_ne!(greeter.call("pid", json!(null)).unwrap(), old);
    assert_eq!(greeter.call("hello", json!(null)).unwrap()["calls"], 2);
    assert!(app.logs().contains(&"greeter v1 disposed".to_string()));
}

#[tokio::test]
async fn disposing_the_fiber_ends_the_process() {
    let dir = scratch("process-dispose");
    let app = App::setup(ProcessSource).await;
    let entry = app.load(&process(&dir, "v1"), json!({})).await;
    let greeter = app.service("greeter");
    let pid = greeter.call("pid", json!(null)).unwrap();

    app.loader.remove(&entry.id()).unwrap();
    app.loader.settled().await;
    assert!(app.logs().contains(&"greeter v1 disposed".to_string()));
    assert!(greeter.call("hello", json!(null)).unwrap_err().to_string().contains("disposed"));
    if cfg!(target_os = "linux") {
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }
}

#[tokio::test]
async fn a_crashing_process_fails_only_its_own_calls() {
    let dir = scratch("process-crash");
    let app = App::setup(ProcessSource).await;
    let entry = app.load(&process(&dir, "v1"), json!({})).await;
    let greeter = app.service("greeter");
    assert_eq!(greeter.call("exit", json!(null)).unwrap_err().to_string(), "the guest process exited");
    assert_eq!(greeter.call("hello", json!(null)).unwrap_err().to_string(), "the guest process exited");

    // the host carries on: the entry can be removed and loaded again
    app.loader.remove(&entry.id()).unwrap();
    app.loader.settled().await;
    app.load(&process(&dir, "v1"), json!({})).await;
    assert_eq!(app.service("greeter").call("hello", json!(null)).unwrap()["calls"], 1);
}

#[tokio::test]
async fn loads_a_dylib_exporting_only_the_kardia_names() {
    let dir = scratch("dylib-kardia-names");
    let app = App::setup(DylibSource).await;
    let path = install(&dir, &format!("greeter{DLL_SUFFIX}"), "kardia-names", Kind::Dylib);
    app.load(&path, json!({})).await;
    assert_eq!(app.view("greeter")["version"], "v1");
    assert_eq!(app.service("greeter").call("hello", json!(null)).unwrap()["calls"], 1);
}

/// What an SDK-built guest exports: each entry under both name sets, so a
/// host that knows only `cordis_*` loads it as well.
#[test]
#[allow(unsafe_code, reason = "dlopen, to list the library's symbols")]
fn sdk_guests_export_both_name_sets() {
    let library = artifact("v1", Kind::Dylib);
    // SAFETY: the fixture's initializers are trusted, as for DylibSource
    let library = unsafe { libloading::Library::new(&library) }.unwrap();
    for name in ["new", "meta", "apply", "call", "dispose"] {
        for prefix in ["cordis", "kardia"] {
            let symbol = format!("{prefix}_{name}\0");
            // SAFETY: only the address is looked up
            assert!(unsafe { library.get::<*const ()>(symbol.as_bytes()) }.is_ok(), "{symbol}");
        }
    }

    let engine = wasmtime::Engine::default();
    let module = wasmtime::Module::from_file(&engine, artifact("v1", Kind::Wasm)).unwrap();
    let exports: Vec<_> = module
        .exports()
        .map(|export| {
            (
                export.name().to_string(),
                format!("{:?}", export.ty().func().map(|ty| (ty.params().count(), ty.results().count()))),
            )
        })
        .collect();
    for name in ["meta", "apply", "call", "dispose"] {
        let ty = |prefix: &str| {
            exports.iter().find(|(export, _)| *export == format!("{prefix}_{name}")).map(|(_, ty)| ty.clone())
        };
        assert!(ty("cordis").is_some(), "cordis_{name}");
        assert_eq!(ty("kardia"), ty("cordis"), "kardia_{name}");
    }
    assert!(module.imports().all(|import| import.module() == "cordis"));
}

/// An action whose implementation is asynchronous: the FFI callback cannot
/// await it, so the instance's awaiting thread answers instead.
struct Waiting;

impl kardia_hmr::HostAction for Waiting {
    fn call(&self, _: &str, _: Value) -> kardia_core::Result<Value> {
        Err(kardia_core::Error::msg("use the asynchronous form"))
    }

    fn call_async<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> futures::future::BoxFuture<'a, kardia_core::Result<Value>> {
        Box::pin(async move {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            Ok(json!({ "waited": method, "args": args }))
        })
    }
}

#[tokio::test]
async fn a_dylib_guest_reaches_an_asynchronous_action() {
    let dir = scratch("dylib-async-action");
    let app = App::setup(DylibSource).await;
    app.root
        .plugin_def(
            &kardia_core::PluginDef::new(|ctx, _| async move {
                kardia_hmr::register_action(&ctx, "native", Waiting)?;
                Ok(())
            }),
            json!({}),
        )
        .unwrap()
        .settled()
        .await
        .unwrap();
    // built with `native-action`, so its metadata declares the key above
    app.load(&dylib(&dir, "native"), json!({})).await;
    let greeter = app.service("greeter");
    let request = json!({ "key": "native", "method": "hello", "args": 2 });
    assert_eq!(greeter.call("invoke", request).unwrap(), json!({ "waited": "hello", "args": 2 }));
}

#[tokio::test]
async fn a_configuration_change_keeps_a_guest_that_takes_it() {
    let dir = scratch("dylib-reconfigure");
    let app = App::setup(DylibSource).await;
    let entry = app.load(&dylib(&dir, "v1"), json!({ "name": "alice" })).await;
    let greeter = app.service("greeter");
    // a call proves the instance is running, and its count is what a restart
    // would reset
    assert_eq!(greeter.call("hello", json!(null)).unwrap()["calls"], 1);

    let options = json!({ "config": { "name": "bob" } });
    let fiber_entry = fiber(&entry);
    fiber_entry.update(json!({ "name": "bob" })).unwrap().await.unwrap();
    app.loader.settled().await;

    // the instance kept its state: the count goes on from where it was
    let after = app.service("greeter");
    let logs = app.logs();
    assert_eq!(after.call("hello", json!(null)).unwrap()["calls"], 2, "not rebuilt; logs: {logs:?}");
    let _ = options;
}

#[tokio::test]
async fn a_configuration_a_guest_refuses_restarts_it() {
    let dir = scratch("dylib-refuses");
    let app = App::setup(DylibSource).await;
    let entry = app.load(&dylib(&dir, "refuses"), json!({ "name": "alice" })).await;
    let greeter = app.service("greeter");
    assert_eq!(greeter.call("hello", json!(null)).unwrap()["calls"], 1);
    let started = app.logs().len();

    fiber(&entry).update(json!({ "name": "bob" })).unwrap().await.unwrap();
    app.loader.settled().await;

    // the guest declined, so the fiber was restarted: the count starts again,
    // and the configuration was not silently dropped
    let after = app.service("greeter");
    assert_eq!(after.call("hello", json!(null)).unwrap()["calls"], 1, "the instance was rebuilt");
    assert!(app.logs()[started..].iter().any(|line| line.contains("disposed")), "{:?}", app.logs());
}
