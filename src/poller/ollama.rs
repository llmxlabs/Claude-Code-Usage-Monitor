//! Read Ollama Cloud's included session and weekly windows through the
//! signed-in Ollama daemon. The monitor never needs an API key.
use super::{build_agent, parse_iso8601, PollError};
use crate::models::{UsageData, UsageSection};
use serde::Deserialize;
use std::time::Duration;

const BALANCE_URL: &str = "http://127.0.0.1:11434/api/balance";

#[derive(Deserialize)]
struct Balance {
    included: Included,
}

#[derive(Deserialize)]
struct Included {
    session: Option<Window>,
    weekly: Option<Window>,
}

#[derive(Deserialize)]
struct Window {
    remaining_percent: f64,
    resets_at: Option<String>,
}

fn section(window: Option<Window>) -> Option<UsageSection> {
    let Some(window) = window else {
        return Some(UsageSection::default());
    };
    if !(0.0..=100.0).contains(&window.remaining_percent) {
        return None;
    }
    let resets_at = match window.resets_at.as_deref() {
        None | Some("") => None,
        Some(s) => Some(parse_iso8601(Some(s))?),
    };
    Some(UsageSection {
        available: true,
        percentage: 100.0 - window.remaining_percent,
        resets_at,
    })
}

fn parse_balance(bytes: &[u8]) -> Option<UsageData> {
    let balance: Balance = serde_json::from_slice(bytes).ok()?;
    let session = section(balance.included.session)?;
    let weekly = section(balance.included.weekly)?;
    // Dollar balances and request counts cannot represent these quotas.
    (session.available || weekly.available).then_some(UsageData {
        session,
        weekly,
        ..Default::default()
    })
}

pub(super) fn poll_ollama() -> Result<UsageData, PollError> {
    // No authorization header, proxy, redirects or configurable remote host.
    let mut response = build_agent()?
        .get(BALANCE_URL)
        .config()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .call()
        .map_err(|_| PollError::NetworkError)?;
    match response.status().as_u16() {
        200 => {}
        401 | 403 => return Err(PollError::AuthRequired),
        code => return Err(PollError::HttpStatus(code)),
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(64 * 1024)
        .read_to_vec()
        .map_err(|_| PollError::UnexpectedResponse)?;
    parse_balance(&bytes).ok_or(PollError::UnexpectedResponse)
}

pub(super) fn credential_watch_snapshot(_all_sources: bool) -> Vec<String> {
    // On a paused auth error, notice public identity changes without opening
    // any login files. A manual refresh also retries the local server.
    crate::known_folders::home_dir()
        .and_then(|dir| std::fs::metadata(dir.join(".ollama/id_ed25519.pub")).ok())
        .and_then(|meta| meta.modified().ok())
        .map(|modified| vec![format!("ollama|{modified:?}")])
        .unwrap_or_default()
}

#[cfg(test)]
pub(super) fn usage_from_fixture(body: &str) -> Option<UsageData> {
    parse_balance(body.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_report_used_percent_and_distinct_resets() {
        let usage = usage_from_fixture(include_str!("fixtures/ollama.json")).unwrap();
        assert_eq!(usage.session.percentage, 23.25);
        assert_eq!(usage.weekly.percentage, 48.5);
        assert_eq!(
            usage.session.resets_at,
            parse_iso8601(Some("2099-01-01T05:00:00Z"))
        );
        assert_eq!(
            usage.weekly.resets_at,
            parse_iso8601(Some("2099-01-07T00:00:00Z"))
        );
    }

    #[test]
    fn zero_and_full_are_distinct_from_missing() {
        for (remaining, used) in [(0, 100.0), (100, 0.0)] {
            let body = serde_json::json!({"included":{"session":{"remaining_percent":remaining}}});
            let usage = usage_from_fixture(&body.to_string()).unwrap();
            assert!(usage.session.available);
            assert_eq!(usage.session.percentage, used);
            assert!(!usage.weekly.available);
            assert!(usage.session.resets_at.is_none());
        }
    }

    #[test]
    fn never_treat_spend_or_an_error_as_a_quota() {
        for body in [
            r#"{"error":"sign in"}"#,
            r#"{"included":{"balance_usd":13,"allowance_usd":20},"purchased":{"balance_usd":0}}"#,
            r#"{"included":{"session":{"remaining_percent":-1}}}"#,
            r#"{"included":{"session":{"remaining_percent":101}}}"#,
            r#"{"included":{"weekly":{"remaining_percent":30,"resets_at":"bad time"}}}"#,
            r#"{"included":{"session":{},"weekly":null}}"#,
        ] {
            assert!(usage_from_fixture(body).is_none());
        }
    }
}
