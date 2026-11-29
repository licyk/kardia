# Async host actions: requests from hanafubuki-agent

hanafubuki-agent (the downstream host) runs installed plugins' code as
guests. Beside the two JSON views a guest may read (`view`), the host
registers its own methods under the key `agent` with `register_action`, and a
guest calls them through `invoke` as `HostAction`s. That half is exactly what
`feat(hmr): let a guest invoke a host action` was for, and it works: a guest
reads the workspace through the host's file service, under the policy and the
protected roots that service applies, and reads its own settings.

The methods that **change** something are the ones that cannot be written
today, and this document is about them.

## What the host cannot do now

`HostAction::call` is synchronous:

```rust
pub trait HostAction: Send + Sync + 'static {
    fn call(&self, method: &str, args: Value) -> Result<Value>;
}
```

Everything the host would expose through it is asynchronous:

| Method the host wants | What it reaches |
|---|---|
| `session.list` | the session store and the kernel's session service |
| `memory.write` | the memory repository, then the supervisor's scan signal |
| `terminal.spawn` | `ExecutorManager`, whose start waits for a confirmation |
| `tool.invoke` | another tool, run through the kernel's tool pipeline |

Each of those is an `async fn` on the host side. A synchronous `HostAction`
can only reach them by blocking, so the host writes none of them: a guest that
needs to act calls one of its own tools instead, which costs it the approval
UI, the call context and the cancellation that a tool has.

## Why "just block on it" is not the answer

It is worth saying precisely, because the first read of the code suggests it
would work.

* A process guest's host calls are answered on the `guest-reader` thread
  (`kardia-hmr/src/process/instance.rs`, `answer`), which is not a tokio
  worker, so a `Handle::block_on` there does not panic.
* A WASM or dylib guest's are answered inside a `spawn_blocking` closure
  (`bridge::blocking`), also off the workers.

What it costs is the instance: the reader thread is the one that reads the
guest's next lines, so a call that blocks it blocks the whole instance —
`ping` and `cancel` included, which is to say that a `cancel` cannot arrive
while a blocking action runs. It also occupies one blocking-pool thread per
concurrent call across every guest. Neither is a bound the host can accept
for a method that waits on a terminal starting or a tool running.

The same shape has a second victim: today the only way to keep a guest
across a configuration change is to restart it, because the guest bridge
registers no `on_update` and `kardia-loader`'s `patch_context` therefore
calls `Fiber::update_with(config, true)`. A guest that could pull its new
configuration through an async action could take the update over instead.

## The requests

### A1. An action may answer asynchronously

A host whose implementation is async must be able to say so, and the call
must be awaited on the reader's own task rather than on the thread that reads
the guest.

```rust
pub trait HostAction: Send + Sync + 'static {
    fn call(&self, method: &str, args: Value) -> Result<Value>;

    /// Answers `method`; a host with an async implementation overrides it.
    fn call_async<'a>(&'a self, method: &'a str, args: Value) -> LocalBoxFuture<'a, Result<Value>> {
        async move { self.call(method, args) }.boxed_local()
    }
}
```

Either shape is fine; what matters is that overriding it is the normal way to
write an async action, and that the default keeps a synchronous
implementation working as it does now (the host has both kinds: the
workspace reads are synchronous and stay that way).

### A2. The process transport must answer while it reads

`process/instance.rs`'s reader loop is synchronous. It needs to become a task
that can await a host call, so that answering one does not stop it reading
the next lines of the same instance. The wire format does not change:
`kardia-guest/3` already allows several host calls in flight, each answered
by its `seq`, and three exports already serialized by the bridge
(`meta`, `apply`, `dispose`) are unaffected.

A guest that answers `kardia-guest/2`, which waits for each export to end,
keeps working; a call it makes inside an export is simply awaited before the
export's output is read.

### A3. A cancellation must reach a waiting action

`{ cancel: id }` drops an export's result; a host call that action made is
still waiting. The host's own methods take a cancellation the caller passes,
so the action needs one too: the same token the enclosing export is bounded
by, so that cancelling the export cancels what the action is waiting on
instead of leaving it running past the deadline that killed the guest.

## What the host will build once these land

The four methods above, each authorized: the host already has an approval
model for tool calls (`ApprovalAction`), and each action method would name
the action kind it needs — `session.list` none, `memory.write`
`DomainMutation`, `terminal.spawn` `InteractiveExecution`, `tool.invoke`
`PluginToolCall`. Nothing of that model is in kardia; the request is only
that an action can wait.

## Bounds the host keeps, so kardia need not

The host's `call_timeout` already bounds each export, and cancelling the
export bounds the action with it (A3). The host needs no per-action limit of
its own beyond that, and no queueing policy: a guest that issues more calls
than it needs is bounded by the export deadline the same way a slow one is.
