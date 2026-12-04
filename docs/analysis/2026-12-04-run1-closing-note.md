# Run 1 closing note (2026-12-04)

Run 1 (started 2026-11-19 21:23 UTC) was retired on day 16, before its 30 days, after the day-15 analysis (see 2026-12-04-run1-day15-analysis.md) showed its news leg never worked. The service was stopped and ~/informed-pit-data on mini-mac was moved, read-only, to ~/archive/informed-pit-run1-RETIRED-2026-12-04. Its 7 open paper trades were left unsettled in the archive. Below is the exact verdict and status output of the run-1 binary at stop time (the haiku/sonnet lights read down only because the CLI was run without the settings file, a known false reading).

```
=== verdict ===
{
  "label": "SHUT OFF",
  "n": 37,
  "voids": 1,
  "events": 37,
  "pnl_c": -4476,
  "mean_c_per_contract": -4.838918918918919,
  "ci_lo": -20.109189189189188,
  "ci_hi": 10.80864864864865,
  "provisional": true
}
=== status ===
{
  "cap_hit": false,
  "current_task": "watching 300 markets",
  "day": 16,
  "funnel": {
    "math_pit": 298,
    "paper_buys": 47,
    "to_sonnet": 297
  },
  "lights": {
    "haiku": "down",
    "newsapi": "off",
    "rss": "ok",
    "scorer": "ok",
    "settlement": "ok",
    "sonnet": "down",
    "watcher": "ok"
  },
  "newsapi": {
    "fallbacks_today": 0,
    "tokens_remaining": 2000,
    "tokens_today": 0
  },
  "paused": false,
  "phase": "active",
  "run_end": 1797715419,
  "run_start": 1795123419,
  "score_hist": [
    {
      "from": 40,
      "n": 2048,
      "to": 50
    },
    {
      "from": 50,
      "n": 7884,
      "to": 60
    },
    {
      "from": 60,
      "n": 3792,
      "to": 70
    },
    {
      "from": 70,
      "n": 15147,
      "to": 80
    },
    {
      "from": 80,
      "n": 186,
      "to": 90
    },
    {
      "from": 90,
      "n": 25,
      "to": 100
    }
  ],
  "series": {
    "days": [
      {
        "ci_hi_c": null,
        "ci_lo_c": null,
        "date": "2026-11-19",
        "math_pit": 0,
        "net_after_costs_cum_c": 0,
        "open_mtm_c": 0,
        "paper_buys": 0,
        "pnl_cum_c": 0,
        "pnl_per_contract_cum_c": null,
        "spend_cum_usd": 0.0,
        "to_sonnet": 0,
        "win_rate_cum": null
      },
      {
        "ci_hi_c": null,
        "ci_lo_c": null,
        "date": "2026-11-20",
        "math_pit": 17,
        "net_after_costs_cum_c": -16,
        "open_mtm_c": -2022,
        "paper_buys": 3,
        "pnl_cum_c": 0,
        "pnl_per_contract_cum_c": null,
        "spend_cum_usd": 0.1602513,
        "to_sonnet": 17,
        "win_rate_cum": null
      },
      {
        "ci_hi_c": -83.08,
        "ci_lo_c": -83.08,
        "date": "2026-11-21",
        "math_pit": 17,
        "net_after_costs_cum_c": -2109,
        "open_mtm_c": -195,
        "paper_buys": 5,
        "pnl_cum_c": -2077,
        "pnl_per_contract_cum_c": -83.08,
        "spend_cum_usd": 0.3191849,
        "to_sonnet": 17,
        "win_rate_cum": 0.0
      },
      {
        "ci_hi_c": 65.48,
        "ci_lo_c": -83.08,
        "date": "2026-11-22",
        "math_pit": 12,
        "net_after_costs_cum_c": -483,
        "open_mtm_c": -1566,
        "paper_buys": 3,
        "pnl_cum_c": -440,
        "pnl_per_contract_cum_c": -8.8,
        "spend_cum_usd": 0.4300643,
        "to_sonnet": 12,
        "win_rate_cum": 0.5
      },
      {
        "ci_hi_c": 44.1,
        "ci_lo_c": -56.78,
        "date": "2026-11-23",
        "math_pit": 18,
        "net_after_costs_cum_c": -695,
        "open_mtm_c": -2239,
        "paper_buys": 4,
        "pnl_cum_c": -634,
        "pnl_per_contract_cum_c": -6.34,
        "spend_cum_usd": 0.6125713,
        "to_sonnet": 18,
        "win_rate_cum": 0.5
      },
      {
        "ci_hi_c": 23.875555555555554,
        "ci_lo_c": -43.6,
        "date": "2026-11-24",
        "math_pit": 20,
        "net_after_costs_cum_c": -2334,
        "open_mtm_c": -1182,
        "paper_buys": 2,
        "pnl_cum_c": -2253,
        "pnl_per_contract_cum_c": -10.013333333333334,
        "spend_cum_usd": 0.8057792,
        "to_sonnet": 20,
        "win_rate_cum": 0.4444444444444444
      },
      {
        "ci_hi_c": 23.875555555555554,
        "ci_lo_c": -43.6,
        "date": "2026-11-25",
        "math_pit": 16,
        "net_after_costs_cum_c": -2349,
        "open_mtm_c": -1866,
        "paper_buys": 4,
        "pnl_cum_c": -2253,
        "pnl_per_contract_cum_c": -10.013333333333334,
        "spend_cum_usd": 0.9579663,
        "to_sonnet": 16,
        "win_rate_cum": 0.4444444444444444
      },
      {
        "ci_hi_c": 23.875555555555554,
        "ci_lo_c": -43.6,
        "date": "2026-11-26",
        "math_pit": 19,
        "net_after_costs_cum_c": -2368,
        "open_mtm_c": -660,
        "paper_buys": 1,
        "pnl_cum_c": -2253,
        "pnl_per_contract_cum_c": -10.013333333333334,
        "spend_cum_usd": 1.1498191,
        "to_sonnet": 19,
        "win_rate_cum": 0.4444444444444444
      },
      {
        "ci_hi_c": 23.814545454545456,
        "ci_lo_c": -34.763636363636365,
        "date": "2026-11-27",
        "math_pit": 30,
        "net_after_costs_cum_c": -1375,
        "open_mtm_c": -2461,
        "paper_buys": 5,
        "pnl_cum_c": -1233,
        "pnl_per_contract_cum_c": -4.483636363636363,
        "spend_cum_usd": 1.4222778,
        "to_sonnet": 30,
        "win_rate_cum": 0.5454545454545454
      },
      {
        "ci_hi_c": 18.08,
        "ci_lo_c": -40.72666666666667,
        "date": "2026-11-28",
        "math_pit": 24,
        "net_after_costs_cum_c": -3651,
        "open_mtm_c": 86,
        "paper_buys": 2,
        "pnl_cum_c": -3487,
        "pnl_per_contract_cum_c": -11.623333333333333,
        "spend_cum_usd": 1.639375,
        "to_sonnet": 24,
        "win_rate_cum": 0.5
      },
      {
        "ci_hi_c": 22.097142857142856,
        "ci_lo_c": -32.61714285714286,
        "date": "2026-11-29",
        "math_pit": 15,
        "net_after_costs_cum_c": -2015,
        "open_mtm_c": -5375,
        "paper_buys": 5,
        "pnl_cum_c": -1837,
        "pnl_per_contract_cum_c": -5.248571428571428,
        "spend_cum_usd": 1.775731,
        "to_sonnet": 15,
        "win_rate_cum": 0.5714285714285714
      },
      {
        "ci_hi_c": 16.574117647058824,
        "ci_lo_c": -30.856470588235293,
        "date": "2026-11-30",
        "math_pit": 21,
        "net_after_costs_cum_c": -2649,
        "open_mtm_c": -6092,
        "paper_buys": 3,
        "pnl_cum_c": -2452,
        "pnl_per_contract_cum_c": -5.7694117647058825,
        "spend_cum_usd": 1.9692061,
        "to_sonnet": 21,
        "win_rate_cum": 0.5882352941176471
      },
      {
        "ci_hi_c": 8.358620689655172,
        "ci_lo_c": -27.244137931034484,
        "date": "2026-12-01",
        "math_pit": 30,
        "net_after_costs_cum_c": -6947,
        "open_mtm_c": 344,
        "paper_buys": 3,
        "pnl_cum_c": -6720,
        "pnl_per_contract_cum_c": -9.26896551724138,
        "spend_cum_usd": 2.2673616,
        "to_sonnet": 30,
        "win_rate_cum": 0.5517241379310345
      },
      {
        "ci_hi_c": 8.358620689655172,
        "ci_lo_c": -27.244137931034484,
        "date": "2026-12-02",
        "math_pit": 18,
        "net_after_costs_cum_c": -6963,
        "open_mtm_c": 602,
        "paper_buys": 3,
        "pnl_cum_c": -6720,
        "pnl_per_contract_cum_c": -9.26896551724138,
        "spend_cum_usd": 2.4335061000000002,
        "to_sonnet": 18,
        "win_rate_cum": 0.5517241379310345
      },
      {
        "ci_hi_c": 9.471111111111112,
        "ci_lo_c": -22.286666666666665,
        "date": "2026-12-03",
        "math_pit": 16,
        "net_after_costs_cum_c": -5890,
        "open_mtm_c": -1580,
        "paper_buys": 1,
        "pnl_cum_c": -5632,
        "pnl_per_contract_cum_c": -6.257777777777778,
        "spend_cum_usd": 2.5814033,
        "to_sonnet": 16,
        "win_rate_cum": 0.5833333333333334
      },
      {
        "ci_hi_c": 10.80864864864865,
        "ci_lo_c": -20.109189189189188,
        "date": "2026-12-04",
        "math_pit": 25,
        "net_after_costs_cum_c": -4758,
        "open_mtm_c": -1410,
        "paper_buys": 3,
        "pnl_cum_c": -4476,
        "pnl_per_contract_cum_c": -4.838918918918919,
        "spend_cum_usd": 2.8159511,
        "to_sonnet": 24,
        "win_rate_cum": 0.5945945945945946
      }
    ]
  },
  "spend": {
    "day_cap": 3.0,
    "run_cap": 60.0,
    "run_usd": 2.8159511,
    "today_usd": 0.2345478
  },
  "today": {
    "bought": 3,
    "candidates": 25,
    "cap_skipped": 0,
    "dedup_suppressed": 168,
    "explained": 0,
    "failed": 0,
    "no_buy": 21,
    "stale": 1,
    "unexplained": 24
  },
  "trades": {
    "open": 9,
    "pnl_c": -4476,
    "settled": 38,
    "voids": 1
  },
  "updated_ts": 1796428472,
  "verdict": {
    "ci_hi": 10.80864864864865,
    "ci_lo": -20.109189189189188,
    "events": 37,
    "label": "SHUT OFF",
    "mean_c_per_contract": -4.838918918918919,
    "n": 37,
    "pnl_c": -4476,
    "provisional": true,
    "voids": 1
  }
}

```
