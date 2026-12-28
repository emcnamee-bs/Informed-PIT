use informed_pit::kalshi::Side;
use informed_pit::llm::Model;
use informed_pit::policy::{
    decide, fixed_risk_contracts, limit_maker_c, limit_taker_c, prefilter, probability_clears,
    sampled, side_price, FillKind, LlmVerdict, Policy, PrefilterInput, Reason,
    LIMIT_MAKER_OFFSET_C, LIMIT_TAKER_OFFSET_C, MAKER_WAIT_S, MAX_OPEN_PER_EVENT, MIN_CONTRACTS,
    PROB_MARGIN, R5_MAX_PRINT, R5_MAX_SIDE_C, R5_MIN_HOURS_TO_CLOSE, R5_MIN_SIDE_C, RISK_C,
};

const NOW: i64 = 1_795_010_400;
const HOUR: i64 = 3_600;

fn input(side_mid_c: f64, hours_to_close: i64, tag: &str, max_print: i64) -> PrefilterInput<'_> {
    PrefilterInput {
        side_mid_c,
        close_ts: NOW + hours_to_close * HOUR,
        now: NOW,
        series_tag: tag,
        max_print,
    }
}

fn why(r: Result<(), Reason>) -> Result<(), String> {
    r.map_err(|e| e.as_string())
}

#[test]
fn r5_boundaries_inclusive() {
    assert_eq!((R5_MIN_SIDE_C, R5_MAX_SIDE_C), (25.0, 60.0));
    assert_eq!((R5_MIN_HOURS_TO_CLOSE, R5_MAX_PRINT), (24, 1_000));
    assert_eq!(prefilter(&input(25.0, 48, "news", 10)), Ok(()));
    assert_eq!(prefilter(&input(60.0, 48, "news", 10)), Ok(()));
    assert_eq!(prefilter(&input(24.9, 48, "news", 10)), Err("side_price"));
    assert_eq!(prefilter(&input(60.1, 48, "news", 10)), Err("side_price"));
    assert_eq!(
        prefilter(&input(f64::NAN, 48, "news", 10)),
        Err("side_price")
    );
    // Exactly 24 h passes; one second less fails.
    assert_eq!(prefilter(&input(45.0, 24, "news", 10)), Ok(()));
    let mut soon = input(45.0, 24, "news", 10);
    soon.close_ts -= 1;
    assert_eq!(prefilter(&soon), Err("closes_too_soon"));
    // Tags: tracker fails, data_feed and news pass.
    assert_eq!(prefilter(&input(45.0, 48, "tracker", 10)), Err("tracker"));
    assert_eq!(prefilter(&input(45.0, 48, "data_feed", 10)), Ok(()));
    assert_eq!(prefilter(&input(45.0, 48, "news", 10)), Ok(()));
    // Print 1000 fails, 999 passes.
    assert_eq!(prefilter(&input(45.0, 48, "news", 1_000)), Err("big_print"));
    assert_eq!(prefilter(&input(45.0, 48, "news", 999)), Ok(()));
}

#[test]
fn r5_reports_first_failure_in_order() {
    assert_eq!(
        prefilter(&input(70.0, 1, "tracker", 5_000)),
        Err("side_price")
    );
    assert_eq!(
        prefilter(&input(50.0, 1, "tracker", 5_000)),
        Err("closes_too_soon")
    );
    assert_eq!(
        prefilter(&input(50.0, 48, "tracker", 5_000)),
        Err("tracker")
    );
    assert_eq!(prefilter(&input(50.0, 48, "news", 5_000)), Err("big_print"));
}

#[test]
fn limit_prices_add_two_and_three() {
    assert_eq!((LIMIT_MAKER_OFFSET_C, LIMIT_TAKER_OFFSET_C), (2, 3));
    assert_eq!((limit_maker_c(41.5), limit_taker_c(41.5)), (44, 45));
    assert_eq!((limit_maker_c(98.0), limit_taker_c(98.0)), (99, 99));
    assert_eq!((limit_maker_c(0.2), limit_taker_c(0.2)), (3, 4));
    assert_eq!((limit_maker_c(-10.0), limit_taker_c(-10.0)), (1, 1));
    assert_eq!((limit_maker_c(60.0), limit_taker_c(60.0)), (62, 63));
}

#[test]
fn side_price_flips_for_no() {
    assert_eq!(side_price(Side::Yes, 62.5), 62.5);
    assert_eq!(side_price(Side::No, 62.5), 37.5);
}

#[test]
fn fixed_risk_sizes() {
    assert_eq!((RISK_C, MIN_CONTRACTS, MAX_OPEN_PER_EVENT), (1_500, 5, 2));
    assert_eq!(fixed_risk_contracts(45.0), 33);
    assert_eq!(fixed_risk_contracts(60.0), 25);
    assert_eq!(fixed_risk_contracts(25.0), 60);
    // 1500 / 320 = 4, below the 5-contract minimum.
    assert_eq!(fixed_risk_contracts(320.0), 0);
    assert_eq!(fixed_risk_contracts(0.0), 0);
    assert_eq!(fixed_risk_contracts(-5.0), 0);
}

