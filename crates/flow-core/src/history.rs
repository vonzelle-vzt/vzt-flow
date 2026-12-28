//! Append-only dictation history at `~/.config/vzt-flow/history.jsonl`.

use std::fs::OpenOptions;
use std::io::Write;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::config_dir;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryEntry {
    /// Unix epoch seconds.
    pub ts: u64,
    /// Frontmost app's bundle id at the time of dictation, if cheaply
    /// available. `None` when we couldn't determine it (or aren't on
    /// macOS).
    pub app: Option<String>,
    pub raw_text: String,
    pub duration_s: f64,
    /// Real-time factor: speech-model wall time (all chunks plus the tail,
    /// excluding model load) / audio duration. Lower is faster than real time.
    /// See [`asr_rtf`]. Lines written before this was measured hold 0.0.
    pub rtf: f64,
    /// The text that was actually pasted, after dictionary correction plus
    /// code-mode/cleanup. Equal to `raw_text` in `raw` mode. `#[serde(default)]`
    /// so history lines written before Phase 3 still parse.
    pub clean_text: String,
    /// The pipeline mode that produced `clean_text`: "raw", "clean",
    /// "polish", or "code".
    pub mode: String,
    /// Milliseconds from the moment recording stopped (key release / stop
    /// command) to the moment the text was handed to insertion or returned to
    /// the `listen` caller. `None` when there was no stop to measure from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
}

/// Real-time factor of a transcription: model wall time / audio duration.
/// 0.0 for empty audio.
pub fn asr_rtf(total_asr: Duration, audio_secs: f64) -> f64 {
    if audio_secs > 0.0 {
        total_asr.as_secs_f64() / audio_secs
    } else {
        0.0
    }
}

impl Default for HistoryEntry {
    fn default() -> Self {
        Self {
            ts: 0,
            app: None,
            raw_text: String::new(),
            duration_s: 0.0,
            rtf: 0.0,
            clean_text: String::new(),
            mode: "clean".to_string(),
            latency_ms: None,
        }
    }
}

pub fn history_path() -> Result<std::path::PathBuf> {
    Ok(config_dir()?.join("history.jsonl"))
}

pub fn append(entry: &HistoryEntry) -> Result<()> {
    let dir = config_dir()?;
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create {}", dir.display()))?;
    let path = history_path()?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    let line = serde_json::to_string(entry).context("failed to serialize history entry")?;
    writeln!(file, "{line}").context("failed to append history entry")?;
    Ok(())
}

/// Reads the most recent `n` history entries, newest first. Missing file
/// returns an empty list; malformed individual lines (e.g. hand-edited or
/// from an older/newer schema) are skipped rather than failing the whole
/// read.
pub fn read_recent(n: usize) -> Result<Vec<HistoryEntry>> {
    let path = history_path()?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let mut entries: Vec<HistoryEntry> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    entries.reverse();
    entries.truncate(n);
    Ok(entries)
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_schema_lines_still_parse_with_defaults() {
        // Pre-Phase-3 history.jsonl lines have no clean_text/mode fields.
        let old_line = r#"{"ts":1,"app":null,"raw_text":"hello","duration_s":1.0,"rtf":0.1}"#;
        let entry: HistoryEntry = serde_json::from_str(old_line).unwrap();
        assert_eq!(entry.raw_text, "hello");
        assert_eq!(entry.clean_text, "");
        assert_eq!(entry.mode, "clean");
        assert_eq!(entry.latency_ms, None);
    }

    #[test]
    fn latency_round_trips_and_is_omitted_when_unknown() {
        let entry = HistoryEntry { latency_ms: Some(530), ..Default::default() };
        let json = serde_json::to_string(&entry).unwrap();
        let parsed: HistoryEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.latency_ms, Some(530));

        let json = serde_json::to_string(&HistoryEntry::default()).unwrap();
        assert!(!json.contains("latency_ms"), "{json}");
    }

    #[test]
    fn rtf_is_model_time_over_audio_time() {
        assert!((asr_rtf(Duration::from_secs(3), 30.0) - 0.1).abs() < 1e-12);
        assert_eq!(asr_rtf(Duration::from_secs(3), 0.0), 0.0);
    }

    #[test]
    fn round_trips_new_fields() {
        let entry = HistoryEntry {
            ts: 42,
            app: Some("com.apple.Terminal".to_string()),
            raw_text: "get user open paren close paren".to_string(),
            duration_s: 2.0,
            rtf: 0.2,
            clean_text: "getUser()".to_string(),
            mode: "code".to_string(),
            latency_ms: None,
        };
        let json = serde_json::to_string(&entry).unwrap();
        let parsed: HistoryEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.clean_text, "getUser()");
        assert_eq!(parsed.mode, "code");
    }
}
