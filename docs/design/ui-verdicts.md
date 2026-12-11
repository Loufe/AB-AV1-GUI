# UI design verdicts

Production desktop presentation rules for the five views.

- **D2, theme ownership**: The desktop owns theme state. The light and dark palettes apply to all views.
- **D3, component styles**: Shared controls and tables use one theme and density across views.
- **D5, state layer and view isolation**: The engine owns durable and runtime facts. The native desktop applies the Rust folds to the ordered stream. Each view retains its own presentation state.
- **D6, queue drag**: Reorder operates on pending items. A multi-selection moves as one stable block. The table supplies the selected identities and drop position, and the driver commits the full pending permutation.
- **D7, statistics charts**: `chart-1` is the identity orange; the remaining series are hue-spaced for adjacent-series contrast at matched lightness.
- **D8, information access**: essential information is reachable by keyboard, never by hover alone, and displayed values use fixed unambiguous formats (dates render as `YYYY-MM-DD`).
- **D9, settings**: Users edit a draft and save the complete validated object. The engine publishes committed settings after persistence.
- **D10, widget verification**: Test native interactions through the renderer-independent egui harness and exercise the installed desktop separately.
- **D11, presentation language**: status columns use text colour and weight plus at most one small icon, no pill chips. Estimates step down a three-state confidence ramp (exact after analyze, muted estimate after scan, blank before) replacing the `~`/`~~` jargon; estimated times explain their basis on demand. Reasons ride the item they describe, and every view has a named empty/first-run state.

Review both light and dark themes on the installed desktop.
