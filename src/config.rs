//! Settings read from the environment (the systemd unit loads `~/.config/informed-pit/env`).

use std::fmt;
use std::path::PathBuf;

#[derive(Clone)]
pub struct Settings {
    pub data_dir: PathBuf,
    pub anthropic_key: Option<String>,
    pub score_threshold: f64,
    pub daily_usd_cap: f64,
    pub run_usd_cap: f64,
    pub max_candidates_per_day: u32,
    /// Series tickers (upper-cased) on which Kalshi charges a maker fee (`PIT_MAKER_FEE_SERIES`, comma-separated);
    /// resting orders on every other series are free.
    pub maker_fee_series: Vec<String>,
    /// Share of candidates that fail R5 on which the dossier, both decisions and the label still run as shadows
    /// (`PIT_SAMPLE_NON_R5`, 0..=1, default 0: off).
    pub sample_non_r5: f64,
}

// Debug is manual so the API key can never end up in a log line.
impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Settings")
            .field("data_dir", &self.data_dir)
            .field(
                "anthropic_key",
                &self.anthropic_key.as_ref().map(|_| "<set>"),
            )
            .field("score_threshold", &self.score_threshold)
            .field("daily_usd_cap", &self.daily_usd_cap)
            .field("run_usd_cap", &self.run_usd_cap)
            .field("max_candidates_per_day", &self.max_candidates_per_day)
            .field("maker_fee_series", &self.maker_fee_series)
            .field("sample_non_r5", &self.sample_non_r5)
            .finish()
    }
}

impl Settings {
    pub fn from_env() -> Settings {
        Settings::from_lookup(|k| std::env::var(k).ok())
    }

    /// Same as `from_env` with an injectable variable lookup (keeps tests off the process environment).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Settings {
        let non_empty = |k: &str| {
            get(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let num = |k: &str, default: f64| {
            non_empty(k)
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(default)
        };
        let data_dir = non_empty("PIT_DATA").map(PathBuf::from).unwrap_or_else(|| {
            let home = non_empty("HOME")
                .or_else(|| non_empty("USERPROFILE"))
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            home.join("informed-pit3-data")
        });
        let maker_fee_series = non_empty("PIT_MAKER_FEE_SERIES")
            .map(|v| {
                v.split(',')
                    .map(|s| s.trim().to_uppercase())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Settings {
            data_dir,
            anthropic_key: non_empty("ANTHROPIC_API_KEY"),
            score_threshold: num("PIT_SCORE_THRESHOLD", 80.0),
            daily_usd_cap: num("PIT_DAILY_USD_CAP", 1.50),
            run_usd_cap: num("PIT_RUN_USD_CAP", 48.0),
            max_candidates_per_day: non_empty("PIT_MAX_CANDIDATES_PER_DAY")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(30),
            maker_fee_series,
            sample_non_r5: num("PIT_SAMPLE_NON_R5", 0.0).clamp(0.0, 1.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn defaults() {
        let s = Settings::from_lookup(lookup(&[("HOME", "/home/x")]));
        assert_eq!(s.data_dir, PathBuf::from("/home/x/informed-pit3-data"));
        assert!(s.anthropic_key.is_none());
        assert_eq!(s.score_threshold, 80.0);
        assert_eq!(s.daily_usd_cap, 1.5);
        assert_eq!(s.run_usd_cap, 48.0);
        assert_eq!(s.max_candidates_per_day, 30);
        assert!(s.maker_fee_series.is_empty());
        assert_eq!(s.sample_non_r5, 0.0);
    }

    #[test]
    fn maker_fee_series_and_sample_parse() {
        let s = Settings::from_lookup(lookup(&[
            ("PIT_MAKER_FEE_SERIES", "kxfoo, KXBAR,, "),
            ("PIT_SAMPLE_NON_R5", "0.25"),
        ]));
        assert_eq!(s.maker_fee_series, vec!["KXFOO", "KXBAR"]);
        assert_eq!(s.sample_non_r5, 0.25);
        let d = format!("{s:?}");
        assert!(d.contains("maker_fee_series") && d.contains("sample_non_r5"));
        // Clamped to 0..=1; junk falls back to 0.
        let s = Settings::from_lookup(lookup(&[("PIT_SAMPLE_NON_R5", "2")]));
        assert_eq!(s.sample_non_r5, 1.0);
        let s = Settings::from_lookup(lookup(&[("PIT_SAMPLE_NON_R5", "x")]));
        assert_eq!(s.sample_non_r5, 0.0);
        let s = Settings::from_lookup(lookup(&[("PIT_SAMPLE_NON_R5", "-1")]));
        assert_eq!(s.sample_non_r5, 0.0);
    }

    #[test]
    fn overrides_and_bad_values_fall_back() {
        let s = Settings::from_lookup(lookup(&[
            ("PIT_DATA", "/d"),
            ("ANTHROPIC_API_KEY", "sk-secret"),
            ("PIT_SCORE_THRESHOLD", "70.5"),
            ("PIT_DAILY_USD_CAP", "nope"),
            ("PIT_RUN_USD_CAP", "-5"),
            ("PIT_MAX_CANDIDATES_PER_DAY", "12"),
        ]));
        assert_eq!(s.data_dir, PathBuf::from("/d"));
        assert_eq!(s.anthropic_key.as_deref(), Some("sk-secret"));
        assert_eq!(s.score_threshold, 70.5);
        assert_eq!(s.daily_usd_cap, 1.5);
        assert_eq!(s.run_usd_cap, 48.0);
        assert_eq!(s.max_candidates_per_day, 12);
    }

    #[test]
    fn debug_never_shows_keys() {
        let s = Settings::from_lookup(lookup(&[("ANTHROPIC_API_KEY", "sk-secret")]));
        let d = format!("{s:?}");
        assert!(!d.contains("sk-secret"));
    }
}
