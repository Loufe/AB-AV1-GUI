# crfty-desktop

- Use the engine's typed commands and events. Reuse the core folds and projections.
- Keep queue, History, and Analysis policy in core or engine. The desktop owns interaction, display, and keyboard focus.
- Use stable row keys through filtering and streaming updates. Analysis keys are scoped to the standing generation. Queue reorder submits a complete pending permutation through the engine.
- Keep filesystem work and engine waits off the renderer. A desktop worker settles before the engine shuts down.
- Essential actions are keyboard-accessible and information is readable independently of color or hover. Use accessible labels for tables and their rows.
- Define palette roles, type sizes, spacing and density in `src/ui/theme.rs`. Apply the same roles to egui and Fastframe. Reuse the controls, table builder, inspector, icons and shortcut handling in `src/ui/`.
- Keep the default action visible with its scope and count. An all-files menu override applies once. Use the same eligibility and command path for shortcuts, menus and visible actions.
- Follow the [design guide](../../DESIGN.md). For layout changes, review the [responsive layout proposal](../../docs/design/responsive-layout.md) and preview affected views at the listed sizes. Check both themes and densities at the minimum size.
