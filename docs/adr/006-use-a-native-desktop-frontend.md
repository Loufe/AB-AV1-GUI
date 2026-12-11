---
status: accepted
date: 2026-12-10
---

# Use a native desktop frontend

## Context and problem statement

CRFty needs one desktop interface for Windows and Linux. The application presents large live Analysis tables and a Queue with stable selection, keyboard actions, and block reorder. The engine and reducer already provide typed commands, ordered events, and shared folds. A desktop frontend must also remain responsive while the engine runs external tools and handles filesystem work.

## Decision drivers

* Support Windows and Linux from a single frontend with a choice of Linux renderers
* Keep one implementation of the domain transition and projection semantics
* Preserve table virtualization, keyboard focus, selection by stable identity, and labeled widgets
* Keep blocking desktop and filesystem work separate from rendering

## Considered options

* egui with eframe and Fastframe's table
* Zed’s UI framework with the Kit table or its dedicated grid
* A browser engine with an independently built frontend

## Decision outcome

Chosen option: **egui with eframe and Fastframe's table**. Fastframe can express selection and drag payloads by stable row keys and exposes accessibility semantics for virtualized tables. eframe supports native Linux Wayland and X11 and offers OpenGL and wgpu renderers. The desktop ships the OpenGL renderer and uses the stock egui API. Fastframe is pinned to a reviewed Git revision and resolved in `Cargo.lock`.

The desktop submits typed engine commands in process and drains an ordered channel. It applies the core folds directly. It owns only the view and interaction state. Commands that block run on owned workers, which settle before the engine shuts down.

### Consequences

* Good: Commands, results, and deltas use the same Rust types on both sides of the desktop boundary
* Good: Filesystem and media work can run while the window remains responsive
* Good: The frontend supports a Mesa software OpenGL path on Linux
* Bad: Native graphics drivers and desktop portals remain part of installation testing
* Bad: The desktop build omits the native AccessKit bridge, so operating-system screen readers cannot inspect its widget tree. Widget tree tests check labels, and installed desktop tests check keyboard behaviour.

## More information

See [Desktop commands and events](../design/event-stream.md) for the delivery contract and [Analysis](../ANALYSIS.md) for the live table workflow.
