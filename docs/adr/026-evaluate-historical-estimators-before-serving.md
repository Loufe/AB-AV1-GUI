---
status: accepted
date: 2026-12-13
---

# Evaluate historical estimators before serving

## Context and problem statement

Before a search, identical media metadata can describe conversion work that varies in duration and output size. A historical model needs comparable evidence and measured error before its results can guide action. History preserves immutable evidence, while estimation projects from it at particular points in the workflow.

## Decision drivers

- Show only estimates with qualified evidence.
- Preserve pre-run and post-search boundaries.
- Account for differences in toolchain, profile, and execution environment.
- Keep current file state and queue decisions independent of historical predictions.

## Considered options

- Publish the codec and resolution median ladder with global fallback.
- Publish a kernel-weighted quantile model once it passes preregistered checks against held-out source works.
- Expose only the applicable search prediction and active-phase progress indefinitely.

## Decision outcome

Use the kernel-weighted quantile candidate. It can express continuously varying source similarity, cap repeated-source influence, and omit a value when suitable peers are too sparse. Ship each target only for cohorts that pass the [evaluation protocol](../design/estimation.md#evaluation-protocol). Retain the median ladder as the time comparator during evaluation. Historical size uses matched video-stream evidence with carried bytes accounted for, and V2 imports can supply only a separately weighted prior.

History owns admission. The estimator owns weighting and uncertainty. A bounded, pathless History read can establish a training horizon without changing observations or consulting current operational ledgers.

### Consequences

- A new installation and unsupported profiles have absent historical estimates. Applicable search predictions and active-phase ETA retain their own evidence paths.
- The evaluation requires measured outcomes, stage inputs, and source-work grouping. Deterministic tests can establish mechanics, eligibility, and read bounds.
- Qualifying fit scopes may differ by prediction target and compatible execution environment. Users see points for available values and a dash for absence.

## More information

[Estimation contract](../ESTIMATION.md), [History observation contract](../HISTORY.md), [ADR-024](024-record-one-observation-per-terminal-run.md), and [ADR-025](025-import-history-as-keyed-translated-observations.md).
