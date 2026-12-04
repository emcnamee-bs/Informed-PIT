//! Policy rules: pure functions and types, no I/O and no database.
//!
//! Informed-PIT 2 runs four paper policies side by side on the same candidates:
//! P0 is the control (the run-1 rules, kept as they were), P1 is the R4 prefilter alone,
//! P2 adds a Sonnet bars-only review, P3 adds a Sonnet review with web search. The paper
//! ledger and the investigator call into this module so the rules live in exactly one place.

use crate::kalshi::Side;

/// R4 prefilter: the side price (cents) must lie in `[R4_MIN_SIDE_C, R4_MAX_SIDE_C]`, both inclusive.
pub const R4_MIN_SIDE_C: f64 = 45.0;
pub const R4_MAX_SIDE_C: f64 = 85.0;
/// R4 prefilter: the market must close at least this many hours from now.
pub const R4_MIN_HOURS_TO_CLOSE: i64 = 12;
/// R4 prefilter: a largest single print of this many contracts or more rejects the candidate.
pub const R4_MAX_PRINT: i64 = 1_000;
/// Limit orders rest at the side mid, rounded up, plus this many cents.
pub const LIMIT_OFFSET_C: u32 = 3;
/// Fixed risk per trade in cents (15 USD); contracts = floor(RISK_C / side mid in cents).
pub const RISK_C: i64 = 1_500;
/// A fixed-risk size below this many contracts is not worth trading and becomes 0.
pub const MIN_CONTRACTS: i64 = 5;
/// Most simultaneously open positions per event for the `Limit` fill rule.
pub const MAX_OPEN_PER_EVENT: i64 = 2;
/// P2/P3: Sonnet's probability must beat the limit price (as a fraction) by this margin.
pub const PROB_MARGIN: f64 = 0.05;

/// Tolerance for float comparisons at exact boundaries (0.65 + 0.05 is 0.7000000000000001).
const EPS: f64 = 1e-9;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Policy {
    P0,
    P1,
    P2,
    P3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewKind {
    BarsV1,
    BarsV2,
    Search,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillRule {
    /// Run-1 book walk: 25 contracts, max 92 c, 1 open per event.
    Run1BookWalk,
    /// Limit at mid + 3, fixed risk sizing, 2 open per event.
    Limit,
}

/// The order the investigator runs the policies in: P1 first (it needs no review, so it decides as soon as the
/// candidate is loaded, spec section 7), then P0, P2 and P3.
pub const RUN_ORDER: [Policy; 4] = [Policy::P1, Policy::P0, Policy::P2, Policy::P3];

impl Policy {
    /// Every policy in reporting order (P0..P3); the investigator runs them in [`RUN_ORDER`].
    pub const ALL: [Policy; 4] = [Policy::P0, Policy::P1, Policy::P2, Policy::P3];

    pub fn as_str(self) -> &'static str {
        match self {
            Policy::P0 => "P0",
            Policy::P1 => "P1",
            Policy::P2 => "P2",
            Policy::P3 => "P3",
        }
    }

    /// P0 is the control and skips the prefilter; the others apply it.
    pub fn uses_prefilter(self) -> bool {
        !matches!(self, Policy::P0)
    }

    /// Which review (if any) the policy needs before it can buy.
    pub fn review_kind(self) -> Option<ReviewKind> {
        match self {
            Policy::P0 => Some(ReviewKind::BarsV1),
            Policy::P1 => None,
            Policy::P2 => Some(ReviewKind::BarsV2),
            Policy::P3 => Some(ReviewKind::Search),
        }
    }

    pub fn fill(self) -> FillRule {
        match self {
            Policy::P0 => FillRule::Run1BookWalk,
            _ => FillRule::Limit,
        }
    }
}

pub struct PrefilterInput<'a> {
    /// Mid price of the side being bought, in cents.
    pub side_mid_c: f64,
    pub close_ts: i64,
    pub now: i64,
    pub series_tag: &'a str,
    /// Largest single trade print (contracts) seen on the market.
    pub max_print: i64,
}

/// R4 prefilter. Returns the first failing check, in this order:
/// `side_price`, `closes_too_soon`, `data_feed`, `big_print`.
pub fn prefilter(i: &PrefilterInput) -> Result<(), &'static str> {
    // `contains` is false for NaN, so a missing price fails here.
    if !(R4_MIN_SIDE_C..=R4_MAX_SIDE_C).contains(&i.side_mid_c) {
        return Err("side_price");
    }
    if i.close_ts - i.now < R4_MIN_HOURS_TO_CLOSE * 3600 {
        return Err("closes_too_soon");
    }
    if i.series_tag == "data_feed" {
        return Err("data_feed");
    }
    if i.max_print >= R4_MAX_PRINT {
        return Err("big_print");
    }
    Ok(())
}

