//! Policy rules: pure functions and types, no I/O and no database.
//!
//! Informed-PIT 3 runs three paper policies side by side on the same candidates under one prefilter (R5):
//! Q0 is the rules alone, Q1 adds a Haiku dossier and a Sonnet decision, Q2 the same dossier and a Haiku
//! decision. Every buy opens two shadow fills (a resting maker order and a taker book walk). The paper
//! ledger, the maker simulation and the investigator call into this module so the rules live in one place.

use crate::kalshi::Side;
use crate::llm::Model;

/// R5 prefilter: the side price (cents) must lie in `[R5_MIN_SIDE_C, R5_MAX_SIDE_C]`, both inclusive.
pub const R5_MIN_SIDE_C: f64 = 25.0;
pub const R5_MAX_SIDE_C: f64 = 60.0;
/// R5 prefilter: the market must close at least this many hours from now.
pub const R5_MIN_HOURS_TO_CLOSE: i64 = 24;
/// R5 prefilter: a largest single print of this many contracts or more rejects the candidate.
pub const R5_MAX_PRINT: i64 = 1_000;
/// The maker (resting) limit is the side mid, rounded up, plus this many cents.
pub const LIMIT_MAKER_OFFSET_C: u32 = 2;
/// The taker (book walk) limit is the side mid, rounded up, plus this many cents.
pub const LIMIT_TAKER_OFFSET_C: u32 = 3;
/// Fixed risk per trade in cents (15 USD); contracts = floor(RISK_C / side mid in cents).
pub const RISK_C: i64 = 1_500;
/// A fixed-risk size below this many contracts is not worth trading and becomes 0.
pub const MIN_CONTRACTS: i64 = 5;
/// Most simultaneously open positions (open trades plus pending maker orders) per event and policy, counted
/// per fill kind.
pub const MAX_OPEN_PER_EVENT: i64 = 2;
/// A resting maker order expires this long after it was placed.
pub const MAKER_WAIT_S: i64 = 4 * 3600;
/// Q1/Q2: the model's probability must beat the maker limit price (as a fraction) by this margin.
pub const PROB_MARGIN: f64 = 0.03;

/// Tolerance for float comparisons at exact boundaries (0.62 + 0.03 is 0.65 only up to rounding).
const EPS: f64 = 1e-9;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Policy {
    Q0,
    Q1,
    Q2,
}

impl Policy {
    /// Every policy in reporting order, which is also the order the investigator runs them in.
    pub const ALL: [Policy; 3] = [Policy::Q0, Policy::Q1, Policy::Q2];

    pub fn as_str(self) -> &'static str {
        match self {
            Policy::Q0 => "Q0",
            Policy::Q1 => "Q1",
            Policy::Q2 => "Q2",
        }
    }

    /// Q1 and Q2 decide with a model call on the dossier; Q0 decides on the rules alone.
    pub fn uses_llm(self) -> bool {
        self.decision_model().is_some()
    }

    /// The model that makes the policy's decision, if any.
    pub fn decision_model(self) -> Option<Model> {
        match self {
            Policy::Q0 => None,
            Policy::Q1 => Some(Model::Sonnet),
            Policy::Q2 => Some(Model::Haiku),
        }
    }
}

/// How a paper trade was filled: a resting order resolved from the trade tape, or a walk of the live book.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FillKind {
    Maker,
    Taker,
}

impl FillKind {
    pub const ALL: [FillKind; 2] = [FillKind::Maker, FillKind::Taker];

