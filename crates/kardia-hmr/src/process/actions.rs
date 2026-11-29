//! The guest's calls into host actions, polled off the protocol reader.

use std::sync::Arc;

use futures::stream::{FuturesUnordered, StreamExt};
use kardia_core::Result;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use crate::guest::{GuestHost, cancelled};
use crate::process::ExitCause;
use crate::process::pipes::Shared;

struct Asking {
    message: Value,
    /// Closes when the owning export is cancelled or ends.
    active: Option<watch::Receiver<()>>,
}

pub(super) struct Answers(mpsc::UnboundedSender<Asking>);

impl Answers {
    pub(super) fn new(shared: Arc<Shared>, host: Arc<GuestHost>) -> Result<Self> {
        let (queue, mut next) = mpsc::unbounded_channel();
        let failing = shared.clone();
        crate::contained::spawn(
            "guest-actions",
            move || {
                let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        shared.kill(ExitCause::Killed(format!("cannot answer host calls: {error}")));
                        shared.reap();
                        return;
                    }
                };
                let mut exit = shared.exit.subscribe();
                runtime.block_on(async {
                    let mut actions = FuturesUnordered::new();
                    loop {
                        tokio::select! {
                            _ = exit.wait_for(Option::is_some) => break,
                            Some(()) = actions.next(), if !actions.is_empty() => {}
                            asking = next.recv() => match asking {
                                Some(asking) => actions.push(answer(&host, &shared, asking)),
                                None => break,
                            }
                        }
                    }
                });
            },
            move |reason| {
                failing.kill(ExitCause::Killed(reason));
                failing.reap();
            },
        )?;
        Ok(Self(queue))
    }

    pub(super) fn ask(&self, message: &Value, active: Option<watch::Receiver<()>>) {
        let _ = self.0.send(Asking { message: message.clone(), active });
    }
}

async fn answer(host: &GuestHost, shared: &Shared, asking: Asking) {
    let message = asking.message;
    let key = message["key"].as_str().unwrap_or_default();
    let method = message["method"].as_str().unwrap_or_default();
    let action = host.invoke_async(key, method, message["args"].clone());
    let result = match asking.active {
        Some(mut active) => tokio::select! {
            biased;
            _ = active.changed() => Err(cancelled()),
            result = action => result,
        },
        None => action.await,
    };
    reply(shared, &message, result);
}

pub(super) fn reply(shared: &Shared, message: &Value, result: Result<Value>) {
    let mut reply = match result {
        Ok(result) => json!({ "result": result }),
        Err(error) => json!({ "error": error.to_string() }),
    };
    for key in ["seq", "id"] {
        if let Some(value) = message.get(key) {
            reply[key] = value.clone();
        }
    }
    shared.send(&reply);
}
