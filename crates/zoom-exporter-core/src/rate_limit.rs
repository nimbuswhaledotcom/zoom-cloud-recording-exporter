//! Zoom rate-limit header parsing and retry policy.
//!
//! Zoom rate limits are shared across apps on an account. The exporter treats
//! the observed headers as a hint and persists the reset time before pausing a
//! run, so a restart does not immediately hit the same limit again.

use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};

/// The rate-limit headers observed on a Zoom API response. Every field is
/// optional because Zoom does not send every header on every endpoint.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RateLimitSnapshot {
    pub category: Option<String>,
    pub limit_type: Option<String>,
    pub limit: Option<u64>,
    pub remaining: Option<u64>,
    pub reset_at: Option<DateTime<Utc>>,
    pub retry_after: Option<DateTime<Utc>>,
    pub observed_at: Option<DateTime<Utc>>,
}

impl RateLimitSnapshot {
    pub fn from_headers(headers: &HeaderMap) -> Self {
        let now = Utc::now();
        Self {
            category: header_string(headers, "x-ratelimit-category"),
            limit_type: header_string(headers, "x-ratelimit-type"),
            limit: header_u64(headers, "x-ratelimit-limit"),
            remaining: header_u64(headers, "x-ratelimit-remaining"),
            reset_at: header_reset(headers, "x-ratelimit-reset", now),
            retry_after: header_retry_after(headers, now),
            observed_at: Some(now),
        }
    }

    pub fn is_daily(&self) -> bool {
        self.limit_type
            .as_deref()
            .map(|value| value.eq_ignore_ascii_case("daily"))
            .unwrap_or(false)
    }

    /// The latest meaningful wait time from `Retry-After` or a zero remaining
    /// quota. Returns only future times.
    pub fn wait_until(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let mut candidates: Vec<DateTime<Utc>> = Vec::new();
        if let Some(retry_after) = self.retry_after.filter(|value| *value > now) {
            candidates.push(retry_after);
        }
        if self.remaining == Some(0) {
            if let Some(reset_at) = self.reset_at.filter(|value| *value > now) {
                candidates.push(reset_at);
            }
        }
        candidates.into_iter().max()
    }

    /// A proactive pause is only useful when the reset is near. A far-away
    /// daily reset is surfaced to the user instead of sleeping for hours.
    pub fn proactive_wait(
        &self,
        now: DateTime<Utc>,
        max_inline_wait: Duration,
    ) -> Option<DateTime<Utc>> {
        if self.remaining != Some(0) {
            return None;
        }
        let reset_at = self.reset_at?;
        if reset_at <= now {
            return None;
        }
        let horizon = now + duration_to_chrono(max_inline_wait);
        if reset_at <= horizon {
            Some(reset_at)
        } else {
            None
        }
    }
}

fn header_string(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn header_u64(headers: &HeaderMap, name: &str) -> Option<u64> {
    header_string(headers, name).and_then(|value| value.parse().ok())
}

fn header_retry_after(headers: &HeaderMap, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let value = header_string(headers, "retry-after")?;
    if let Ok(seconds) = value.parse::<i64>() {
        return Some(now + ChronoDuration::seconds(seconds.max(0)));
    }
    httpdate::parse_http_date(&value)
        .ok()
        .map(DateTime::<Utc>::from)
}

fn header_reset(headers: &HeaderMap, name: &str, _now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let value = header_string(headers, name)?;
    if let Ok(number) = value.parse::<i64>() {
        let seconds = if number > 1_000_000_000_000 {
            number / 1000
        } else {
            number
        };
        return DateTime::from_timestamp(seconds, 0);
    }
    // An unparseable reset must not masquerade as "reset now"; it simply
    // leaves the reset unknown.
    httpdate::parse_http_date(&value)
        .ok()
        .map(DateTime::<Utc>::from)
}

fn duration_to_chrono(duration: Duration) -> ChronoDuration {
    ChronoDuration::from_std(duration).unwrap_or_else(|_| ChronoDuration::seconds(i64::MAX / 1000))
}

/// Retry and pause policy for Zoom API calls. Tests use short delays and no
/// jitter; production uses conservative defaults.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
    pub max_inline_wait: Duration,
    pub jitter: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(30),
            max_inline_wait: Duration::from_secs(60),
            jitter: true,
        }
    }
}