    pub fn as_str(self) -> &'static str {
        match self {
            FillKind::Maker => "maker",
            FillKind::Taker => "taker",
        }
    }

    /// The kind stored as `paper_trades.fill_kind` (`maker` or `taker`); `None` for anything else.
    pub fn parse(s: &str) -> Option<FillKind> {
        match s {
            "maker" => Some(FillKind::Maker),
            "taker" => Some(FillKind::Taker),
            _ => None,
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

/// R5 prefilter. Returns the first failing check, in this order:
/// `side_price`, `closes_too_soon`, `tracker`, `big_print`.
pub fn prefilter(i: &PrefilterInput) -> Result<(), &'static str> {
    // `contains` is false for NaN, so a missing price fails here.
    if !(R5_MIN_SIDE_C..=R5_MAX_SIDE_C).contains(&i.side_mid_c) {
        return Err("side_price");
    }
    if i.close_ts - i.now < R5_MIN_HOURS_TO_CLOSE * 3600 {
        return Err("closes_too_soon");
    }
    if i.series_tag == "tracker" {
        return Err("tracker");
    }
    if i.max_print >= R5_MAX_PRINT {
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

fn limit_with_offset(side_mid_c: f64, offset_c: u32) -> u32 {
    let raw = side_mid_c.ceil() as i64 + offset_c as i64;
    raw.clamp(1, 99) as u32
}

/// Maker limit price in cents: side mid rounded up plus [`LIMIT_MAKER_OFFSET_C`], clamped to 1..=99.
pub fn limit_maker_c(side_mid_c: f64) -> u32 {
    limit_with_offset(side_mid_c, LIMIT_MAKER_OFFSET_C)
}

/// Taker limit price in cents: side mid rounded up plus [`LIMIT_TAKER_OFFSET_C`], clamped to 1..=99.
pub fn limit_taker_c(side_mid_c: f64) -> u32 {
    limit_with_offset(side_mid_c, LIMIT_TAKER_OFFSET_C)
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

/// SplitMix64 of `z`: a fixed, well-mixed 64-bit hash (no dependency, same answer on every machine).
fn splitmix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Whether candidate `candidate_id` is in the shadow sample for a failed R5 (`PIT_SAMPLE_NON_R5`): a fixed
/// hash of the id as a number in `[0, 1)` under `rate`. Deterministic per id, monotone in the rate; a rate of
/// 0 or less never samples.
pub fn sampled(candidate_id: i64, rate: f64) -> bool {
    if rate <= 0.0 {
        return false;
    }
    let u01 = (splitmix64(candidate_id as u64) >> 11) as f64 / (1u64 << 53) as f64;
    u01 < rate
}

/// What a Q1/Q2 decision call said, in the policy's terms.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LlmVerdict {
    /// `buy` with the model's probability that the move's side resolves in its favour.
    Buy(f64),
    /// `no_buy` with the model's probability.
    NoBuy(f64),
    /// The reply did not validate (decision or probability out of range).
    BadOutput,
}

/// Why `decide` declined to buy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The R5 prefilter failed; carries its reason (`side_price`, ...).
    Prefilter(&'static str),
    /// Q1/Q2 without a decision call (no dossier, refused or failed call).
    NoDecision,
    /// The model said `no_buy`.
    LlmNoBuy,
    /// The model's reply did not validate.
    BadOutput,
    /// The model said `buy` but its probability does not clear limit + margin.
    Probability,
}

impl Reason {
    /// The string stored in the ledger, e.g. `prefilter:side_price`, `llm_no_buy`.
    pub fn as_string(&self) -> String {
        match self {
            Reason::Prefilter(why) => format!("prefilter:{why}"),
            Reason::NoDecision => "no_decision".into(),
            Reason::LlmNoBuy => "llm_no_buy".into(),
            Reason::BadOutput => "bad_output".into(),
            Reason::Probability => "probability".into(),
        }
    }
}

/// Decide whether a policy buys. `Ok(())` = buy.
///
/// Every policy needs the prefilter. Q0 then buys. Q1/Q2 need a decision (`None` is [`Reason::NoDecision`])
/// that validated, said `buy`, and whose probability clears `limit_c` (the maker limit) plus the margin.
pub fn decide(
    policy: Policy,
    prefilter: Result<(), &'static str>,
    llm: Option<&LlmVerdict>,
    limit_c: u32,
) -> Result<(), Reason> {
    prefilter.map_err(Reason::Prefilter)?;
    if !policy.uses_llm() {
        return Ok(());
    }
    match llm.ok_or(Reason::NoDecision)? {
        LlmVerdict::BadOutput => Err(Reason::BadOutput),
        LlmVerdict::NoBuy(_) => Err(Reason::LlmNoBuy),
        LlmVerdict::Buy(p) if probability_clears(*p, limit_c) => Ok(()),
        LlmVerdict::Buy(_) => Err(Reason::Probability),
    }
}
