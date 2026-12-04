//! Plan usage as the providers report it (#65): the 5-hour window, the weekly
//! cap and, for Codex, the free limit resets that can be spent.
//!
//! Claude Code answers the `get_usage` control request with its plan windows.
//! It offers its own limit resets only inside its terminal UI, so perch never
//! learns of them. Codex's app-server has `account/rateLimits/read` with the
//! windows and a count of reset credits, and
//! `account/rateLimitResetCredit/consume` to spend one. Every number here is
//! the provider's own report: clamped, and only shown.

use serde_json::{Value, json};

use super::{AgentPane, str_at};
use crate::proto::UsageWindow;

/// The prefix of perch's `get_usage` request ids.
pub(super) const USAGE_REQUEST: &str = "perch-usage-";
/// The shortest time between two reads of one agent process, unless a limit
/// was hit.
pub(super) const ASK_EVERY_MS: u64 = 120_000;
/// Times past this are not times.
const MAX_TIME: u64 = 1 << 40;

/// What one message of the provider said about its plan.
#[derive(Debug, Default, PartialEq)]
pub struct UsageReport {
    pub windows: Vec<UsageWindow>,
    /// A whole read: it replaces what was known. Otherwise the windows are
    /// merged by kind and `resets` says nothing.
    pub whole: bool,
    /// Free limit resets that can be spent; None when not reported.
    pub resets: Option<u32>,
}

fn window(kind: &str, used: f64, resets_at: Option<u64>) -> UsageWindow {
    UsageWindow {
        kind: kind.into(),
        used: used.clamp(0.0, 100.0).round() as u8,
        resets_at: resets_at.filter(|&at| at > 0 && at < MAX_TIME),
    }
}

/// The windows of a `get_usage` answer: `rate_limits.five_hour` and
/// `.seven_day`, each `{utilization: 0-100, resets_at: RFC 3339}`.
pub(super) fn claude_report(answer: &Value) -> Option<UsageReport> {
    let limits = answer.get("rate_limits").filter(|l| l.is_object())?;
    let windows: Vec<UsageWindow> = [("five_hour", "five_hour"), ("seven_day", "weekly")]
        .iter()
        .filter_map(|(field, kind)| {
            let w = &limits[*field];
            let used = w["utilization"].as_f64()?;
            Some(window(kind, used, str_at(w, "resets_at").and_then(rfc3339)))
        })
        .collect();
    (!windows.is_empty()).then_some(UsageReport {
        windows,
        whole: true,
        resets: None,
    })
}

/// The windows of a Codex `RateLimitSnapshot`: `primary` and `secondary`,
/// each `{usedPercent, windowDurationMins, resetsAt}`.
fn codex_windows(snapshot: &Value) -> Vec<UsageWindow> {
    // Other buckets (a single model's quota) are not the plan's.
    if str_at(snapshot, "limitId").is_some_and(|id| id != "codex") {
        return Vec::new();
    }
    let mut windows: Vec<UsageWindow> = Vec::new();
    for (field, usual) in [("primary", "five_hour"), ("secondary", "weekly")] {
        let w = &snapshot[field];
        let Some(used) = w["usedPercent"].as_f64() else {
            continue;
        };
        let kind = match w["windowDurationMins"].as_u64() {
            Some(300) => "five_hour",
            Some(10080) => "weekly",
            Some(_) => "other",
            None => usual,
        };
        if windows.iter().all(|w| w.kind != kind) {
            windows.push(window(kind, used, w["resetsAt"].as_u64()));
        }
    }
    windows
}

/// An answer to `account/rateLimits/read`.
pub(super) fn codex_report(result: &Value) -> Option<UsageReport> {
    let windows = codex_windows(&result["rateLimits"]);
    let resets = result["rateLimitResetCredits"]["availableCount"]
        .as_u64()
        .map(|n| n.min(99) as u32);
    (!windows.is_empty() || resets.is_some()).then_some(UsageReport {
        windows,
        whole: true,
        resets,
    })
}

/// An `account/rateLimits/updated` notification: only what changed.
pub(super) fn codex_update(params: &Value) -> Option<UsageReport> {
    let windows = codex_windows(&params["rateLimits"]);
    (!windows.is_empty()).then_some(UsageReport {
        windows,
        whole: false,
        resets: None,
    })
}

