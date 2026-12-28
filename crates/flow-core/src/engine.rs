//! Speech-to-text engine abstraction.
//!
//! Kept as a small trait so alternative engines (e.g. Whisper via
//! transcribe-rs's `whisper-cpp` feature) can be dropped in later without
//! touching call sites in flow-cli.

use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use transcribe_rs::onnx::parakeet::{ParakeetModel, ParakeetParams, TimestampGranularity};
use transcribe_rs::onnx::Quantization;

/// A single transcribed span with timing, when the engine provides it. Used
/// for both sentence-ish segments and individual words — the two differ only
/// in granularity, not in shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptSegment {
    pub start: f32,
    pub end: f32,
    pub text: String,
}

/// Result of a transcription call.
#[derive(Debug, Clone, Default)]
pub struct Transcript {
    pub text: String,
    /// Sentence-ish spans. Always populated when the engine timestamps at all;
    /// derived from `words` when the engine ran at word granularity.
    pub segments: Option<Vec<TranscriptSegment>>,
    /// One entry per word. Only populated when the engine ran at
    /// [`TimestampGranularity::Word`] — see [`ParakeetTranscriber::with_granularity`].
    pub words: Option<Vec<TranscriptSegment>>,
    /// Wall time the model spent producing this, excluding model load. Stamped
    /// by the model manager; zero from the engine and from assembled results.
    pub asr_time: std::time::Duration,
}

/// Engine-agnostic transcription trait. Implementations own their model
/// state and may require `&mut self` because inference sessions are not
/// guaranteed to be safely re-entrant.
pub trait Transcriber: Send {
    fn transcribe(&mut self, samples: &[f32]) -> Result<Transcript>;
}

/// A pause longer than this between two words starts a new display segment.
/// Roughly a breath: short enough that sentences break where a listener hears
/// them break, long enough not to split on the micro-gaps between words.
const SEGMENT_GAP_SECS: f32 = 0.6;

/// Group word spans into sentence-ish segments, breaking on a pause longer
/// than [`SEGMENT_GAP_SECS`] or after sentence-final punctuation. Pure, so the
/// grouping policy is unit-testable without loading a model.
pub fn group_words(words: &[TranscriptSegment]) -> Vec<TranscriptSegment> {
    let mut out: Vec<TranscriptSegment> = Vec::new();
    for w in words {
        let text = w.text.trim();
        if text.is_empty() {
            continue;
        }
        let break_before = match out.last() {
            None => true,
            Some(prev) => {
                w.start - prev.end > SEGMENT_GAP_SECS
                    || prev.text.ends_with(['.', '?', '!'])
            }
        };
        if break_before {
            out.push(TranscriptSegment { start: w.start, end: w.end, text: text.to_string() });
        } else {
            let seg = out.last_mut().expect("non-empty by the None arm above");
            seg.text.push(' ');
            seg.text.push_str(text);
            seg.end = w.end;
        }
    }
    out
}

/// Parakeet TDT 0.6B v3 (ONNX, int8) via transcribe-rs.
pub struct ParakeetTranscriber {
    model: ParakeetModel,
    granularity: TimestampGranularity,
    /// Wall time taken by `ParakeetModel::load`.
    pub load_time: std::time::Duration,
}

impl ParakeetTranscriber {
    /// Load the model from `model_dir` (expects the encoder/decoder/
    /// preprocessor ONNX files + vocab.txt produced by `flow models
    /// download`).
    pub fn load(model_dir: &Path) -> Result<Self> {
        if !model_dir.exists() {
            anyhow::bail!(
                "model directory {} does not exist. Run `flow models download parakeet-v3` first.",
                model_dir.display()
            );
        }
        let started = Instant::now();
        let model = ParakeetModel::load(model_dir, &Quantization::Int8)
            .with_context(|| format!("failed to load Parakeet model from {}", model_dir.display()))?;
        let load_time = started.elapsed();
        Ok(Self { model, granularity: TimestampGranularity::Segment, load_time })
    }

    /// Ask the model for word-level timings instead of segment-level ones.
    ///
    /// Dictation does not need them and pays nothing for staying on the
    /// default; editing tools do — a caption or a jump cut has to land between
    /// two specific words, which segment spans cannot express. At word
    /// granularity [`Transcript::words`] carries one entry per word and
    /// [`Transcript::segments`] is regrouped from it by [`group_words`], so
    /// existing segment consumers see the same shape as before.
    pub fn with_granularity(mut self, granularity: TimestampGranularity) -> Self {
        self.granularity = granularity;
        self
    }
}

impl Transcriber for ParakeetTranscriber {
    fn transcribe(&mut self, samples: &[f32]) -> Result<Transcript> {
        let params = ParakeetParams {
            timestamp_granularity: Some(self.granularity.clone()),
            ..Default::default()
        };
        let result = self
            .model
            .transcribe_with(samples, &params)
            .context("Parakeet transcription failed")?;

        let spans: Option<Vec<TranscriptSegment>> = result.segments.map(|segs| {
            segs.into_iter()
                .map(|s| TranscriptSegment {
                    start: s.start,
                    end: s.end,
                    text: s.text,
                })
                .collect()
        });

        // At word granularity the engine's "segments" *are* the words, so the
        // sentence-ish view has to be rebuilt from them.
        let (segments, words) = match (&self.granularity, spans) {
            (TimestampGranularity::Word, Some(w)) => (Some(group_words(&w)), Some(w)),
            (_, other) => (other, None),
        };

        Ok(Transcript {
            text: result.text,
            segments,
            words,
            asr_time: Default::default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(start: f32, end: f32, text: &str) -> TranscriptSegment {
        TranscriptSegment { start, end, text: text.to_string() }
    }

    #[test]
    fn groups_words_into_one_segment_when_tightly_spaced() {
        let out = group_words(&[w(0.0, 0.3, "the"), w(0.32, 0.7, "quick"), w(0.72, 1.1, "fox")]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, "the quick fox");
        assert_eq!(out[0].start, 0.0);
        assert_eq!(out[0].end, 1.1);
    }

    #[test]
    fn breaks_on_a_long_pause() {
        let out = group_words(&[w(0.0, 0.3, "one"), w(2.0, 2.4, "two")]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].text, "two");
    }

    #[test]
    fn breaks_after_sentence_final_punctuation() {
        let out = group_words(&[w(0.0, 0.3, "done."), w(0.35, 0.7, "next")]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].text, "done.");
        assert_eq!(out[1].text, "next");
    }

    #[test]
    fn skips_empty_words() {
        let out = group_words(&[w(0.0, 0.3, "a"), w(0.31, 0.32, "   "), w(0.33, 0.6, "b")]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, "a b");
    }
}
