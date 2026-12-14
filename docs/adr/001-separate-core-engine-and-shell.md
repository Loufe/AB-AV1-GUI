---
status: accepted
date: 2026-07-19
---

# Separate Core, engine, and shell

## Context and problem statement

The Python application relies on conventions to keep conversion logic independent of Tkinter. V3 needs dependency boundaries that prevent domain code, process code, and desktop presentation from becoming coupled.

## Decision drivers

* Enforce architecture through the crate graph
* Keep domain logic deterministic and directly testable
* Keep the desktop toolkit replaceable
* Avoid a workspace split by topic rather than dependency boundary

## Considered options

* One application crate
* Many topic-oriented crates
* Core, engine, network and separate desktop and command-line entry points
* Run the engine as a separate daemon process (rejected: a tray-resident application would cover the same need at a fraction of the complexity)
* One executable with graphical and non-graphical launch modes

## Decision outcome

**Separate the domain, engine and network libraries from the two executable crates.** The engine supplies the same queue, recovery and History behaviour to a local window and a Linux service. A single executable would require the graphical toolkit on machines that only run the service.

`crfty-core` owns pure policy, folds and projections. `crfty-engine` owns I/O, processes and the shared read model. `crfty-network` exposes the controller and worker protocols. Neither library above core needs a GUI. The `crfty-desktop` crate builds the native `crfty` window. The `crfty-cli` crate builds `crfty-cli` for service, worker and queue commands.

### Consequences

* Good: The command-line program can build and run without the desktop toolkit
* Good: CI checks the command-line dependency tree on Linux and Windows
* Good: Core behaviour can be tested without runtime or operating-system fixtures
* Bad: Packaging and acceptance tests must select the right executable for each mode

## More information

See `docs/ARCHITECTURE.md` (the workspace layout and dependency rule) and ADR-002.
