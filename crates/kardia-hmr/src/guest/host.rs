//! The host side of a guest instance: what its host calls act on.

use std::sync::{Arc, Weak};

use kardia_core::{Context, Error, Level, Result};
use serde_json::Value;

use crate::guest::bridge::disposed;
use crate::guest::{GuestMeta, GuestService, Slot};

/// Runs an action that may be asynchronous for a caller that cannot wait.
///
/// A WASM import and a dylib's `extern "C"` symbol must return a number to the
/// guest, so they cannot await. The instance keeps one thread for exactly this:
/// the callback hands it the action and blocks for the answer, and that thread
/// owns a runtime, so an asynchronous action's own timers fire. Calls are
/// answered in order, which keeps one instance's replies deterministic.
#[cfg(any(feature = "wasm", feature = "dylib"))]
pub(crate) struct Awaiting(std::sync::mpsc::Sender<Ask>);

#[cfg(any(feature = "wasm", feature = "dylib"))]
struct Ask {
    action: std::sync::Arc<dyn super::HostAction>,
    method: String,
    args: Value,
    answer: std::sync::mpsc::Sender<Result<Value>>,
}

#[cfg(any(feature = "wasm", feature = "dylib"))]
impl Awaiting {
    pub(crate) fn start() -> Self {
        let (queue, next) = std::sync::mpsc::channel::<Ask>();
        let _ = crate::contained::spawn(
            "guest-awaiting",
            move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                    return;
                };
                while let Ok(ask) = next.recv() {
                    let result = runtime.block_on(ask.action.call_async(&ask.method, ask.args));
                    let _ = ask.answer.send(result);
                }
            },
            |_| {},
        );
        Self(queue)
    }

    /// Runs `action` on the awaiting thread and waits for its answer.
    pub(crate) fn run(
        &self,
        action: std::sync::Arc<dyn super::HostAction>,
        method: &str,
        args: Value,
    ) -> Result<Value> {
        let (answer, awaited) = std::sync::mpsc::channel();
        let ask = Ask { action, method: method.to_string(), args, answer };
        self.0.send(ask).map_err(|_| kardia_core::Error::msg("the awaiting thread is gone"))?;
        awaited.recv().map_err(|_| kardia_core::Error::msg("the awaiting thread did not answer"))?
    }
}

/// The host side of one guest instance: the fiber it runs in, and the host
/// calls of the guest ABI (`log`, `provide`, `view`, `invoke`).
pub struct GuestHost {
    /// `None` while a module's metadata is read.
    ctx: Option<Context>,
    slot: Weak<Slot>,
    /// The plugin's metadata: it provides only what this declares.
    meta: Arc<GuestMeta>,
    /// The input of the current export, then the result of the last host
    /// call (the FFI backends' message).
    #[cfg(any(feature = "wasm", feature = "dylib"))]
    pub(crate) message: Vec<u8>,
    /// What the guest wrote: the result of the current export.
    #[cfg(any(feature = "wasm", feature = "dylib"))]
    pub(crate) output: Vec<u8>,
    /// Set for the FFI backends, whose callbacks must answer synchronously.
    #[cfg(any(feature = "wasm", feature = "dylib"))]
    pub(crate) awaiting: Option<std::sync::Arc<Awaiting>>,
}

impl GuestHost {
    pub(crate) fn new(ctx: Option<Context>, slot: Weak<Slot>, meta: Arc<GuestMeta>) -> Self {
        Self {
            ctx,
            slot,
            meta,
            #[cfg(any(feature = "wasm", feature = "dylib"))]
            message: Vec::new(),
            #[cfg(any(feature = "wasm", feature = "dylib"))]
            output: Vec::new(),
            #[cfg(any(feature = "wasm", feature = "dylib"))]
            awaiting: None,
        }
    }

    /// Answers host calls through `awaiting`, for a backend whose callback has
    /// to return to the guest rather than wait on a future itself.
    #[cfg(any(feature = "wasm", feature = "dylib"))]
    pub(crate) fn awaiting(mut self, awaiting: std::sync::Arc<Awaiting>) -> Self {
        self.awaiting = Some(awaiting);
        self
    }

    /// The context of the fiber running the guest; `None` while a module's
    /// metadata is read.
    pub fn context(&self) -> Option<&Context> {
        self.ctx.as_ref()
    }

    /// Logs as the plugin.
    pub fn log(&self, level: Level, text: &str) {
        if let Some(ctx) = &self.ctx {
            ctx.logger().log(level, text);
        }
    }

    /// Provides the service `key` as a [`GuestService`] whose JSON view is
    /// `value`; its calls reach this instance. A key the plugin's metadata
    /// does not declare in `provide` is refused, and nothing is provided.
    pub fn provide(&self, key: &str, value: Value) -> Result<()> {
        let ctx = self.ctx()?;
        if !self.meta.provide.iter().any(|declared| declared == key) {
            return Err(Error::msg(format!("cannot provide \"{key}\": the plugin does not declare it in provide")));
        }
        ctx.provide_serialized_as(key, GuestService::new(key, value, self.slot.clone()))?;
        Ok(())
    }

    /// The JSON view of a service, with the checked access of the plugin's
    /// declared `inject`.
    pub fn view(&self, key: &str) -> Result<Value> {
        Ok(self.ctx()?.view(key)?)
    }

    /// Sends an event to this instance's guest outside of any export, while
    /// it runs: the guest receives it through its own callback, even while
    /// an export is in progress. A transport without a channel to its guest
    /// between exports (WASM, dylib) refuses it.
    pub fn emit(&self, event: &str, payload: Value) -> Result<()> {
        let instance = self.slot.upgrade().and_then(|slot| slot.running()).ok_or_else(disposed)?;
        instance.emit(event, payload)
    }

