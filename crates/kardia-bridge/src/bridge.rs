use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use kardia_core::{Context, EffectHandle, PluginDef, Result, Service, Svc};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::runtime::Handle;

use crate::endpoint::Endpoint;
use crate::protocol::{BridgeError, ClientRequest, HostMessage, PROTOCOL, ServiceInfo};
use crate::session::{Outbox, Session};

/// What a scope predicate of [`Bridge::emit_scoped`] may see of a session:
/// enough to pick recipients, without a handle on its streams.
pub struct SessionView<'a> {
    pub id: u64,
    pub client: &'a str,
    /// The owner the host named for this client when the session opened, if any.
    /// An owner groups the clients that belong to one extension or window.
    pub owner: Option<&'a str>,
}

/// Options of a [`Bridge`].
#[derive(Debug, Clone)]
pub struct BridgeOptions {
    /// How long a call into a client may take before it fails with `Timeout`.
    pub timeout: Duration,
    /// How many calls into clients may be in flight at once; `None` allows any
    /// number. A call that cannot start within its timeout fails with `Timeout`
    /// rather than waiting for a slot.
    pub max_in_flight: Option<usize>,
}

impl Default for BridgeOptions {
    fn default() -> Self {
        Self { timeout: Duration::from_secs(30), max_in_flight: None }
    }
}

/// The host side of the bridge, and the `bridge` service.
///
/// The application creates one, mounts [`Bridge::plugin`] in its kardia app
/// and keeps the handle to route client requests into [`Bridge::handle`]
/// (from a Tauri command, for example). Plugins inject `bridge` and
/// [`BridgeExt::expose`] services to clients; the bridge mirrors which of
/// them are exposed to every client, so client plugins depending on one run
/// exactly while it is exposed.
#[derive(Clone)]
pub struct Bridge {
    hub: Arc<Hub>,
}

impl Service for Bridge {
    const NAME: &'static str = "bridge";
}

impl Default for Bridge {
    fn default() -> Self {
        Self::new(BridgeOptions::default())
    }
}

impl Bridge {
    pub fn new(options: BridgeOptions) -> Self {
        Self::with_endpoint_timeout(options, None)
    }

    /// Sets the default deadline for client calls into exposed host endpoints.
    /// With `None`, these calls have no deadline. An exposure can choose its
    /// own deadline with [`BridgeExt::expose_within`].
    pub fn with_endpoint_timeout(options: BridgeOptions, endpoint_timeout: Option<Duration>) -> Self {
        Self {
            hub: Arc::new(Hub {
                timeout: options.timeout,
                max_in_flight: options.max_in_flight,
                endpoint_timeout,
                state: Mutex::new(HubState::default()),
            }),
        }
    }

    /// The plugin that runs the bridge and provides it as `bridge`. While it
    /// is not active, every request fails with `Unavailable`; when it stops,
    /// every session is closed.
    pub fn plugin(&self) -> PluginDef {
        let bridge = self.clone();
        PluginDef::new(move |ctx, _| {
            let bridge = bridge.clone();
            async move {
                bridge.hub.start(&ctx)?;
                let hub = bridge.hub.clone();
                ctx.on_dispose(move || hub.stop())?;
                ctx.provide(bridge)?;
                Ok(())
            }
        })
        .name("bridge")
        .provides([Self::NAME])
    }

    /// Handles one client request (a JSON object, see the crate docs) and
    /// returns its result. An `open` request also needs the session's
    /// `outbox`. Safe to call from any thread or runtime: the work runs on
    /// the runtime the bridge plugin runs on.
    pub async fn handle(&self, request: Value, outbox: Option<Arc<dyn Outbox>>) -> Result<Value, BridgeError> {
        let runtime = self.hub.runtime()?;
        let hub = self.hub.clone();
        runtime.spawn(async move { hub.dispatch(request, outbox).await }).await.map_err(|error| {
            // the runtime the bridge ran on shut down under the request
            if error.is_cancelled() {
                BridgeError::unavailable("the bridge is not running")
            } else {
                BridgeError::failed(error.to_string())
            }
        })?
    }

