//! Shared HTTP layer. Every external call (Kalshi, Bing RSS, Anthropic)
//! goes through [`Http::send`], which enforces per-service spacing, retries transient failures
//! with exponential backoff, logs every attempt and stores the final body.

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use bytes::Bytes;
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::eventlog::EventLog;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Service {
    Kalshi,
    Rss,
    Anthropic,
}

impl Service {
    pub fn as_str(self) -> &'static str {
        match self {
            Service::Kalshi => "kalshi",
            Service::Rss => "rss",
            Service::Anthropic => "anthropic",
        }
    }

    /// Production minimum start-to-start spacing between requests to this service.
    fn default_spacing(self) -> Duration {
        match self {
            Service::Kalshi => Duration::from_millis(500),
            Service::Rss => Duration::from_millis(3000),
            Service::Anthropic => Duration::ZERO,
        }
    }
}

const ALL_SERVICES: [Service; 3] = [Service::Kalshi, Service::Rss, Service::Anthropic];

/// Cap on a single backoff wait, including a server-supplied `Retry-After`.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Query parameter names whose values must never reach a log (compared lowercase).
const SECRET_PARAMS: [&str; 4] = ["apikey", "x-api-key", "api_key", "api-key"];

#[derive(Debug, Clone, Copy)]
pub struct CallCtx {
    /// Short name used in the stored raw file name and the log.
    pub label: &'static str,
    pub candidate_id: Option<i64>,
    pub max_attempts: u32,
    /// Keep the final body under `raw/`. Off for the watcher's every-minute Kalshi reads, whose content is
    /// stored in `snapshots` and `trades` anyway.
    pub store_raw: bool,
}

#[derive(Debug, Clone)]
pub struct HttpResult {
    pub status: u16,
    pub body: Bytes,
    /// Final URL after redirects, with secret query values redacted.
    pub final_url: String,
    pub elapsed_ms: u64,
    /// Path of the gzipped raw body, relative to the data dir; empty when the call asked not to store it.
    pub raw_path: String,
    /// Response headers of the final attempt: lowercase names, values that are valid text.
    pub headers: HashMap<String, String>,
}

impl HttpResult {
    /// Value of the `content-type` header, lowercased.
    pub fn content_type(&self) -> Option<String> {
        self.headers.get("content-type").map(|v| v.to_lowercase())
    }
}

#[derive(Debug)]
pub enum HttpError {
    /// Every attempt failed with 429, 5xx or a network error. Details are in the `http` events.
    Exhausted { attempts: u32 },
    /// The request could not be built or cannot be replayed for a retry.
    BadRequest(String),
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HttpError::Exhausted { attempts } => write!(f, "gave up after {attempts} attempts"),
            HttpError::BadRequest(m) => write!(f, "bad request: {m}"),
        }
    }
}

impl std::error::Error for HttpError {}

/// Enforces a minimum start-to-start interval between calls to one service.
struct Gate {
    spacing: Duration,
    next_start: Mutex<Instant>,
}

impl Gate {
    fn new(spacing: Duration) -> Gate {
        Gate {
            spacing,
            next_start: Mutex::new(Instant::now()),
        }
    }

    async fn wait(&self) {
        if self.spacing.is_zero() {
            return;
        }
        // Holding the lock while sleeping queues concurrent callers in order.
        let mut next = self.next_start.lock().await;
        let now = Instant::now();
        if *next > now {
            tokio::time::sleep_until(*next).await;
        }
        *next = Instant::now() + self.spacing;
    }
}

pub struct Http {
    client: reqwest::Client,
    log: EventLog,
    gates: HashMap<Service, Gate>,
    backoff_base: Duration,
}

impl Http {
    /// Production spacings: Kalshi 500 ms, Rss 3 s, Anthropic none.
    pub fn new(log: EventLog) -> Http {
        let spacing = ALL_SERVICES
            .iter()
            .map(|s| (*s, s.default_spacing()))
            .collect();
        Http::with_spacing(log, spacing)
    }

    /// Test constructor: explicit spacing per service (missing services get none).
    pub fn with_spacing(log: EventLog, spacing: HashMap<Service, Duration>) -> Http {
        let gates = ALL_SERVICES
            .iter()
            .map(|s| {
                (
                    *s,
                    Gate::new(spacing.get(s).copied().unwrap_or(Duration::ZERO)),
                )
            })
            .collect();
        Http {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .user_agent(USER_AGENT)
                .build()
                .expect("reqwest client"),
            log,
            gates,
            backoff_base: Duration::from_secs(1),
        }
    }

    /// Override the backoff base (default 1 s, so waits are 2 s, 4 s, 8 s ...). For tests.
    pub fn with_backoff_base(mut self, base: Duration) -> Http {
        self.backoff_base = base;
        self
    }