    /// Calls a service at `key`: a [`GuestService`] another guest provides, or a
    /// [`HostAction`] the host registered with [`register_action`], which lets a guest
    /// reach the host's own implementation instead of only a JSON view.
    ///
    /// [`HostAction`]: super::HostAction
    /// [`register_action`]: super::register_action
    pub fn invoke(&self, key: &str, method: &str, args: Value) -> Result<Value> {
        let ctx = self.ctx()?;
        if let Ok(service) = ctx.get_as::<GuestService>(key) {
            // a guest calling itself, directly or through other guests, would wait
            // for the very export that made the host call: the call into the
            // instance then meets this one answering
            let _answering = self.slot.upgrade().map(|slot| Slot::answering(&slot));
            return service.call(method, args);
        }
        match ctx.get_as::<super::Registered>(key) {
            // The FFI callbacks answer on a blocking thread that must return a
            // number to the guest, so an action that waits on the host is run by
            // the instance's awaiting thread and this one waits for its answer.
            #[cfg(any(feature = "wasm", feature = "dylib"))]
            Ok(registered) => match &self.awaiting {
                Some(awaiting) => awaiting.run(registered.0.clone(), method, args),
                None => registered.0.call(method, args),
            },
            #[cfg(not(any(feature = "wasm", feature = "dylib")))]
            Ok(registered) => registered.0.call(method, args),
            // Neither layer has the key, so the message says what was looked for.
            Err(_) => Err(kardia_core::Error::msg(format!(
                "no service \"{key}\": a guest provides none under that name, and the host registered no action there"
            ))),
        }
    }

    /// [`GuestHost::invoke`] for the transports that can wait: a host action
    /// answers through its asynchronous form, so the thread that reads the
    /// guest keeps reading while the action runs. A guest-provided service
    /// stays synchronous: it answers on this instance's own reader.
    pub async fn invoke_async(&self, key: &str, method: &str, args: Value) -> Result<Value> {
        let ctx = self.ctx()?;
        if let Ok(service) = ctx.get_as::<GuestService>(key) {
            let _answering = self.slot.upgrade().map(|slot| Slot::answering(&slot));
            return service.call(method, args);
        }
        match ctx.get_as::<super::Registered>(key) {
            Ok(registered) => registered.0.call_async(method, args).await,
            Err(_) => Err(kardia_core::Error::msg(format!(
                "no service \"{key}\": a guest provides none under that name, and the host registered no action there"
            ))),
        }
    }

    #[cfg(feature = "process")]
    pub(crate) fn logger(&self) -> Option<kardia_core::Logger> {
        self.ctx.as_ref().map(Context::logger)
    }

    fn ctx(&self) -> Result<&Context> {
        self.ctx.as_ref().ok_or_else(|| Error::msg("host calls are unavailable while reading module metadata"))
    }
}

/// The FFI backends' side: bytes in, the status convention out.
#[cfg(any(feature = "wasm", feature = "dylib"))]
impl GuestHost {
    pub(crate) fn begin(&mut self, input: Vec<u8>) {
        self.message = input;
        self.output.clear();
    }

    /// The result of the export that returned `status`.
    pub(crate) fn finish(&mut self, status: i32) -> Result<Vec<u8>> {
        let output = std::mem::take(&mut self.output);
        match status {
            0 => Ok(output),
            _ if output.is_empty() => Err(Error::msg(format!("guest failed with status {status}"))),
            _ => Err(Error::msg(String::from_utf8_lossy(&output).into_owned())),
        }
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) {
        self.output = bytes.to_vec();
    }

    pub(crate) fn log_raw(&self, level_: i32, text: &[u8]) {
        self.log(level(level_.into()), &String::from_utf8_lossy(text));
    }

    pub(crate) fn provide_raw(&mut self, key: &[u8], value: &[u8]) -> i32 {
        let result = (|| {
            self.provide(utf8(key)?, serde_json::from_slice(value)?)?;
            Ok(Vec::new())
        })();
        self.reply(result)
    }

    pub(crate) fn view_raw(&mut self, key: &[u8]) -> i32 {
        let result = (|| Ok(serde_json::to_vec(&self.view(utf8(key)?)?)?))();
        self.reply(result)
    }

    pub(crate) fn invoke_raw(&mut self, key: &[u8], method: &[u8], args: &[u8]) -> i32 {
        let result =
            (|| Ok(serde_json::to_vec(&self.invoke(utf8(key)?, utf8(method)?, serde_json::from_slice(args)?)?)?))();
        self.reply(result)
    }

    /// Stores the result as the message: returns its length, or `-1 - len`
    /// for an error message.
    fn reply(&mut self, result: Result<Vec<u8>>) -> i32 {
        match result {
            Ok(bytes) => {
                self.message = bytes;
                self.message.len() as i32
            }
            Err(error) => {
                self.message = error.to_string().into_bytes();
                -1 - self.message.len() as i32
            }
        }
    }
}

/// A log level of the ABI (`0` error … `3` debug); anything else is info.
pub(crate) fn level(level: i64) -> Level {
    u8::try_from(level).ok().and_then(|level| Level::try_from(level).ok()).unwrap_or(Level::Info)
}

#[cfg(any(feature = "wasm", feature = "dylib"))]
fn utf8(bytes: &[u8]) -> Result<&str> {
    Ok(std::str::from_utf8(bytes)?)
}
