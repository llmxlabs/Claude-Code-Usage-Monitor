//! Quotas from the official Antigravity CLI. No prompts, token reads or writes.
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::{
    antigravity_usage_from_summary, AntigravityQuotaSummaryResponse, PollError, UsageData,
};
use crate::{diagnose, known_folders};
use serde::Deserialize;

const CREATE_NO_WINDOW: u32 = 0x08000000;
const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OUTPUT: u64 = 256 * 1024;

pub(super) fn installed_path() -> Option<PathBuf> {
    // Never search the working directory or run a shell shim.
    [
        known_folders::local_app_data_dir().map(|dir| dir.join("agy/bin/agy.exe")),
        known_folders::home_dir().map(|dir| dir.join(".gemini/bin/agy.exe")),
    ]
    .into_iter()
    .flatten()
    .find(|path| path.is_file())
}

pub(super) fn unified_session() -> bool {
    known_folders::home_dir()
        .is_some_and(|dir| dir.join(".gemini/antigravity-unified-session").is_file())
}

pub(super) fn poll(path: &Path) -> Result<UsageData, PollError> {
    let start = Instant::now();
    let mut child = Command::new(path)
        .args(["usage", "--json"])
        .current_dir(path.parent().ok_or(PollError::RequestFailed)?)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| {
            diagnose::log_error("Antigravity: could not start agy usage", error);
            PollError::RequestFailed
        })?;

    // Drain the pipe concurrently. Limit both output and total wait time,
    // including a pipe held open by a descendant of the CLI.
    let stdout = child.stdout.take().expect("agy stdout is piped");
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = stdout.take(MAX_OUTPUT + 1).read_to_end(&mut bytes);
        let _ = send.send(read.map(|_| bytes));
    });
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(status)) => {
                diagnose::log(format!("Antigravity: agy usage exited with {status}"));
                return Err(PollError::RequestFailed);
            }
            Ok(None) if start.elapsed() < TIMEOUT => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                diagnose::log("Antigravity: could not finish agy usage in time");
                return Err(PollError::RequestFailed);
            }
        }
    }
    let bytes = recv
        .recv_timeout(TIMEOUT.saturating_sub(start.elapsed()))
        .map_err(|_| PollError::RequestFailed)?
        .map_err(|_| PollError::RequestFailed)?;
    parse_usage(&bytes)
}

#[derive(Deserialize)]
struct Response {
    status: String,
    command: UsageCommand,
}

#[derive(Deserialize)]
struct UsageCommand {
    name: String,
    data: AntigravityQuotaSummaryResponse,
}

fn parse_usage(bytes: &[u8]) -> Result<UsageData, PollError> {
    if bytes.len() as u64 > MAX_OUTPUT {
        return Err(PollError::UnexpectedResponse);
    }
    // The top-level usage field counts tokens for this command. Only
    // command.data.groups contains the user's quota and reset windows.
    let result: Response =
        serde_json::from_slice(bytes).map_err(|_| PollError::UnexpectedResponse)?;
    if result.status != "SUCCESS" || result.command.name != "usage" {
        return Err(PollError::UnexpectedResponse);
    }
    antigravity_usage_from_summary(result.command.data)
        .filter(|usage| {
            usage.session.available
                || usage.weekly.available
                || usage.external_pool.is_some()
                || !usage.limits.is_empty()
        })
        .ok_or(PollError::UnexpectedResponse)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_both_windows_and_preserves_separate_pools() {
        let data = parse_usage(br#"{
          "status":"SUCCESS","usage":{"total_tokens":0},
          "command":{"name":"usage","data":{"groups":[
            {"name":"Claude and GPT models","buckets":[
              {"id":"3p-weekly","window":"weekly","remaining_fraction":1},
              {"id":"3p-5h","window":"5h","remaining_fraction":1}
            ]},
            {"name":"Gemini Models","buckets":[
              {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.75,"reset_time":"2099-01-07T00:00:00Z"},
              {"id":"gemini-5h","window":"5h","remaining_fraction":0.50,"reset_time":"2099-01-01T05:00:00Z"}
            ]}
          ]}}
        }"#).unwrap();
        assert!(data.weekly.available && data.session.available);
        assert!((data.weekly.percentage - 25.0).abs() < 0.001);
        assert!((data.session.percentage - 50.0).abs() < 0.001);
        assert_eq!(
            data.session.resets_at,
            super::super::parse_iso8601(Some("2099-01-01T05:00:00Z"))
        );
        assert_eq!(
            data.weekly.resets_at,
            super::super::parse_iso8601(Some("2099-01-07T00:00:00Z"))
        );
        assert_eq!(data.limits.len(), 4);
        assert_eq!(data.limits[2].key, "gemini_models_weekly");
        assert_eq!(data.limits[3].model_id.as_deref(), Some("gemini-5h"));
        let other = data.external_pool.unwrap();
        assert!(other.session.available && other.weekly.available);
        assert_eq!(other.session.percentage, 0.0);
        assert_eq!(other.weekly.resets_at, None);
    }

    #[test]
    fn exhausted_is_distinct_from_unreported() {
        let data = parse_usage(
            br#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[
            {"buckets":[{"id":"gemini-5h","window":"5h","remaining_fraction":0}]}
        ]}}}"#,
        )
        .unwrap();
        assert_eq!(data.session.percentage, 100.0);
        assert!(!data.weekly.available);
    }

    #[test]
    fn does_not_show_fake_zeroes_on_invalid_or_empty_output() {
        for output in [
            "not json",
            r#"{"usage":{"total_tokens":0}}"#,
            r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[]}}}"#,
            r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"buckets":[{"remaining_fraction":1}]}]}}}"#,
            r#"{"status":"ERROR","command":{"name":"usage","data":{"groups":[{"buckets":[{"window":"5h","remaining_fraction":1}]}]}}}"#,
            r#"{"status":"SUCCESS","command":{"name":"models","data":{"groups":[{"buckets":[{"window":"5h","remaining_fraction":1}]}]}}}"#,
        ] {
            assert_eq!(
                parse_usage(output.as_bytes()).unwrap_err(),
                PollError::UnexpectedResponse
            );
        }
        assert_eq!(
            parse_usage(&vec![b' '; MAX_OUTPUT as usize + 1]).unwrap_err(),
            PollError::UnexpectedResponse
        );
    }
}
