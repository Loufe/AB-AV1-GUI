# crfty-network

Authenticated HTTP between a controller or worker and the coordinator. The [remote design](../../docs/design/distributed-execution.md) defines the host boundaries.

- Must not depend on a GUI toolkit; `crfty-desktop` and `crfty-cli` own their respective entry points.
- `wire` is the only serialized surface. Its values carry display names and opaque file references, never full filesystem paths, credentials, or process diagnostics.
- `host` holds the engine subscription and translates wire requests into engine commands. Keep queue, History, and Analysis policy in core or engine.
- Bound every header, request, response, connection count, and deadline with a constant in `http`.
- Log a failed engine read with context before answering; do not report it as a rejected request.
