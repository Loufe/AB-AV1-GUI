# Analysis table verdict

Status: stable reference

Keep the flat, virtualized table for Analysis. The fixture in [large-folder tests](../../crates/crfty-desktop/src/analysis/large_folder_tests.rs) models 50,000 files in 100 folders with repeated basenames, long paths, and a mix of discovered files, failed scans, stale searches, current predictions, and measured conversions. Filtering by a nested path found all 500 files in a folder. Sorting by savings kept measurements and current search predictions comparable and placed missing values last. The inspector showed the full path, flagged an unusable search and explained how to request a new prediction. These workflows used file ranges and path filters, with access to the same actions for selections beyond the rendered rows.

## Renderer evidence

The egui harness measured a debug build on an AMD Ryzen 5 5600X Linux host. Each sample includes egui layout and the AccessKit tree update. The nine steady frames with 50,000 selected files had a median of approximately 19 ms before the change and 4 ms after it. The current table computes the selection count during rendering and collects command IDs when the action is invoked. The measured single sort by savings took 45 ms, and a 128-row update to the sorted table took 67 ms.

The minimum window exposed an interaction between End and the inspector. The first selection revealed the last row using the old table height. The bottom inspector then shortened the table and moved that row out of view. The test now checks that the last file remains in the accessibility tree after the inspector opens. The fixture also checks range selection, selected files outside the filter, focus after a sorted update, and bounded row exposure at the [preview sizes](responsive-layout.md#preview-checks) in both themes and densities.

## Refresh and recovery

Local refreshes retain stable row IDs within a generation. A replacement clears selection and moves table focus to the new filter. Connected Analysis shows the last received page while the connection is recovering and disables file commands until a new page arrives. A matching server-scoped generation and page offset restore the existing selection and focus. Discovery of a new folder starts at its first page. A new host generation clears selection even when it reuses the same numeric row IDs. AccessKit tests exercise the labelled table, keyboard range selection, connection recovery, and keyboard retry of a failed scan.

The connected Linux app also opened a synthetic 50,000-file library using the native renderer. The server returned a 50-row page, with the folder total and all-files action scope visible at 780 × 520. The native check used X11 with software OpenGL. The accessibility checks exercised the generated AccessKit tree and actions. Screen-reader speech remains unverified.