    /// Handles one client request with the identity the host knows, which
    /// replaces the `client` field of an `open` request. A host that can name a
    /// client itself, such as from the window that sent the request, does not
    /// have to trust the name the client claims.
    pub async fn handle_as(
        &self,
        request: Value,
        client: &str,
        outbox: Option<Arc<dyn Outbox>>,
    ) -> Result<Value, BridgeError> {
        self.handle_with(request, client, None, outbox).await
    }

    /// `handle_as` with the owner the host assigns to the client, such as the
    /// extension or account the window belongs to. A scope predicate of
    /// [`Bridge::emit_scoped`] sees it, so the host can address every session of
    /// one owner without keeping the client-to-owner map itself.
    pub async fn handle_with(
        &self,
        request: Value,
        client: &str,
        owner: Option<&str>,
        outbox: Option<Arc<dyn Outbox>>,
    ) -> Result<Value, BridgeError> {
        let runtime = self.hub.runtime()?;
        let hub = self.hub.clone();
        let identity = (client.to_owned(), owner.map(str::to_owned));
        runtime.spawn(async move { hub.dispatch_with(request, Some(identity), outbox).await }).await.map_err(
            |error| {
                if error.is_cancelled() {
                    BridgeError::unavailable("the bridge is not running")
                } else {
                    BridgeError::failed(error.to_string())
                }
            },
        )?
    }

    /// Sends an event to every client.
    pub fn emit(&self, name: &str, payload: &Value) {
        self.hub.broadcast(&HostMessage::Event { name, payload });
    }

    /// Sends an event to the sessions that `scope` selects. A session whose
    /// message stream is gone is closed, as an unscoped `emit` closes it.
    pub fn emit_scoped(&self, name: &str, payload: &Value, scope: impl Fn(&SessionView<'_>) -> bool) {
        self.hub.broadcast_scoped(&HostMessage::Event { name, payload }, &scope);
    }

    /// Closes every session of `client`, for example when its window is destroyed.
    pub fn close_client(&self, client: &str) {
        let sessions = self.hub.take_sessions(|session| session.client == client);
        self.hub.close_later(sessions, None);
    }
}

/// Exposing services through an injected `bridge`.
pub trait BridgeExt {
    /// Exposes `endpoint` to clients as `name`, as an effect of the calling
    /// plugin: it is withdrawn when that plugin stops. Fails if `name` is
    /// already exposed.
    fn expose(&self, name: &str, endpoint: impl Endpoint) -> Result<EffectHandle>;

    /// Exposes `endpoint` with a deadline specific to this service. A call
    /// that exceeds it returns `Timeout` and drops its endpoint future.
    fn expose_within(&self, name: &str, endpoint: impl Endpoint, timeout: Duration) -> Result<EffectHandle>;
}

impl BridgeExt for Svc<Bridge> {
    fn expose(&self, name: &str, endpoint: impl Endpoint) -> Result<EffectHandle> {
        self.hub.expose(self.caller(), name, endpoint, self.hub.endpoint_timeout)
    }

    fn expose_within(&self, name: &str, endpoint: impl Endpoint, timeout: Duration) -> Result<EffectHandle> {
        self.hub.expose(self.caller(), name, endpoint, Some(timeout))
    }
}

impl Hub {
    fn expose(
        self: &Arc<Self>,
        caller: &Context,
        name: &str,
        endpoint: impl Endpoint,
        timeout: Option<Duration>,
    ) -> Result<EffectHandle> {
        let hub = self.clone();
        let endpoint: Arc<dyn Endpoint> = Arc::new(endpoint);
        caller.effect_sync(format!("bridge.expose({name:?})"), |scope| {
            let id = hub.add_exposure(name, endpoint, timeout)?;
            let name = name.to_string();
            scope.defer_fn(move || hub.remove_exposure(&name, id));
            Ok(())
        })
    }
}

struct Hub {
    timeout: Duration,
    max_in_flight: Option<usize>,
    endpoint_timeout: Option<Duration>,
    state: Mutex<HubState>,
}

#[derive(Default)]
struct HubState {
    /// The running bridge plugin: its runtime and context.
    host: Option<(Handle, Context)>,
    sessions: IndexMap<u64, Arc<Session>>,
    exposures: IndexMap<String, Exposure>,
    next_session: u64,
    next_exposure: u64,
}

struct Exposure {
    id: u64,
    value: Value,
    endpoint: Arc<dyn Endpoint>,
    timeout: Option<Duration>,
}

impl HubState {
    fn services(&self) -> Vec<ServiceInfo> {
        self.exposures
            .iter()
            .map(|(name, exposure)| ServiceInfo { name: name.clone(), id: exposure.id, value: exposure.value.clone() })
            .collect()
    }
}

impl Hub {
    fn start(&self, ctx: &Context) -> Result<()> {
        let mut state = self.state.lock();
        if state.host.is_some() {
            return Err(kardia_core::Error::msg("this bridge is already running in another plugin"));
        }
        state.host = Some((Handle::current(), ctx.clone()));
        Ok(())
    }

