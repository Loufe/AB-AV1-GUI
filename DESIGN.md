# CRFty design guide

Make the next action, its scope and its consequences clear. Keep frequent tasks fast by mouse and keyboard. Give files and results most of the window.

## Functional desktop design

- Use alignment, spacing and type to show which controls belong together. Add a border or background only when it clarifies a boundary. Avoid nested cards, decorative gradients and repeated icons.
- Lead with the result that matters for the task. Group related numbers under it. For example, show space saved with the input and output sizes together.
- When space is tight, keep file identity, action scope and the values people compare visible. Move secondary metadata into details first. Use wider windows for side-by-side comparisons and taller windows for more rows.
- Show how many files a batch action covers and whether it includes hidden files. Make consequences such as replacing originals visible beside the action before it runs.
- Put errors beside the affected field or file. Give a recovery action when one exists. If the problem is in another view, provide a way to reach it.

## Layout and colour

- Keep status and counts beside the heading when space permits. Group related controls and align labels, values and panel edges.
- Use the [shared controls](crates/crfty-desktop/src/ui/mod.rs) and [desktop theme](crates/crfty-desktop/src/ui/theme.rs). The theme owns typography, spacing, density and colours for egui and Fastframe.
- Reserve orange for the primary action and current view. Use blue for selection and activity, green for success, amber for warnings and red for failure. Pair colour with text.
- Give an item's status the same label and colour in every view. Converted, remuxed and analyzed are green, stopped and interrupted are amber and failed is red. Mute pending, skipped and not worthwhile. Keep blue for work in progress.
- Measure available space in logical points after display scaling. See the [responsive layout proposal](docs/design/responsive-layout.md) for alternatives by view.
- Queue, Analysis and History share the [resizable inspector](crates/crfty-desktop/src/ui/inspector.rs). Place details beside the table when its comparison columns still fit. Otherwise place them below. Remember width and height separately.
- Keep text sizes stable as the window grows. Use subtle alternating rows and check text contrast on selected and hovered rows in both themes.

## Actions and labels

- Give each workspace one primary action. Use sentence case and a verb. Append an ellipsis when the action needs more input, as in **Choose folders…**.
- Use the [shared split button](crates/crfty-desktop/src/ui/controls.rs) for a default action with alternatives. Keep its menu accessible when only the default action is unavailable. **Scan selected (12)** includes selected files hidden by filters. **Scan all** and **Scan visible** apply once and preserve the selection. Visible includes every file matching the filter, even outside the scroll area. Follow the same rule for Analyze and Convert.
- Keep labels for first use, scope and destructive actions. Use `ui::tool` for familiar icons with accessible names and tooltips on hover and keyboard focus.
- Use the same eligibility rules and command for buttons, menus and shortcuts. Keep essential information visible without hover.

## Files and results

- The engine owns durable and runtime facts. Each view owns its presentation state. Keep selection actions near the table. Preserve row identity, selection and focus through filtering and live updates. Analysis and History share the filter and clear controls.
- Use short status text with at most one icon. Avoid pill badges. Give empty views a clear first action.
- Label predictions after analysis. Mute estimates and explain their basis on request. Use a dash for missing values. Right-align comparable numbers, show units and use `YYYY-MM-DD` for full dates.

## View conventions

- **Queue** shows progress for each active job and moves selected pending items as one ordered block. Keep cleanup in the ellipsis menu and confirm force stop separately. See [queue behaviour](docs/QUEUE.md).
- **Settings** groups related fields in a common label column. Save the validated draft together. Media tool paths apply when editing finishes and trigger a recheck.
- **Statistics** groups net savings, file counts and timing for one history source and its date span. Separate file totals from run outcomes. Distinguish overall savings by bytes from the mean per-file reduction. Show coverage when sizes are missing.
- Use decimal GB and GB/h. Processing time includes recorded quality searches and encoding in each cohort.
- Align adjacent panels and keep chart values available as text. Show codec counts and shares, including unknowns. Use activity and success colours for the reduction histogram and flag larger outputs separately.

## Verification

Check interactions in the egui harness and inspect the native app with synthetic data. F1 opens shortcuts and the debug component gallery. Check both themes and densities, keyboard access, long names, hidden selections, missing tools and interrupted work. Exercise native pickers when affected.

Use realistic batch sizes with partial results and mixed outcomes. At the smallest window size, check that users can tell which files an action affects and what it does without hovering.

Keep the [application mark](crates/crfty-desktop/icons/icon.svg), 512-pixel `icon.png` and multi-size `icon.ico` in sync. The Linux desktop entry must match the Wayland application ID and X11 class.
