use crfty_core::{AnalysisRowId, AnalysisSelection, Operation};
use crfty_engine::{
    history_store::{Direction, Order},
    libraries::LibraryRole,
};
use serde_json::json;

use super::{HistoryFilter, Request};

#[test]
fn analysis_selection_round_trips_as_the_core_type() -> serde_json::Result<()> {
    let scan = Request::BasicScan {
        generation: "host-1".into(),
        selection: AnalysisSelection::AllFiles,
    };
    let scan_json = json!({"basic_scan": {"generation": "host-1", "selection": "all_files"}});
    assert_eq!(serde_json::to_value(&scan)?, scan_json);
    assert_eq!(serde_json::from_value::<Request>(scan_json)?, scan);

    let enqueue = Request::Enqueue {
        generation: "host-1".into(),
        selection: AnalysisSelection::Selected {
            row_ids: vec![AnalysisRowId(12), AnalysisRowId(23)],
        },
        operation: Operation::Analyze,
        destination: None,
    };
    let enqueue_json = json!({"enqueue": {
        "generation": "host-1",
        "selection": {"selected": {"row_ids": [12, 23]}},
        "operation": "Analyze",
        "destination": null
    }});
    assert_eq!(serde_json::to_value(&enqueue)?, enqueue_json);
    assert_eq!(serde_json::from_value::<Request>(enqueue_json)?, enqueue);

    let scan_with_path = json!({"basic_scan": {
        "generation": "host-1",
        "selection": {"selected": {"row_ids": [12], "path": "/synthetic/input"}}
    }});
    assert!(serde_json::from_value::<Request>(scan_with_path).is_err());
    Ok(())
}

#[test]
fn history_and_browse_use_engine_values() -> serde_json::Result<()> {
    let history = Request::History {
        cursor: None,
        filter: HistoryFilter {
            search: String::new(),
            outcome: None,
            order: Order::Recorded,
            direction: Direction::Descending,
        },
    };
    let history_json = json!({"history": {
        "cursor": null,
        "filter": {"search": "", "outcome": null, "order": "Recorded", "direction": "Descending"}
    }});
    assert_eq!(serde_json::to_value(&history)?, history_json);
    assert_eq!(serde_json::from_value::<Request>(history_json)?, history);

    let browse = Request::Browse {
        role: LibraryRole::Output,
        directory: None,
        offset: 0,
    };
    let browse_json = json!({"browse": {"role": "output", "directory": null, "offset": 0}});
    assert_eq!(serde_json::to_value(&browse)?, browse_json);
    assert_eq!(serde_json::from_value::<Request>(browse_json)?, browse);
    Ok(())
}
