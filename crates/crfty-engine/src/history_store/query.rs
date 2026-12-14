use std::collections::BTreeSet;

pub use crfty_core::HistoryOutcome as OutcomeClass;
use crfty_core::ObservationId;
use serde::{Deserialize, Serialize};

use super::{HistoryReadError, number};
use rusqlite::types::Value;

pub(super) const MAX_PAGE_SIZE: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Order {
    Date,
    File,
    Before,
    After,
    Change,
    Quality,
    Took,
    Recorded,
}

impl Order {
    pub(super) fn column(self) -> &'static str {
        match self {
            Self::Date => "o.dated",
            Self::File => "p.file_name",
            Self::Before => "o.before_size",
            Self::After => "o.after_size",
            Self::Change => "o.change",
            Self::Quality => "o.quality",
            Self::Took => "o.took",
            Self::Recorded => "o.seq",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Ascending,
    Descending,
}

pub(super) fn outcome_text(outcome: OutcomeClass) -> &'static str {
    match outcome {
        OutcomeClass::Converted => "Converted",
        OutcomeClass::Remuxed => "Remuxed",
        OutcomeClass::NotWorthwhile => "NotWorthwhile",
        OutcomeClass::Analyzed => "Analyzed",
        OutcomeClass::Failed => "Failed",
        OutcomeClass::Stopped => "Stopped",
        OutcomeClass::Incomplete => "Incomplete",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QueryIdentity {
    order: Order,
    direction: Direction,
    outcomes: BTreeSet<OutcomeClass>,
    search: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Cursor {
    query: QueryIdentity,
    value: Value,
    seq: u64,
}

pub struct PageRequest<'a> {
    pub order: Order,
    pub direction: Direction,
    pub outcomes: Option<BTreeSet<OutcomeClass>>,
    pub search: Option<String>,
    pub after: Option<&'a Cursor>,
    pub limit: usize,
}

#[derive(Debug)]
pub struct Page {
    pub ids: Vec<ObservationId>,
    pub matched: u64,
    pub more: bool,
    pub revision: u64,
    pub next: Option<Cursor>,
}

pub(super) struct SqlQuery {
    pub(super) limit: usize,
    identity: QueryIdentity,
    pub(super) filter: String,
    pub(super) parameters: Vec<Value>,
    pub(super) following: String,
    pub(super) following_parameters: Vec<Value>,
    pub(super) ordering: String,
    pub(super) column: &'static str,
}

impl SqlQuery {
    pub(super) fn build(request: PageRequest<'_>) -> Result<Self, HistoryReadError> {
        if !(1..=MAX_PAGE_SIZE).contains(&request.limit) {
            return Err(HistoryReadError::InvalidLimit);
        }
        let identity = QueryIdentity {
            order: request.order,
            direction: request.direction,
            outcomes: request.outcomes.unwrap_or_else(|| {
                [
                    OutcomeClass::Converted,
                    OutcomeClass::Remuxed,
                    OutcomeClass::NotWorthwhile,
                    OutcomeClass::Analyzed,
                ]
                .into_iter()
                .collect()
            }),
            search: request.search.filter(|search| !search.is_empty()),
        };
        if request.after.is_some_and(|cursor| cursor.query != identity) {
            return Err(HistoryReadError::ForeignCursor);
        }
        let mut parameters = Vec::new();
        let outcome_filter = if identity.outcomes.is_empty() {
            "0".to_owned()
        } else {
            let placeholders = vec!["?"; identity.outcomes.len()].join(",");
            parameters.extend(
                identity
                    .outcomes
                    .iter()
                    .map(|outcome| Value::Text(outcome_text(*outcome).to_owned())),
            );
            format!("o.outcome IN ({placeholders})")
        };
        let filter = if let Some(search) = &identity.search {
            parameters.push(Value::Text(search.to_ascii_lowercase()));
            format!("({outcome_filter}) AND instr(p.file_name,?) > 0")
        } else {
            outcome_filter
        };
        let column = request.order.column();
        let (direction, comparison) = match request.direction {
            Direction::Ascending => ("ASC", ">"),
            Direction::Descending => ("DESC", "<"),
        };
        let mut following_parameters = parameters.clone();
        let following = match request.after {
            None => "1".to_owned(),
            Some(cursor) if cursor.value == Value::Null => {
                following_parameters.push(Value::Blob(number::unsigned(cursor.seq)));
                format!("{column} IS NULL AND o.seq < ?")
            }
            Some(cursor) => {
                following_parameters.extend([
                    cursor.value.clone(),
                    cursor.value.clone(),
                    Value::Blob(number::unsigned(cursor.seq)),
                ]);
                format!(
                    "{column} IS NULL OR {column} {comparison} ? OR ({column} = ? AND o.seq < ?)"
                )
            }
        };
        Ok(Self {
            limit: request.limit,
            identity,
            filter,
            parameters,
            following,
            following_parameters,
            ordering: format!("({column} IS NULL) ASC,{column} {direction},o.seq DESC"),
            column,
        })
    }

    pub(super) fn searches_files(&self) -> bool {
        self.identity.search.is_some()
    }

    pub(super) fn needs_paths(&self) -> bool {
        self.searches_files() || self.identity.order == Order::File
    }

    pub(super) fn sort_value(&self, row: &rusqlite::Row<'_>) -> super::Result<Value> {
        Ok(match self.identity.order {
            Order::File => row
                .get::<_, Option<String>>("sort_value")?
                .map_or(Value::Null, Value::Text),
            _ => row
                .get::<_, Option<Vec<u8>>>("sort_value")?
                .map_or(Value::Null, Value::Blob),
        })
    }

    pub(super) fn cursor(&self, value: Value, seq: u64) -> Cursor {
        Cursor {
            query: self.identity.clone(),
            value,
            seq,
        }
    }
}
