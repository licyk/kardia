use std::future::Ready;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use kardia_core::{Context, Error, Event, FiberState, Panicked, PluginDef, is_listener_panic_contained};
use serde_json::Value;

struct Query;

impl Event for Query {
    type Output = bool;

    fn on_listener_panic(listener: &Context, error: Error) {
        drop(listener.fiber().fail(error));
    }
}

#[tokio::test]
async fn the_panic_hook_sees_the_catch_and_only_the_panicking_listener_fails() {
    // This integration-test process owns its panic hook.
    let caught = Arc::new(AtomicUsize::new(0));
    let observed = caught.clone();
    let original = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if info.payload().downcast_ref::<&str>() == Some(&"listener failed") {
            if is_listener_panic_contained() {
                observed.fetch_add(1, Ordering::SeqCst);
            }
        } else {
            original(info);
        }
    }));

    for mode in ["sync", "construct", "poll"] {
        for bail in [false, true] {
            let root = Context::new();
            let faulty = root
                .plugin_def(
                    &PluginDef::new(move |ctx, _| async move {
                        match mode {
                            "sync" => ctx.on(|_: &Query| panic!("listener failed"))?,
                            "construct" => ctx.on_async(|_: &Query| -> Ready<bool> { panic!("listener failed") })?,
                            _ => ctx.on_async(|_: &Query| async {
                                tokio::task::yield_now().await;
                                panic!("listener failed")
                            })?,
                        };
                        Ok(())
                    }),
                    Value::Null,
                )
                .unwrap();
            faulty.settled().await.unwrap();
            let healthy = root
                .plugin_def(
                    &PluginDef::new(|ctx, _| async move {
                        ctx.on(|_: &Query| true)?;
                        Ok(())
                    }),
                    Value::Null,
                )
                .unwrap();
            healthy.settled().await.unwrap();
            if bail {
                assert_eq!(root.bail(&Query), Some(true));
            } else {
                root.emit(&Query);
            }
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while faulty.error().is_none() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let error = faulty.settled().await.unwrap_err();
            let panic = error.downcast_ref::<Panicked>().unwrap();
            assert_eq!(panic.fiber, Some(faulty.id()));
            assert_eq!(panic.message, "listener failed");
            assert_eq!(faulty.state(), FiberState::Failed);
            assert_eq!(healthy.state(), FiberState::Active);
            assert_eq!(root.bail(&Query), Some(true));
            assert!(!is_listener_panic_contained());
        }
    }
    assert_eq!(caught.load(Ordering::SeqCst), 6);
}
