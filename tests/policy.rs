use informed_pit::kalshi::Side;
use informed_pit::policy::{
    decide, fixed_risk_contracts, limit_c, prefilter, probability_clears, side_price, FillRule,
    Policy, PrefilterInput, Reason, ReviewKind, ReviewOutcome,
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

fn good_review(probability: Option<f64>) -> ReviewOutcome {
    ReviewOutcome {
        decision_buy: true,
        explained: false,
        hallucination: false,
        side_matches: true,
        ticker_ok: true,
        probability,
    }
}

fn why(r: Result<(), Reason>) -> Result<(), String> {
    r.map_err(|e| e.as_string())
}

#[test]
fn nan_side_price_fails_the_prefilter() {
    assert_eq!(
        prefilter(&input(f64::NAN, 48, "news", 10)),
        Err("side_price")
    );
}

#[test]
fn run_order_puts_p1_first_and_all_stays_in_report_order() {
    use informed_pit::policy::RUN_ORDER;
    assert_eq!(RUN_ORDER, [Policy::P1, Policy::P0, Policy::P2, Policy::P3]);
    assert_eq!(
        Policy::ALL,
        [Policy::P0, Policy::P1, Policy::P2, Policy::P3]
    );
}

#[test]
fn prefilter_boundaries_inclusive() {
    assert_eq!(prefilter(&input(45.0, 24, "tracker", 10)), Ok(()));
    assert_eq!(prefilter(&input(85.0, 24, "tracker", 10)), Ok(()));
    assert_eq!(
        prefilter(&input(44.9, 24, "tracker", 10)),
        Err("side_price")
    );
    assert_eq!(
        prefilter(&input(85.1, 24, "tracker", 10)),
        Err("side_price")
    );
    // Exactly 12 h passes; one second less fails.
    assert_eq!(prefilter(&input(60.0, 12, "tracker", 10)), Ok(()));
    let mut soon = input(60.0, 12, "tracker", 10);
    soon.close_ts -= 1;
    assert_eq!(prefilter(&soon), Err("closes_too_soon"));
    // Print 1000 fails, 999 passes.
    assert_eq!(
        prefilter(&input(60.0, 24, "tracker", 1_000)),
        Err("big_print")
    );
    assert_eq!(prefilter(&input(60.0, 24, "tracker", 999)), Ok(()));
    // Tags.
    assert_eq!(prefilter(&input(60.0, 24, "tracker", 10)), Ok(()));
    assert_eq!(
        prefilter(&input(60.0, 24, "data_feed", 10)),
        Err("data_feed")
    );
}

#[test]
fn prefilter_reports_first_failure_in_order() {
    // Everything fails: side_price wins, then closes_too_soon, then data_feed.
    assert_eq!(
        prefilter(&input(10.0, 1, "data_feed", 5_000)),
        Err("side_price")
    );
    assert_eq!(
        prefilter(&input(60.0, 1, "data_feed", 5_000)),
        Err("closes_too_soon")
    );
    assert_eq!(
        prefilter(&input(60.0, 24, "data_feed", 5_000)),
        Err("data_feed")
    );
}

#[test]
fn side_price_flips_for_no() {
    assert_eq!(side_price(Side::Yes, 62.5), 62.5);
    assert_eq!(side_price(Side::No, 62.5), 37.5);
}

#[test]
fn fixed_risk_sizes() {
    assert_eq!(fixed_risk_contracts(45.0), 33);
    assert_eq!(fixed_risk_contracts(85.0), 17);
    assert_eq!(fixed_risk_contracts(89.0), 16);
    // 1500 / 320 = 4, below the 5-contract minimum.
    assert_eq!(fixed_risk_contracts(320.0), 0);
    assert_eq!(fixed_risk_contracts(0.0), 0);
    assert_eq!(fixed_risk_contracts(-5.0), 0);
}

#[test]
fn limit_price_adds_three() {
    assert_eq!(limit_c(61.5), 65);
    assert_eq!(limit_c(98.0), 99);
    assert_eq!(limit_c(60.0), 63);
    assert_eq!(limit_c(0.0), 3);
    assert_eq!(limit_c(-10.0), 1);
}

#[test]
fn probability_margin_boundary() {
    assert!(!probability_clears(0.69, 65));
    assert!(probability_clears(0.70, 65));
    assert!(probability_clears(0.95, 90));
    assert!(!probability_clears(0.94, 90));
}

#[test]
fn policy_metadata() {
    assert_eq!(
        Policy::ALL,
        [Policy::P0, Policy::P1, Policy::P2, Policy::P3]
    );
    let names: Vec<&str> = Policy::ALL.iter().map(|p| p.as_str()).collect();
    assert_eq!(names, ["P0", "P1", "P2", "P3"]);
    let pre: Vec<bool> = Policy::ALL.iter().map(|p| p.uses_prefilter()).collect();
    assert_eq!(pre, [false, true, true, true]);
    let kinds: Vec<Option<ReviewKind>> = Policy::ALL.iter().map(|p| p.review_kind()).collect();
    assert_eq!(
        kinds,
        [
            Some(ReviewKind::BarsV1),
            None,
            Some(ReviewKind::BarsV2),
            Some(ReviewKind::Search)
        ]
    );
    assert_eq!(Policy::P0.fill(), FillRule::Run1BookWalk);
    for p in [Policy::P1, Policy::P2, Policy::P3] {
        assert_eq!(p.fill(), FillRule::Limit);
    }
}

#[test]
fn decide_p0_ignores_prefilter_and_probability() {
    let pf_fail = Err("side_price");
    // Buys despite a failed prefilter and no probability.
    assert_eq!(
        decide(Policy::P0, pf_fail, Some(&good_review(None)), 65),
        Ok(())
    );
    // Missing review.
    assert_eq!(
        why(decide(Policy::P0, Ok(()), None, 65)),
        Err("no_review".to_string())
    );
    // Review checks still apply.
    let mut r = good_review(None);
    r.decision_buy = false;
    assert_eq!(
        why(decide(Policy::P0, Ok(()), Some(&r), 65)),
        Err("sonnet_no_buy".to_string())
    );
}

#[test]
fn decide_p1_buys_on_prefilter_alone() {
    assert_eq!(decide(Policy::P1, Ok(()), None, 65), Ok(()));
    // Ignores a bad review.
    let mut r = good_review(None);
    r.decision_buy = false;
    r.hallucination = true;
    assert_eq!(decide(Policy::P1, Ok(()), Some(&r), 65), Ok(()));
    assert_eq!(
        why(decide(Policy::P1, Err("big_print"), None, 65)),
        Err("prefilter:big_print".to_string())
    );
}

#[test]
fn decide_p2_p3_prefilter_failure_wins() {
    for p in [Policy::P2, Policy::P3] {
        assert_eq!(
            why(decide(
                p,
                Err("closes_too_soon"),
                Some(&good_review(Some(0.99))),
                65
            )),
            Err("prefilter:closes_too_soon".to_string())
        );
    }
}

#[test]
fn decide_p3_needs_probability_margin() {
    assert_eq!(
        why(decide(
            Policy::P3,
            Ok(()),
            Some(&good_review(Some(0.69))),
            65
        )),
        Err("probability".to_string())
    );
    assert_eq!(
        decide(Policy::P3, Ok(()), Some(&good_review(Some(0.70))), 65),
        Ok(())
    );
    assert_eq!(
        why(decide(Policy::P2, Ok(()), Some(&good_review(None)), 65)),
        Err("bad_output".to_string())
    );
}

#[test]
fn decide_review_checks_run_in_order() {
    let mut r = ReviewOutcome {
        decision_buy: false,
        explained: true,
        hallucination: true,
        side_matches: false,
        ticker_ok: false,
        probability: None,
    };
    let mut seen = Vec::new();
    for step in 0..5 {
        seen.push(why(decide(Policy::P2, Ok(()), Some(&r), 65)).unwrap_err());
        match step {
            0 => r.decision_buy = true,
            1 => r.hallucination = false,
            2 => r.explained = false,
            3 => r.side_matches = true,
            _ => {}
        }
    }
    assert_eq!(
        seen,
        [
            "sonnet_no_buy",
            "hallucination",
            "sonnet_says_explained",
            "side_mismatch",
            "bad_ticker"
        ]
    );
    assert_eq!(
        why(decide(Policy::P2, Ok(()), None, 65)),
        Err("no_review".to_string())
    );
}

#[test]
fn reason_strings_match_the_brief() {
    assert_eq!(
        Reason::Prefilter("data_feed").as_string(),
        "prefilter:data_feed"
    );
    assert_eq!(Reason::NoReview.as_string(), "no_review");
    assert_eq!(Reason::SonnetNoBuy.as_string(), "sonnet_no_buy");
    assert_eq!(Reason::Hallucination.as_string(), "hallucination");
    assert_eq!(
        Reason::SonnetSaysExplained.as_string(),
        "sonnet_says_explained"
    );
    assert_eq!(Reason::SideMismatch.as_string(), "side_mismatch");
    assert_eq!(Reason::BadTicker.as_string(), "bad_ticker");
    assert_eq!(Reason::BadOutput.as_string(), "bad_output");
    assert_eq!(Reason::Probability.as_string(), "probability");
}
