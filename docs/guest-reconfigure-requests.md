# Reconfiguring a guest without restarting it

Second request from hanafubuki-agent (the downstream host); the first is
[`host-action-async-requests.md`](host-action-async-requests.md).

## What the host does now

The host runs an installed package's code as a guest, through
`kardia_hmr::guest_plugin`. When the user changes that package's settings, the
host writes the new configuration into the loader entry, the entry's `config`
changes, `kardia-loader` patches the entry, and `patch_context` calls
`Fiber::update_with(config, true)`. The guest bridge has no `on_update`, so
the fiber restarts, and the guest instance is disposed and started again: a
new process for a program, a fresh instance for a module, with its memory
gone.

A setting is exactly the kind of change that should not cost an instance. The
host already restarts a guest when **what it is** changes — a new version, a
changed grant, a linked package's next revision, all of which rename the
entry — and only the configuration is left going the same route.

## Why the host cannot fix it on its side

Taking an update over is `kardia_core`'s `Context::on_update_with`, which a
plugin may call, and the host already has an async channel to reach a running
guest (`HostAction::call_async`). What is missing is anything for the new
configuration to *go into*:

- `kardia-hmr`'s `bridge()` builds `{"config", "imports"}` once, when the
  fiber starts, and hands it to `Export::Apply`. Nothing else carries a
  configuration.
- The guest ABI has four exports — `meta`, `apply`, `call`, `dispose`
  (`kardia-guest/src/serve.rs` dispatches exactly these, and answers `1` to
  anything else). A host that took an update over would have no way to hand
  the new configuration to an instance that is already running.

The instance was built from its configuration in `apply`, so without a new
export the only correct answer is to build it again — which is what happens.

## The request

### B1. An export carries a reconfiguration to a running instance

One more export, `reconfigure`, whose input is the same
`{"config", "imports"}` shape `apply` takes. An instance that accepts it keeps
running with the new configuration; one that refuses ends its fiber the way a
failed `apply` does.

A guest that does not implement it answers with a status that says so, and
the bridge then falls back to restarting it. Under `kardia-guest/3` an
unknown export already answers `{"done": 1}`, so a guest built with the
current SDKs takes the restart path unchanged: **nothing an existing guest
does becomes wrong**.

On the host side, `Export` is `#[non_exhaustive]`, so a transport of the
host's own (a `GuestCode` implementation) is not broken by the new variant: it
gets the restart path unless it learns to answer it.

### B2. The bridge takes a configuration update over

`bridge()` registers `on_update_with::<Value>` — the plugin receives
configuration as a `Value`, so `on_update`'s typed form does not fit — and on
an update runs `Export::Reconfigure` against the instance's `GuestInstance`.

Two details it has to decide, and either choice is fine for the host:

- `reconfigure` must not overlap `call`s of the same instance, the way `apply`
  and `dispose` do not (the bridge holds the lifecycle alone today;
  `kardia-guest/3` runs `call`s concurrently);
- a guest that refuses, or fails, takes the restart path rather than an
  error: the configuration is not wrong, the guest simply cannot take it.

The `imports` in the new configuration are the ones the fiber was started
with; an update may not change them.

### B3. The SDKs may implement it, and an omission is not an error

`kardia-guest`'s `Guest` trait can gain a method with a default body that
reports "not supported", so a guest opts in by writing it. `Self::Config`
already is the type `apply` decodes, so the method is

```rust
fn reconfigure(&self, host: &Host, config: Self::Config) -> Result<()> {
    Err(Error::msg("this guest cannot be reconfigured"))
}
```

`&self` rather than `&mut self`: under `kardia-guest/3` the instance is shared,
and `ffi::call_shared` answers `call`s from an `Arc<G>` on threads of their
own, so a `&mut self` method could not be reached while a call is in flight. A
guest that keeps the new configuration behind a lock in its own state is what
the contract already asks of any state its calls overlap on; and because the
bridge serializes `reconfigure` against `call`s (B2), a guest may also hold
that state in a plain field and swap it when the export runs.

pykardia mirrors it. Neither SDK is required to make it work: B1 and B2 are
what a guest needs, and a guest in another language writes the export itself.

## What the host will build once it lands

The bridge gains `on_update`, and the host stops rebuilding a guest whose
settings changed. It will keep restarting a guest when the entry is renamed —
new version, new grant, a linked package changing — because those change what
the instance *is*, and the host's own listening and status treat that as a
restart on purpose.

The host will also want the settings view of a reconfigured guest to answer
the new settings without a round trip. That follows from the guest: it is the
guest's own view, so a guest that took the update holds it.