/// Price of the bought side in cents given the Yes mid.
pub fn side_price(direction: Side, yes_mid_c: f64) -> f64 {
    match direction {
        Side::Yes => yes_mid_c,
        Side::No => 100.0 - yes_mid_c,
    }
}

/// Limit price in cents: side mid rounded up plus `LIMIT_OFFSET_C`, clamped to 1..=99.
pub fn limit_c(side_mid_c: f64) -> u32 {
    let raw = side_mid_c.ceil() as i64 + LIMIT_OFFSET_C as i64;
    raw.clamp(1, 99) as u32
}

/// Contracts for a fixed `RISK_C` risk at the side mid; 0 when under `MIN_CONTRACTS`.
pub fn fixed_risk_contracts(side_mid_c: f64) -> i64 {
    if side_mid_c <= 0.0 {
        return 0;
    }
    let n = (RISK_C as f64 / side_mid_c).floor() as i64;
    if n < MIN_CONTRACTS {
        0
    } else {
        n
    }
}

/// True when `probability` is at least (`>=`) the limit price (as a fraction) plus `PROB_MARGIN`: the spec's
/// "clears" counts equality as clearing (with [`EPS`] tolerance for float rounding at the boundary).
pub fn probability_clears(probability: f64, limit_c: u32) -> bool {
    probability >= limit_c as f64 / 100.0 + PROB_MARGIN - EPS
}

/// The parts of a Sonnet (or Haiku) review the decision needs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReviewOutcome {
    pub decision_buy: bool,
    pub explained: bool,
    pub hallucination: bool,
    pub side_matches: bool,
    pub ticker_ok: bool,
    pub probability: Option<f64>,
}

/// Why `decide` declined to buy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The R4 prefilter failed; carries its reason (`side_price`, ...).
    Prefilter(&'static str),
    NoReview,
    SonnetNoBuy,
    Hallucination,
    SonnetSaysExplained,
    SideMismatch,
    BadTicker,
    /// Probability missing on P2/P3.
    BadOutput,
    /// Probability does not clear limit + margin (P2/P3).
    Probability,
}

impl Reason {
    /// The string stored in the ledger, e.g. `prefilter:side_price`, `sonnet_no_buy`.
    pub fn as_string(&self) -> String {
        match self {
            Reason::Prefilter(why) => format!("prefilter:{why}"),
            Reason::NoReview => "no_review".into(),
            Reason::SonnetNoBuy => "sonnet_no_buy".into(),
            Reason::Hallucination => "hallucination".into(),
            Reason::SonnetSaysExplained => "sonnet_says_explained".into(),
            Reason::SideMismatch => "side_mismatch".into(),
            Reason::BadTicker => "bad_ticker".into(),
            Reason::BadOutput => "bad_output".into(),
            Reason::Probability => "probability".into(),
        }
    }
}

/// Decide whether a policy buys. `Ok(())` = buy.
///
/// P0 ignores the prefilter and the probability and needs a clean review. P1 needs only the
/// prefilter. P2/P3 need the prefilter, a clean review, and a probability that clears the limit.
pub fn decide(
    policy: Policy,
    prefilter: Result<(), &'static str>,
    review: Option<&ReviewOutcome>,
    limit: u32,
) -> Result<(), Reason> {
    if policy.uses_prefilter() {
        prefilter.map_err(Reason::Prefilter)?;
    }
    if policy == Policy::P1 {
        return Ok(());
    }
    let r = review.ok_or(Reason::NoReview)?;
    if !r.decision_buy {
        return Err(Reason::SonnetNoBuy);
    }
    if r.hallucination {
        return Err(Reason::Hallucination);
    }
    if r.explained {
        return Err(Reason::SonnetSaysExplained);
    }
    if !r.side_matches {
        return Err(Reason::SideMismatch);
    }
    if !r.ticker_ok {
        return Err(Reason::BadTicker);
    }
    if policy == Policy::P0 {
        return Ok(());
    }
    let p = r.probability.ok_or(Reason::BadOutput)?;
    if probability_clears(p, limit) {
        Ok(())
    } else {
        Err(Reason::Probability)
    }
}
