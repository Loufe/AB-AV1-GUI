use crfty_core::{ImportOrigin, TranslatedId};
use egui_kittest::{Harness, kittest::Queryable};

use super::*;

#[test]
fn history_import_conflict_details_are_bounded() -> Result<(), &'static str> {
    let conflicts = (0..CONFLICT_DETAIL_LIMIT + 2)
        .map(|number| {
            Ok(TranslatedId {
                origin: ImportOrigin::V2History,
                record_key: RecordKey::new(format!("{number:016x}"))?,
            })
        })
        .collect::<Result<_, &'static str>>()?;
    let summary = ImportSummary::from(ImportReport {
        inserted: 2,
        duplicates: 1,
        conflicts,
    });
    let mut harness = Harness::builder()
        .build_ui_state(|ui, summary: &mut ImportSummary| summary.show(ui), summary);
    harness.get_by_label("History import complete · Added 2 · Duplicates 1 · Conflicts 10");
    harness.get_by_label("Import conflict details").click();
    harness.run();
    for number in 0..CONFLICT_DETAIL_LIMIT {
        harness.get_by_label(&format!("{number:016x}"));
    }
    assert!(
        harness
            .query_by_label(&format!("{CONFLICT_DETAIL_LIMIT:016x}"))
            .is_none()
    );
    harness.get_by_label("Additional conflicts · 2");
    Ok(())
}

#[test]
fn history_import_failure_guidance_omits_diagnostics() {
    const PATH: &str = "/tmp/synthetic-private-export.json";
    let malformed = failure_message(ImportFailure::Invalid(ImportError::Malformed {
        detail: format!("invalid key {PATH}"),
    }));
    assert!(!malformed.contains(PATH));
    assert!(malformed.contains("Create a fresh export with tools/export_history_v3.py"));
    assert!(failure_message(ImportFailure::Rejected).contains("Create a fresh export"));
    assert!(failure_message(ImportFailure::Unavailable).contains("queue is idle"));
    let uncertain = failure_message(ImportFailure::Uncertain);
    assert!(uncertain.contains("retry with the same export"));
    assert!(uncertain.contains("skips duplicates"));
}
