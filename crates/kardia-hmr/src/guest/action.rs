//! Host-side methods a guest may call from its `invoke`.

use futures::FutureExt;
use futures::future::BoxFuture;
use kardia_core::{Context, Result};
use serde_json::Value;

/// A service the host implements, callable from a guest by name.
///
/// A guest already reaches another guest through [`GuestService`], which is a
/// JSON view a plugin provides. This is the other direction: the host registers
/// its own implementation under a key, and a guest calls it with `invoke` like
/// any other service. Registering is an effect of the calling plugin.
///
/// [`GuestService`]: crate::guest::GuestService
pub trait HostAction: Send + Sync + 'static {
    /// Calls `method` with the JSON arguments the guest sent.
    fn call(&self, method: &str, args: Value) -> Result<Value>;

    /// Answers `method`; a host whose implementation is asynchronous overrides
    /// this, and the guest's call is awaited rather than run on the thread that
    /// reads the instance. The default runs [`HostAction::call`], so a
    /// synchronous implementation keeps working unchanged.
    fn call_async<'a>(&'a self, method: &'a str, args: Value) -> BoxFuture<'a, Result<Value>> {
        async move { self.call(method, args) }.boxed()
    }
}

/// Registers `action` under `key`, for as long as the calling plugin runs.
pub fn register(ctx: &Context, key: &str, action: impl HostAction) -> Result<kardia_core::EffectHandle> {
    ctx.provide_as(key, Registered(std::sync::Arc::new(action)))
}

/// The value stored under the key. A guest reaches it by key, so the concrete
/// action type never has to be named again.
pub(crate) struct Registered(pub(crate) std::sync::Arc<dyn HostAction>);
