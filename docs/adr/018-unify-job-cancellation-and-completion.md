---
status: accepted
date: 2026-08-16
---

# Unify job cancellation and completion

## Context and problem statement

Official ab-av1 searches, direct FFmpeg encodes and remuxes, and synchronous media probes need the same cancellation semantics. The coordinator also needs to distinguish a stop request, a terminal operation report, a joined Rust worker, and settled platform containment. A request by itself proves none of the other three.

## Decision drivers

* Keep stop requests sticky across worker registration races and isolate each new job.
* Publish a single report after operation-specific validation and cleanup. Keep latest progress separate from terminal evidence.
* Retain unique join ownership. Keep timeouts, panics, disconnection, and cleanup failures visible to callers.
* Preserve concurrent pipe drainage and the existing platform boundary. Keep blocking work off the desktop renderer.

## Considered options

* Use standard-library synchronization and owned thread joins with a shared job API.
* Add Tokio cancellation, result and progress channels plus a task tracker.
* Move supervision and process I/O into an async runtime.

## Decision outcome

Chosen option **standard-library synchronization and owned thread joins**, because current job workers are synchronous. The cancellation source and observation share an atomic flag with a single transition. They need neither async wakeups nor a token hierarchy. A bounded channel with one private publisher provides terminal delivery and native timed waits. A short mutex protects the one latest telemetry snapshot. The channel and the snapshot have independent roles. The engine needs no task ledger because each worker has one identifiable join owner. A mutex poisoned by a panicking holder is recovered by `crfty_engine::sync`, the workspace's only poisoning policy. It clears the flag, logs the call site and continues, because refusing the lock would turn one panic into a permanent outage of the owning subsystem while conversions may still be running. Critical sections therefore keep their value valid at every point that can panic, and the panic itself stays visible to its join owner.

`JobHandle<Report, Telemetry>` owns the controller's cancellation authority, report receiver, and telemetry reader. It borrows on a timed receive and consumes on the blocking wait. Search, encode, and remux all report a `JobTerminal`, and each has its own telemetry type, so a handle yields only its own operation's progress. A received report disarms drop cancellation. A timed-out receive keeps cancellation and ownership alive. The worker receives read-only cancellation and a telemetry publisher. Its closure returns a terminal outcome after cleanup. The outer job task pairs that outcome with final telemetry and publishes the report.

The encoder runtime owns and joins its single standard thread. Each submission claims a slot and installs a fresh source together. The coordinator waits for each operation report and the runtime owner joins the thread at shutdown. A remux handle owns its dedicated worker and joins it on completion or Drop. Probes and pipe readers settle within their callers. The session supervisor owns the session thread, and engine startup and shutdown share the owner for the supervisor, driver, Analysis worker, encoder runtime, and event bridge. A late startup failure uses the same cleanup sequence as explicit shutdown and keeps any cleanup error with the startup error. Drop logs cleanup errors with context.

Admission closes through the driver reducer, Analysis control, and the consuming encoder shutdown API. Controller waits may time out. Shutdown and owned Drop use cooperative cancellation and join to settlement, even when a worker is unresponsive. A join timeout that detached the worker could release the engine data lock while work was still active. The application has no mechanism for safely killing a Rust thread.

Source and observer handles for each job share a fresh identity. A separate run scope covers serial probes and makes an adapter registering after Force Stop observe the request. Stop after assigned jobs remains a separate queue decision. The [supervision contract](../SUPERVISION.md) defines the order of cancellation, completion, deadline, and cleanup outcomes.

### Process ownership

The process supervisor uses [`process-wrap`](https://github.com/watchexec/process-wrap), with two synchronous pipe readers scoped to the supervising call. The stdout protocol consumer therefore borrows the operation's parser state for the call and needs no shared ownership. Operation code validates its machine protocol, owns temporary artifacts, and returns a domain outcome after the subprocess and pipe readers settle. One poll loop follows a handle to its terminal report for both the coordinator and a remote worker. Each caller maps the distinct progress snapshots for its own audience, and the worker also forwards its upstream cancellation through that loop. The Windows Job wait uses Tokio inside the containment wrapper. [Process containment](../PROCESS_CONTAINMENT.md) describes that boundary.

The Unix fixture confirms that a descendant can call `setsid()` and hold an inherited pipe open after process-group cancellation. A delegated Linux cgroup could extend that boundary to escaped descendants. It would require deployment support and a separate fallback, and the test environment exposes only a read-only cgroup mount. The supported media operation contract retains process groups and Windows Jobs. The [supervision contract](../SUPERVISION.md#verification) records the pipe-pressure measurements and fixture deadline.

### Consequences

* Good: One report protocol covers search, encode, and remux. Direct probes share their cancellation and process supervision.
* Good: One owner joins each worker. Faults remain distinct from ordinary cancellation and cleanup failures retain available context.
* Bad: Cooperative worker operations and escaped descendants can extend settlement beyond a caller's polling deadline.
* Bad: A successful process report covers the platform containment unit and reaped leader. Windows wait and POSIX groups retain their documented limits.

## More information

[ADR-021](021-own-media-operation-processes.md) defines the external operation boundary. See the [app lifecycle](../design/lifecycle.md), [supervision contract](../SUPERVISION.md), and [queue contract](../QUEUE.md#stopping-and-containment).