impl RetryPolicy {
    /// Exponential backoff with optional jitter. The attempt is one-based.
    pub fn delay_for_attempt(&self, attempt: u32) -> Duration {
        let exponent = attempt.saturating_sub(1).min(16);
        let multiplier = 1u64 << exponent;
        let base = self.base_delay.as_millis().max(1) as u64;
        let cap = self.max_delay.as_millis().max(1) as u64;
        let millis = base.saturating_mul(multiplier).min(cap);
        let millis = if self.jitter {
            let mut byte = [0u8; 1];
            let factor = if getrandom::getrandom(&mut byte).is_ok() {
                0.5 + (byte[0] as f64 / 255.0)
            } else {
                1.0
            };
            ((millis as f64) * factor) as u64
        } else {
            millis
        };
        Duration::from_millis(millis.max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    fn headers(pairs: &[(&'static str, String)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(*name, HeaderValue::from_str(value).unwrap());
        }
        headers
    }

    #[test]
    fn parses_numeric_retry_after() {
        let now = Utc::now();
        let snapshot = RateLimitSnapshot::from_headers(&headers(&[("retry-after", "30".into())]));
        let retry = snapshot.retry_after.unwrap();
        assert!(retry >= now + ChronoDuration::seconds(29));
        assert!(retry <= now + ChronoDuration::seconds(31));
    }

    #[test]
    fn parses_http_date_retry_after() {
        let snapshot = RateLimitSnapshot::from_headers(&headers(&[(
            "retry-after",
            "Sun, 06 Nov 1994 08:49:37 GMT".into(),
        )]));
        assert!(snapshot.retry_after.is_some());
        assert_eq!(
            snapshot.retry_after.unwrap().to_rfc3339(),
            "1994-11-06T08:49:37+00:00"
        );
    }

    #[test]
    fn parses_rate_limit_headers() {
        let reset = Utc::now().timestamp() + 3600;
        let snapshot = RateLimitSnapshot::from_headers(&headers(&[
            ("x-ratelimit-category", "heavy".into()),
            ("x-ratelimit-type", "Daily".into()),
            ("x-ratelimit-limit", "100".into()),
            ("x-ratelimit-remaining", "0".into()),
            ("x-ratelimit-reset", reset.to_string()),
        ]));
        assert_eq!(snapshot.category.as_deref(), Some("heavy"));
        assert_eq!(snapshot.limit, Some(100));
        assert_eq!(snapshot.remaining, Some(0));
        assert_eq!(snapshot.reset_at.unwrap().timestamp(), reset);
        assert!(snapshot.is_daily());
    }

    #[test]
    fn unparseable_reset_is_ignored() {
        let snapshot = RateLimitSnapshot::from_headers(&headers(&[(
            "x-ratelimit-reset",
            "not-a-date".into(),
        )]));
        assert!(snapshot.reset_at.is_none());
    }

    #[test]
    fn proactive_wait_only_for_a_near_reset() {
        let now = Utc::now();
        let mut snapshot = RateLimitSnapshot {
            remaining: Some(0),
            reset_at: Some(now + ChronoDuration::seconds(5)),
            ..Default::default()
        };
        assert_eq!(
            snapshot.proactive_wait(now, Duration::from_secs(60)),
            Some(now + ChronoDuration::seconds(5))
        );
        snapshot.reset_at = Some(now + ChronoDuration::seconds(3600));
        assert_eq!(snapshot.proactive_wait(now, Duration::from_secs(60)), None);
    }

    #[test]
    fn exponential_backoff_is_capped() {
        let policy = RetryPolicy {
            max_attempts: 5,
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(500),
            max_inline_wait: Duration::from_secs(1),
            jitter: false,
        };
        assert_eq!(policy.delay_for_attempt(1), Duration::from_millis(100));
        assert_eq!(policy.delay_for_attempt(2), Duration::from_millis(200));
        assert_eq!(policy.delay_for_attempt(4), Duration::from_millis(500));
    }
}