#[test]
fn probability_margin_boundary_at_three_points() {
    assert_eq!(PROB_MARGIN, 0.03);
    // Limit 44: 0.47 clears, 0.46 does not (REVIEW FOCUS 3).
    assert!(probability_clears(0.47, 44));
    assert!(!probability_clears(0.46, 44));
    assert!(probability_clears(0.4700000001, 44));
    assert!(!probability_clears(0.469, 44));
    // Float rounding at the boundary: 0.62 + 0.03 is 0.65 only with tolerance.
    assert!(probability_clears(0.65, 62));
    assert!(!probability_clears(0.64, 62));
    assert!(probability_clears(0.95, 92));
}

#[test]
fn decide_q0_buys_on_prefilter_alone() {
    assert_eq!(decide(Policy::Q0, Ok(()), None, 44), Ok(()));
    // A verdict is ignored by Q0, even a bad one.
    assert_eq!(
        decide(Policy::Q0, Ok(()), Some(&LlmVerdict::BadOutput), 44),
        Ok(())
    );
    assert_eq!(
        why(decide(Policy::Q0, Err("tracker"), None, 44)),
        Err("prefilter:tracker".to_string())
    );
}

#[test]
fn decide_q1_q2_need_llm_buy_and_margin() {
    for p in [Policy::Q1, Policy::Q2] {
        assert_eq!(
            why(decide(p, Ok(()), None, 44)),
            Err("no_decision".to_string()),
            "{p:?}"
        );
        assert_eq!(
            why(decide(p, Ok(()), Some(&LlmVerdict::BadOutput), 44)),
            Err("bad_output".to_string())
        );
        assert_eq!(
            why(decide(p, Ok(()), Some(&LlmVerdict::NoBuy(0.9)), 44)),
            Err("llm_no_buy".to_string())
        );
        assert_eq!(
            why(decide(p, Ok(()), Some(&LlmVerdict::Buy(0.46)), 44)),
            Err("probability".to_string())
        );
        assert_eq!(decide(p, Ok(()), Some(&LlmVerdict::Buy(0.47)), 44), Ok(()));
        // A prefilter failure wins over everything.
        assert_eq!(
            why(decide(
                p,
                Err("closes_too_soon"),
                Some(&LlmVerdict::Buy(0.99)),
                44
            )),
            Err("prefilter:closes_too_soon".to_string())
        );
    }
}

#[test]
fn reason_strings() {
    assert_eq!(
        Reason::Prefilter("big_print").as_string(),
        "prefilter:big_print"
    );
    assert_eq!(Reason::NoDecision.as_string(), "no_decision");
    assert_eq!(Reason::LlmNoBuy.as_string(), "llm_no_buy");
    assert_eq!(Reason::BadOutput.as_string(), "bad_output");
    assert_eq!(Reason::Probability.as_string(), "probability");
}

#[test]
fn sampled_is_deterministic_and_rate_bounded() {
    for id in [1i64, 2, 1_000, 123_456_789] {
        assert!(!sampled(id, 0.0), "rate 0 never samples ({id})");
        assert!(!sampled(id, -0.5), "a negative rate never samples ({id})");
        assert!(sampled(id, 1.0), "rate 1 always samples ({id})");
        assert_eq!(sampled(id, 0.25), sampled(id, 0.25), "same id, same answer");
    }
    let hits = (1..=4000).filter(|&id| sampled(id, 0.25)).count();
    assert!((900..=1100).contains(&hits), "{hits} of 4000 at 25 %");
    // A candidate sampled at a lower rate is sampled at every higher rate (monotone in the rate).
    for id in 1..=200 {
        if sampled(id, 0.1) {
            assert!(sampled(id, 0.5), "{id}");
        }
    }
}

#[test]
fn policy_metadata() {
    assert_eq!(Policy::ALL, [Policy::Q0, Policy::Q1, Policy::Q2]);
    let names: Vec<&str> = Policy::ALL.iter().map(|p| p.as_str()).collect();
    assert_eq!(names, ["Q0", "Q1", "Q2"]);
    let llm: Vec<bool> = Policy::ALL.iter().map(|p| p.uses_llm()).collect();
    assert_eq!(llm, [false, true, true]);
    assert_eq!(Policy::Q0.decision_model(), None);
    assert_eq!(Policy::Q1.decision_model(), Some(Model::Sonnet));
    assert_eq!(Policy::Q2.decision_model(), Some(Model::Haiku));
    assert!(Policy::Q0 < Policy::Q1 && Policy::Q1 < Policy::Q2);
    assert_eq!(FillKind::ALL, [FillKind::Maker, FillKind::Taker]);
    assert_eq!(FillKind::Maker.as_str(), "maker");
    assert_eq!(FillKind::Taker.as_str(), "taker");
    assert_eq!(MAKER_WAIT_S, 4 * 3600);
}
