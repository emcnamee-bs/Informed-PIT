//! The Haiku research dossier (Task 3). This branch holds only the data types the decision call consumes;
//! the research call, base-rate cards and storage are built beside it and replace this file at the merge.

use serde::{Deserialize, Serialize};

/// One web source the dossier cites.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Source {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    pub published_at: Option<String>,
    pub published_ts: Option<i64>,
    pub timing_model: Option<String>,
    pub timing: String,
}

/// A scheduled event before the market closes that could resolve it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Catalyst {
    pub what: String,
    pub when_utc: Option<String>,
    pub source: Option<Source>,
}

/// What the research call found about one candidate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Dossier {
    pub already_explained: bool,
    pub explaining_sources: Vec<Source>,
    pub catalyst_before_close: bool,
    pub catalyst: Option<Catalyst>,
    /// `favours_move` | `against_move` | `silent`
    pub public_expectation: String,
    pub expectation_basis: String,
    pub expectation_sources: Vec<Source>,
    /// `data_feed` | `scheduled_decision` | `discretionary_event` | `other`
    pub market_type: String,
    pub summary: String,
    pub searches_used: i64,
}