    fn stop(&self) {
        let sessions = {
            let mut state = self.state.lock();
            state.host = None;
            std::mem::take(&mut state.sessions)
        };
        for session in sessions.into_values() {
            session.close(Some("stopped"));
        }
    }

    fn runtime(&self) -> Result<Handle, BridgeError> {
        let state = self.state.lock();
        let (runtime, _) = state.host.as_ref().ok_or_else(|| BridgeError::unavailable("the bridge is not running"))?;
        Ok(runtime.clone())
    }

    async fn dispatch(self: Arc<Self>, request: Value, outbox: Option<Arc<dyn Outbox>>) -> Result<Value, BridgeError> {
        self.dispatch_with(request, None, outbox).await
    }

    /// `dispatch` with the identity the host knows, which an `open` request
    /// takes instead of the name it carries.
    async fn dispatch_with(
        self: Arc<Self>,
        request: Value,
        identity: Option<(String, Option<String>)>,
        outbox: Option<Arc<dyn Outbox>>,
    ) -> Result<Value, BridgeError> {
        let request: ClientRequest = serde_json::from_value(request)
            .map_err(|error| BridgeError::invalid(format!("invalid request: {error}")))?;
        match request {
            ClientRequest::Open { protocol, client } => {
                let (client, owner) = identity.unwrap_or((client, None));
                self.open(protocol, client, owner, outbox)
            }
            ClientRequest::Close { session } => {
                for session in self.take_sessions(|s| s.id == session) {
                    session.close(None);
                }
                Ok(Value::Null)
            }
            ClientRequest::Call { session, service, method, args } => {
                self.session(session)?;
                let (endpoint, timeout) = self.endpoint(&service)?;
                if let Some(timeout) = timeout {
                    tokio::time::timeout(timeout, endpoint.call(method.clone(), args)).await.map_err(|_| {
                        BridgeError::timeout(format!("{service}.{method} did not answer within {timeout:?}"))
                    })?
                } else {
                    endpoint.call(method, args).await
                }
            }
            ClientRequest::Resolve { session, id, value } => {
                self.session(session)?.settle(id, Ok(value));
                Ok(Value::Null)
            }
            ClientRequest::Reject { session, id, error } => {
                self.session(session)?.settle(id, Err(error));
                Ok(Value::Null)
            }
            ClientRequest::Provide { session, service, value } => {
                self.session(session)?.provide(service, value)?;
                Ok(Value::Null)
            }
            ClientRequest::Withdraw { session, service } => {
                self.session(session)?.withdraw(&service);
                Ok(Value::Null)
            }
        }
    }

    /// Opens a session, replacing earlier ones of the same client (a reloaded page).
    fn open(
        &self,
        protocol: u32,
        client: String,
        owner: Option<String>,
        outbox: Option<Arc<dyn Outbox>>,
    ) -> Result<Value, BridgeError> {
        if protocol != PROTOCOL {
            return Err(BridgeError::invalid(format!(
                "protocol {protocol} is not supported: the host speaks protocol {PROTOCOL}"
            )));
        }
        let outbox = outbox.ok_or_else(|| BridgeError::invalid("opening a session needs a message stream"))?;
        for session in self.take_sessions(|session| session.client == client) {
            session.close(Some("replaced"));
        }
        let ctx = {
            let state = self.state.lock();
            state
                .host
                .as_ref()
                .map(|(_, ctx)| ctx.clone())
                .ok_or_else(|| BridgeError::unavailable("the bridge is not running"))?
        };
        let def = PluginDef::new(|_, _| async { Ok(()) }).name(format!("bridge-session:{client}"));
        let fiber = ctx.plugin_def(&def, Value::Null)?;
        let mut state = self.state.lock();
        state.next_session += 1;
        let id = state.next_session;
        state.sessions.insert(
            id,
            Arc::new(Session::new(id, client.clone(), owner.clone(), self.max_in_flight, outbox, fiber, self.timeout)),
        );
        // The identity in effect, which is not necessarily the one the request
        // carried: a host may name its client through `handle_as`.
        Ok(json!({
            "session": id,
            "protocol": PROTOCOL,
            "client": client,
            "owner": owner,
            "services": state.services(),
        }))
    }