/// Seconds since the epoch of an RFC 3339 time such as
/// `2026-12-04T07:39:00.123456+00:00`.
fn rfc3339(text: &str) -> Option<u64> {
    let b = text.as_bytes();
    if b.len() < 20 || b.len() > 40 || !text.is_ascii() {
        return None;
    }
    let num = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = text.get(range)?;
        part.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    let sep = |i: usize, c: u8| (b[i] == c).then_some(());
    sep(4, b'-')?;
    sep(7, b'-')?;
    sep(13, b':')?;
    sep(16, b':')?;
    if !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, minute, second) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    let mut rest = &text[19..];
    if let Some(fraction) = rest.strip_prefix('.') {
        rest = fraction.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let offset = match rest {
        "Z" | "z" => 0,
        _ => {
            let at = text.len() - rest.len();
            if rest.len() != 6 || rest.as_bytes()[3] != b':' {
                return None;
            }
            let sign = match rest.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            sign * (num(at + 1..at + 3)? * 3600 + num(at + 4..at + 6)? * 60)
        }
    };
    // Days since 1970-01-01 of a proleptic Gregorian date.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86400 + hour * 3600 + minute * 60 + second - offset).ok()
}

impl AgentPane {
    /// Ask the provider where its plan stands, at most every
    /// `ASK_EVERY_MS` unless `now`.
    pub(super) fn ask_usage(&mut self, now: bool) {
        let at = crate::server::agent_panes::now_ms();
        if !now && self.usage_asked.is_some_and(|t| at < t + ASK_EVERY_MS) {
            return;
        }
        self.usage_asked = Some(at);
        if self.spec.provider == "codex" {
            self.codex_read_limits();
            return;
        }
        // ACP has no usage report.
        if self.spec.provider == "acp" {
            return;
        }
        let id = format!("{USAGE_REQUEST}{}", self.next_request);
        self.next_request += 1;
        // `skip_behaviors`: only the plan's windows, no scan of local
        // transcripts. `detached`: prompts don't wait for the answer. A
        // Claude without the request answers with an error, which is ignored.
        let _ = self.send(&json!({
            "type": "control_request",
            "request_id": id,
            "request": {"subtype": "get_usage", "skip_behaviors": true, "detached": true},
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_read_with_their_offset() {
        assert_eq!(rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(rfc3339("2026-01-01T00:00:00+00:00"), Some(1_767_225_600));
        assert_eq!(
            rfc3339("2026-01-01T01:00:00.123456+01:00"),
            Some(1_767_225_600)
        );
        assert_eq!(rfc3339("2025-12-31T19:00:00-05:00"), Some(1_767_225_600));
        assert_eq!(rfc3339("2028-02-29T00:00:00Z"), Some(1_835_395_200));
        for bad in [
            "",
            "tomorrow, probably, or later on",
            "2026-13-01T00:00:00Z",
            "2026-01-01T00:00:00",
            "2026-01-01T00:00:00+0000",
            "2026-01-01T00:00:00é00:00",
            "+026-01-01T00:00:00Z",
        ] {
            assert_eq!(rfc3339(bad), None, "{bad}");
        }
    }

    #[test]
    fn claude_windows_are_clamped_and_absent_ones_left_out() {
        let report = claude_report(&json!({"rate_limits_available": true, "rate_limits": {
            "five_hour": {"utilization": 42.4, "resets_at": "2026-01-01T00:00:00Z"},
            "seven_day": {"utilization": 900, "resets_at": null},
            "seven_day_opus": {"utilization": 5},
        }}))
        .unwrap();
        assert_eq!(
            report.windows,
            [
                window("five_hour", 42.0, Some(1_767_225_600)),
                window("weekly", 100.0, None)
            ]
        );
        assert_eq!(report.resets, None, "Claude reports no resets");
        for none in [
            json!({"rate_limits_available": false, "rate_limits": null}),
            json!({"rate_limits": {"five_hour": null}}),
            json!({}),
        ] {
            assert_eq!(claude_report(&none), None, "{none}");
        }
    }

    #[test]
    fn codex_windows_go_by_their_length_and_other_buckets_are_ignored() {
        let report = codex_report(&json!({
            "rateLimits": {"limitId": "codex",
                "primary": {"usedPercent": 100, "windowDurationMins": 300, "resetsAt": 77},
                "secondary": {"usedPercent": 78, "windowDurationMins": 10080, "resetsAt": null}},
            "rateLimitResetCredits": {"availableCount": 2, "credits": null},
        }))
        .unwrap();
        assert_eq!(
            report.windows,
            [
                window("five_hour", 100.0, Some(77)),
                window("weekly", 78.0, None)
            ]
        );
        assert_eq!(report.resets, Some(2));
        let other = json!({"rateLimits": {"limitId": "codex_spark",
            "primary": {"usedPercent": 3}}});
        assert_eq!(codex_update(&other), None);
        let sparse = codex_update(&json!({"rateLimits": {"secondary": {"usedPercent": 9}}}));
        assert_eq!(sparse.unwrap().windows, [window("weekly", 9.0, None)]);
    }
}
