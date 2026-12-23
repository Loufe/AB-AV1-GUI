# Analysis table verdict

Status: stable reference

Keep the flat, virtualized table for Analysis. The fixture in [large-folder tests](../../crates/crfty-desktop/src/analysis/large_folder_tests.rs) models 50,000 files in 100 folders with repeated basenames, long paths, and a mix of discovered files, failed scans, stale searches, current predictions, and measured conversions. Filtering by a nested path found all 500 files in a folder. Sorting by savings kept measurements and current search predictions comparable and placed missing values last. The inspector showed the full path, flagged an unusable search and explained how to request a new prediction. These workflows used file ranges and path filters, with access to the same actions for selections beyond the rendered rows.

## Renderer evidence

The egui harness measured a debug build on an AMD Ryzen 5 5600X Linux host. Each sample includes egui layout and the AccessKit tree update. The nine steady frames with 50,000 selected files had a median of approximately 19 ms before the change and 4 ms after it. The current table computes the selection count during rendering and collects command IDs when the action is invoked. The measured single sort by savings took 45 ms, and a 128-row update to the sorted table took 67 ms.

At 780 × 520, pressing End revealed the last row before the bottom inspector shortened the table. This left the active row outside the accessibility tree. The [shared inspector](../../crates/crfty-desktop/src/ui/inspector.rs) brings it back into view when the table changes height or a live update moves the row. The harness checks End in Analysis, [Queue](../../crates/crfty-desktop/src/queue.rs) and [connected History](../../crates/crfty-desktop/src/remote/history.rs). The Analysis fixture also checks that the active row stays in the tree when its prediction becomes stale and the savings sort moves it. It covers range selection, filtered selections and bounded row exposure at the [preview sizes](responsive-layout.md#preview-checks) in both themes and densities.

The [cross-view test](../../crates/crfty-desktop/src/remote/tests/evidence.rs) follows one synthetic remux through Queue, Analysis and History by keyboard. Both inspectors show the same rotated dimensions, codec, duration and measured output across the preview sizes, themes and densities. Returning to Analysis preserves the selection. A failed scan labels the previous metadata and hides the measurement.

## Refresh and recovery

Local refreshes retain stable row IDs within a generation. A replacement clears selection and moves table focus to the new filter. Connected Analysis shows the last received page while the connection is recovering and disables file commands until a new page arrives. A matching server-scoped generation and page offset restore the existing selection and focus. Discovery of a new folder starts at its first page. A new host generation clears selection even when it reuses the same numeric row IDs. AccessKit tests exercise the labelled table, keyboard range selection, connection recovery, and keyboard retry of a failed scan.

The [connected Analysis tests](../../crates/crfty-desktop/src/remote/tests.rs) exercise keyboard submission of a new search for a stale prediction. Enter sends no command during recovery. After the server confirms the page, Analyze queues only the selected file in that generation.

The connected Linux app also opened a synthetic 50,000-file library using the native renderer. The server returned a 50-row page, with the folder total and all-files action scope visible at 780 × 520. The native check used X11 with software OpenGL.

## Cross-view checks

The [queue rejection test](../../crates/crfty-desktop/src/app/stream_tests.rs) rejects a stale reorder while the History table has keyboard focus. History keeps its focus and names the failing view. Returning to Queue shows the reason and the surviving selection. The same module checks that History reads nothing until it becomes the active view. One finished run marks History, Statistics and Analysis for refresh in a single [event drain](../../crates/crfty-desktop/src/runtime.rs).

The [connected reconnect test](../../crates/crfty-desktop/src/remote/tests.rs) makes a selection in Queue, Analysis and History in one window before the link fails. Every selection stays visible while its actions are disabled. Queue and Analysis enable the selected actions again once the server confirms their pages. History restarts at its first page, clears a record that the page does not list and keeps table focus.

The [ledger comparison](../../crates/crfty-core/src/observation.rs) folds 45,000 runs with live and recovered encodes, remuxes, unsuccessful outcomes and later failed retries. Each Analysis row and History record must report the same bytes, CRF and encode time. The Statistics, History and Analysis tests read codec counts and shares, the unknown remainder, units and the missing-value dash from table cells in the accessibility tree. These checks use the egui harness and synthetic state. Installed builds, Windows UI Automation and screen-reader speech still need the checks below.

## Native accessibility

A Linux development build ran under Xvfb with software OpenGL and a private D-Bus session. A client of the Assistive Technology Service Provider Interface (`AT-SPI`) found no application controls with the [AccessKit bridge](../adr/006-use-a-native-desktop-frontend.md) disabled. With the bridge enabled, the client could read all five navigation buttons. After Ctrl+3 it reported History as pressed and Queue as released.

The [synthetic store](../../crates/crfty-engine/src/history_store/workload.rs) contained 51 scrubbed records and an unreadable queue snapshot. The client found the **Conversion history** table, the search field, a pathless row and the range **1–50 of 51 records**. Invoking the **Next page** action through the accessibility bus exposed **51–51 of 51 records** and **Record 1 · Path unavailable, Converted**. The store verification passed after shutdown. This check covers Linux control discovery and activation. Windows UI Automation and screen-reader speech on both platforms still require [installed checks](../TESTING.md#check-native-accessibility).