    fn session(&self, id: u64) -> Result<Arc<Session>, BridgeError> {
        self.state
            .lock()
            .sessions
            .get(&id)
            .cloned()
            .ok_or_else(|| BridgeError::unavailable(format!("session {id} is closed")))
    }

    fn endpoint(&self, name: &str) -> Result<(Arc<dyn Endpoint>, Option<Duration>), BridgeError> {
        let state = self.state.lock();
        let exposure = state
            .exposures
            .get(name)
            .ok_or_else(|| BridgeError::unavailable(format!("service {name} is not available")))?;
        Ok((exposure.endpoint.clone(), exposure.timeout))
    }

    fn take_sessions(&self, predicate: impl Fn(&Session) -> bool) -> Vec<Arc<Session>> {
        let mut state = self.state.lock();
        let ids: Vec<u64> =
            state.sessions.values().filter(|session| predicate(session)).map(|session| session.id).collect();
        ids.iter().filter_map(|id| state.sessions.shift_remove(id)).collect()
    }

    /// Closes sessions on the bridge's runtime, since closing disposes their fibers.
    fn close_later(&self, sessions: Vec<Arc<Session>>, reason: Option<&'static str>) {
        if sessions.is_empty() {
            return;
        }
        let Ok(runtime) = self.runtime() else { return };
        runtime.spawn(async move {
            for session in sessions {
                session.close(reason);
            }
        });
    }

    fn add_exposure(&self, name: &str, endpoint: Arc<dyn Endpoint>, timeout: Option<Duration>) -> Result<u64> {
        let mut state = self.state.lock();
        if state.exposures.contains_key(name) {
            return Err(kardia_core::Error::msg(format!("service {name} is already exposed")));
        }
        state.next_exposure += 1;
        let id = state.next_exposure;
        let value = endpoint.value();
        state.exposures.insert(name.to_string(), Exposure { id, value, endpoint, timeout });
        self.announce(state);
        Ok(id)
    }

    fn remove_exposure(&self, name: &str, id: u64) {
        let mut state = self.state.lock();
        if state.exposures.get(name).is_some_and(|exposure| exposure.id == id) {
            state.exposures.shift_remove(name);
            self.announce(state);
        }
    }

    /// Sends the exposed services to every session. Called with the state
    /// locked, so a session sees every change in order, after the snapshot
    /// its `open` returned.
    fn announce(&self, state: parking_lot::MutexGuard<'_, HubState>) {
        let services = state.services();
        self.send_all(state, &HostMessage::Services { services: &services });
    }

    fn broadcast(&self, message: &HostMessage<'_>) {
        self.send_all(self.state.lock(), message);
    }

    fn broadcast_scoped(&self, message: &HostMessage<'_>, scope: &dyn Fn(&SessionView<'_>) -> bool) {
        let mut state = self.state.lock();
        let selected: Vec<u64> = state
            .sessions
            .values()
            .filter(|session| {
                scope(&SessionView { id: session.id, client: &session.client, owner: session.owner.as_deref() })
            })
            .map(|session| session.id)
            .collect();
        let gone: Vec<u64> = selected
            .into_iter()
            .filter(|id| state.sessions.get(id).is_some_and(|session| !session.send(message)))
            .collect();
        let sessions: Vec<_> = gone.iter().filter_map(|id| state.sessions.shift_remove(id)).collect();
        drop(state);
        self.close_later(sessions, None);
    }

    fn send_all(&self, mut state: parking_lot::MutexGuard<'_, HubState>, message: &HostMessage<'_>) {
        let gone: Vec<u64> =
            state.sessions.values().filter(|session| !session.send(message)).map(|session| session.id).collect();
        let sessions: Vec<_> = gone.iter().filter_map(|id| state.sessions.shift_remove(id)).collect();
        drop(state);
        self.close_later(sessions, None);
    }
}