    /// Client for building requests to pass to [`Http::send`].
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    /// Send `req`, retrying 429, 5xx and network errors up to `ctx.max_attempts` times (network errors and
    /// timeouts are not retried for [`Service::Anthropic`]). Other statuses (including 4xx) are returned as
    /// `Ok` for the caller to interpret.
    pub async fn send(
        &self,
        svc: Service,
        req: reqwest::RequestBuilder,
        ctx: CallCtx,
    ) -> Result<HttpResult, HttpError> {
        let request = req
            .build()
            .map_err(|e| HttpError::BadRequest(e.without_url().to_string()))?;
        let max_attempts = ctx.max_attempts.max(1);
        let url_for_log = redact_url(request.url());

        for attempt in 1..=max_attempts {
            let attempt_req = request
                .try_clone()
                .ok_or_else(|| HttpError::BadRequest("request body cannot be replayed".into()))?;

            self.gates[&svc].wait().await;

            let started = Instant::now();
            let outcome = self.attempt(attempt_req).await;
            let elapsed_ms = started.elapsed().as_millis() as u64;
            let is_last = attempt == max_attempts;

            let (status, retry_after, retryable) = match &outcome {
                Outcome::Response {
                    status,
                    retry_after,
                    ..
                } => (
                    Some(*status),
                    *retry_after,
                    *status == 429 || *status >= 500,
                ),
                // An Anthropic request that failed on the network or timed out may still have been run (and
                // billed): it is not sent again (ruling R24). 429 and 5xx answers are retried as usual.
                Outcome::Network(_) => (None, None, svc != Service::Anthropic),
            };

            let mut payload = json!({
                "service": svc.as_str(),
                "label": ctx.label,
                "url": url_for_log,
                "status": status,
                "elapsed_ms": elapsed_ms,
                "attempt": attempt,
                "max_attempts": max_attempts,
            });
            if let Outcome::Network(msg) = &outcome {
                payload["error"] = json!(msg);
            }

            if retryable && !is_last {
                self.log.log("http", ctx.candidate_id, payload);
                tokio::time::sleep(backoff_delay(attempt, self.backoff_base, retry_after)).await;
                continue;
            }

            // Final attempt: store the body (when there is one) and log its path.
            match outcome {
                Outcome::Response {
                    status,
                    body,
                    final_url,
                    headers,
                    ..
                } => {
                    let raw_path = if ctx.store_raw {
                        self.log.store_raw(ctx.label, &body)
                    } else {
                        String::new()
                    };
                    payload["raw_path"] = if ctx.store_raw {
                        json!(raw_path)
                    } else {
                        Value::Null
                    };
                    self.log.log("http", ctx.candidate_id, payload);
                    if retryable {
                        return Err(HttpError::Exhausted { attempts: attempt });
                    }
                    return Ok(HttpResult {
                        status,
                        body,
                        final_url,
                        elapsed_ms,
                        raw_path,
                        headers,
                    });
                }
                Outcome::Network(_) => {
                    self.log.log("http", ctx.candidate_id, payload);
                    return Err(HttpError::Exhausted { attempts: attempt });
                }
            }
        }
        unreachable!("loop returns on the last attempt")
    }

    async fn attempt(&self, req: reqwest::Request) -> Outcome {
        let resp = match self.client.execute(req).await {
            Ok(r) => r,
            Err(e) => return Outcome::Network(redact_error(&e)),
        };
        let status = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        let final_url = redact_url(resp.url());
        let headers: HashMap<String, String> = resp
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_lowercase(), v.to_str().ok()?.to_string())))
            .collect();
        let body = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => return Outcome::Network(redact_error(&e)),
        };
        Outcome::Response {
            status,
            retry_after,
            final_url,
            headers,
            body,
        }
    }
}

const USER_AGENT: &str = "informed-pit/0.1 (paper-trading research)";

enum Outcome {
    Response {
        status: u16,
        retry_after: Option<Duration>,
        final_url: String,
        headers: HashMap<String, String>,
        body: Bytes,
    },
    Network(String),
}

/// Wait before retry number `attempt` (1-based) has failed: `base * 2^attempt` (2 s, 4 s, ... with
/// the default 1 s base), or the server's `Retry-After` when given, never more than 60 s.
fn backoff_delay(attempt: u32, base: Duration, retry_after: Option<Duration>) -> Duration {
    let exp = base.saturating_mul(2u32.saturating_pow(attempt.min(16)));
    retry_after.unwrap_or(exp).min(MAX_BACKOFF)
}

/// URL for logs: credentials dropped, values of secret query parameters replaced by `REDACTED`.
fn redact_url(url: &reqwest::Url) -> String {
    let mut u = url.clone();
    let _ = u.set_username("");
    let _ = u.set_password(None);
    if u.query().is_some() {
        let pairs: Vec<(String, String)> = u
            .query_pairs()
            .map(|(k, v)| {
                let secret = SECRET_PARAMS.contains(&k.to_ascii_lowercase().as_str());
                (
                    k.into_owned(),
                    if secret {
                        "REDACTED".to_string()
                    } else {
                        v.into_owned()
                    },
                )
            })
            .collect();
        u.query_pairs_mut().clear().extend_pairs(pairs);
    }
    u.to_string()
}

/// reqwest error text with its URL (which may carry a secret query value) removed.
fn redact_error(e: &reqwest::Error) -> String {
    let mut parts = vec![e.to_string()];
    let mut src = std::error::Error::source(e);
    while let Some(s) = src {
        parts.push(s.to_string());
        src = s.source();
    }
    let text = parts.join(": ");
    match e.url() {
        Some(url) => text.replace(url.as_str(), &redact_url(url)),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_is_exponential_capped_and_honours_retry_after() {
        let b = Duration::from_secs(1);
        assert_eq!(backoff_delay(1, b, None), Duration::from_secs(2));
        assert_eq!(backoff_delay(3, b, None), Duration::from_secs(8));
        assert_eq!(backoff_delay(10, b, None), Duration::from_secs(60));
        assert_eq!(
            backoff_delay(1, b, Some(Duration::from_secs(5))),
            Duration::from_secs(5)
        );
        assert_eq!(
            backoff_delay(1, b, Some(Duration::from_secs(900))),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn redact_url_hides_secret_values_only() {
        let u = reqwest::Url::parse("https://u:p@x.test/a?apiKey=S&q=a%20b&X-Api-Key=T").unwrap();
        let r = redact_url(&u);
        assert!(r.contains("apiKey=REDACTED"), "{r}");
        assert!(r.contains("X-Api-Key=REDACTED"), "{r}");
        assert!(r.contains("q=a+b") || r.contains("q=a%20b"));
        assert!(!r.contains("u:p@"));
    }
}
