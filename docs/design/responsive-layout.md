# Responsive layout

Queue, Analysis and History use the [shared inspector](../../crates/crfty-desktop/src/ui/inspector.rs) to place details beside or below the table. The sketches also include proposed layouts for the other views. The [design guide](../../DESIGN.md) covers current conventions.

## Layout rules

Start with the smallest window. Keep the primary action, scope and status visible. Allow vertical scrolling for secondary content. Add a column when both panes fit their labels, values and controls at the chosen density and zoom.

Use the space inside the window after navigation and toolbars. Keep text sizes stable while resizing. Preserve the active row, focus, scroll position and unsaved edits when moving a panel. Every task must remain available at the smallest size.

## View sketches

Each bracket represents a panel. A slash starts a new row.

| View | Narrow | Wide |
| --- | --- | --- |
| Queue | `[Jobs] / [Details]` | `[Jobs] [Selected job]` |
| Analysis | `[Files] / [Prediction]` | `[Files and savings] [Media details]` |
| History | `[Records] / [Result]` | `[Records] [Predicted vs measured]` |
| Statistics | `[Totals] / [Trend] / [Breakdowns]` | `[Totals] / [Trend] [Outcomes] / [Reduction] [Quality] [Codecs]` |
| Settings | `[Input] / [Output]` | `[Input] [Output]` |

Keep the table wide enough to identify files and compare results before opening a side inspector. Keep Settings groups in keyboard reading order with one save action.

## Statistics

Group net savings, file counts and timing in the summary. Keep quality results and codec shares available as text. Give the savings trend a full row when height permits. On wider windows, place related comparisons beside it. Keep dates informational.

The [statistics payload](../../crates/crfty-core/src/projection.rs) already supplies run totals, codec counts and reduction bins. VMAF and CRF histograms need distributions from the engine. Savings by codec or resolution need paired input and output sizes grouped by source. Show the number of qualifying files for each comparison.

## Preview checks

Compare the same synthetic data at 780 × 520, 1280 × 720, 1920 × 1080 and ultrawide sizes. Check 4K at 100% and 200% scaling. Resize across each layout change in both directions and check text, chart labels, selection and keyboard focus.
