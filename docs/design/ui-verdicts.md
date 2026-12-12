# UI design verdicts

Production desktop presentation rules for the five views.

- **D2, theme ownership**: The desktop owns theme state. The light and dark palettes apply to all views.
- **D3, component styles**: Shared controls and tables use one theme and density across views.
- **D5, state layer and view isolation**: The engine owns durable and runtime facts. The native desktop applies the Rust folds to the ordered stream. Each view retains its own presentation state.
- **D6, queue drag**: Reorder operates on pending items. A multi-selection moves as one stable block. The table supplies the selected identities and drop position, and the driver commits the full pending permutation.
- **D7, statistics charts**: `chart-1` is the identity orange; the remaining series are hue-spaced for adjacent-series contrast at matched lightness.
- **D8, information access**: essential information is reachable by keyboard, never by hover alone, and displayed values use fixed unambiguous formats (dates render as `YYYY-MM-DD`).
- **D9, settings**: Users edit a draft and save the complete validated object. Media tool paths apply on field completion and trigger a recheck. The engine publishes committed settings after persistence.
- **D10, widget verification**: Test native interactions through the renderer-independent egui harness and exercise the installed desktop separately.
- **D11, presentation language**: status columns use text colour and weight plus at most one small icon, no pill chips. Estimates step down a three-state confidence ramp (labelled prediction after analysis, muted estimate when available, dash for missing data) replacing the `~`/`~~` jargon; estimated times explain their basis on demand. Reasons ride the item they describe, and every view has a named empty/first-run state.

Review both light and dark themes on the installed desktop.

## Shared presentation

[The desktop theme](../../crates/crfty-desktop/src/ui/theme.rs) defines semantic colours and typography for both egui and Fastframe. Orange marks the primary action and current view. Blue marks activity or selection. Green, amber and red reinforce the text of outcomes, warnings and failures. Charts and controls read the same palette.

| Logical points | Standard | Compact |
| --- | ---: | ---: |
| Body text | 14 | 13 |
| Table row and header | 28 | 24 |
| Controls | 28 | 24 |
| Horizontal gap | 6 | 4 |
| Workspace margin | 12 | 8 |

Use one prominent action per workspace. Place frequent alternatives on a labelled split button. Scan, Analyze and Convert name their scope and file count. Selection includes filtered rows. The chevron offers all files once and preserves the selection. Selection actions remain beside the table, with details in a resizable inspector. Queue cleanup lives in the ellipsis menu. Force stop requires a separate confirmation.

Keep counts and status beside the heading when space allows. Use the shared `ui::tool` for familiar icon actions with accessible names and tooltips on hover and keyboard focus. Keep labels for first use, task scope and destructive actions.

Use the same filter field and clear action in Analysis and History. Align related settings on a common label column. Put units beside measurements and align numbers on the right in comparison tables.

Statistics shows one History source at a time. Put conversion totals above the charts and separate file counts from run outcomes. Show measurement coverage when sizes are missing. Show the date span of recorded conversions beside the source. Distinguish overall savings (net bytes saved divided by input bytes) from the mean of per-file percentages. Use decimal GB for sizes and throughput. Imported V2 records only provide encoding time. Native processing time includes recorded quality searches.

Keep chart values available as text. Use the activity and success colours for the reduction histogram and flag larger outputs separately. Give the savings trend a full row when the window is tall enough. Show codec counts and shares alongside their bars, including files with missing codec data.

Align Statistics with the workspace edges. Size the report from available logical points after display scaling. Keep navigation and controls consistent across views. Use the space left after the summary and outcomes to size the charts. Align adjacent panels to the taller content, including extra codec rows.

Preview layout changes in native windows at 780 × 520, 1280 × 720, 1920 × 1080 and ultrawide sizes. Check both sides of layout breakpoints and compare 4K at 100% and 200% scaling. Use synthetic data and check chart labels, overflow and keyboard access.

Use F1 for the shortcut list and the debug component gallery. Test the smallest window at both densities, including keyboard navigation, a filtered selection, long names, missing tools and interrupted work. The desktop tests check contrast, keyboard access, navigation bounds and scope. Native previews should also exercise the system font scale and actual file picker.

The [SVG mark](../../crates/crfty-desktop/icons/icon.svg) supplies the 512-pixel window and launcher image `icon.png` and the Windows file `icon.ico` with sizes of 16, 24, 32, 48, 64, 128 and 256 pixels. Regenerate both assets when changing the mark. The Linux desktop entry matches the Wayland application ID and the X11 executable class.
