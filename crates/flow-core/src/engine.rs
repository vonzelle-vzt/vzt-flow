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

/// The currency symbols in Parakeet's vocabulary. Unlike its other symbols,
/// these open a word.
const CURRENCY: [char; 3] = ['$', '€', '£'];

/// The space marker on a token: `▁` in the model's vocabulary, which
/// transcribe-rs hands over as a plain space.
fn is_token_space(c: char) -> bool {
    c == '▁' || c.is_whitespace()
}

/// Group the model's raw tokens into words.
///
/// Most words arrive as a space-led token plus continuations (` in`, `vo`,
/// `ice`). A numeral or an amount has no such token: it arrives as a lone
/// space followed by one token per character. transcribe-rs's own word
/// grouping skips that lone space, which joined `at 478` into `at478`; here it
/// ends the word before it and is where the next one starts. A lone space in
/// front of any other symbol is ignored, as it is in the text, so punctuation
/// stays on its word.
fn group_tokens(tokens: &[TranscriptSegment]) -> Vec<TranscriptSegment> {
    let mut words: Vec<TranscriptSegment> = Vec::new();
    let mut space_at: Option<f32> = None;
    for t in tokens {
        let text = t.text.trim_matches(is_token_space);
        let Some(first) = text.chars().next() else {
            space_at = Some(t.start);
            continue;
        };
        let word_start = if t.text.starts_with(is_token_space) {
            Some(t.start)
        } else {
            space_at.filter(|_| first.is_alphanumeric() || CURRENCY.contains(&first))
        };
        space_at = None;
        match (words.last_mut(), word_start) {
            (Some(word), None) => {
                word.text.push_str(text);
                word.end = t.end;
            }
            (_, start) => words.push(TranscriptSegment {
                start: start.unwrap_or(t.start),
                end: t.end,
                text: text.to_string(),
            }),
        }
    }
    words
}

/// Put back the space transcribe-rs drops in front of a currency symbol.
///
/// It deletes every space that precedes a non-word character, which is right
/// for `,` and `.` but turns `is $1,482.37` into `is$1,482.37`. The tokens say
/// which symbols had one, so `US$5` stays as it is. Nothing else in `text`
/// changes.
fn restore_currency_spaces(text: &str, tokens: &[TranscriptSegment]) -> String {
    let joined: String = tokens.iter().map(|t| t.text.as_str()).collect();
    let mut had_space =
        joined.match_indices(CURRENCY).map(|(at, _)| joined[..at].ends_with(is_token_space));
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if CURRENCY.contains(&c)
            && had_space.next() == Some(true)
            && !out.is_empty()
            && !out.ends_with(is_token_space)
        {
            out.push(' ');
        }
        out.push(c);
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
    /// [`Transcript::segments`] is regrouped from it by [`group_words`], the
    /// same way it is on the default.
    pub fn with_granularity(mut self, granularity: TimestampGranularity) -> Self {
        self.granularity = granularity;
        self
    }
}

impl Transcriber for ParakeetTranscriber {
    fn transcribe(&mut self, samples: &[f32]) -> Result<Transcript> {
        // Tokens at every granularity: they are what the text's currency
        // spacing and the word boundaries are read from.
        let params = ParakeetParams {
            timestamp_granularity: Some(TimestampGranularity::Token),
            ..Default::default()
        };
        let result = self
            .model
            .transcribe_with(samples, &params)
            .context("Parakeet transcription failed")?;

        let tokens: Option<Vec<TranscriptSegment>> = result.segments.map(|segs| {
            segs.into_iter()
                .map(|s| TranscriptSegment {
                    start: s.start,
                    end: s.end,
                    text: s.text,
                })
                .collect()
        });

        let text = restore_currency_spaces(&result.text, tokens.as_deref().unwrap_or_default());
        let (segments, words) = match (&self.granularity, tokens) {
            (_, None) => (None, None),
            (TimestampGranularity::Token, tokens) => (tokens, None),
            (granularity, Some(tokens)) => {
                let words = group_tokens(&tokens);
                let segments = Some(group_words(&words));
                (segments, (*granularity == TimestampGranularity::Word).then_some(words))
            }
        };

        Ok(Transcript {
            text,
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

    /// Consecutive 0.1s tokens, the way the model hands them over: each ends
    /// where the next begins.
    fn toks(texts: &[&str]) -> Vec<TranscriptSegment> {
        texts.iter().enumerate().map(|(i, t)| w(i as f32 / 10.0, (i + 1) as f32 / 10.0, t)).collect()
    }

    fn word_texts(tokens: &[&str]) -> Vec<String> {
        group_tokens(&toks(tokens)).into_iter().map(|w| w.text).collect()
    }

    #[test]
    fn a_lone_space_token_separates_a_numeral_from_the_word_before_it() {
        assert_eq!(word_texts(&[" at", " ", "4", "7", "8"]), ["at", "478"]);
        assert_eq!(word_texts(&["▁at", "▁", "4", "7", "8"]), ["at", "478"]);
        assert_eq!(word_texts(&["at", "▁", "4", "7", "8", "▁is"]), ["at", "478", "is"]);
    }

    #[test]
    fn a_numeral_starts_at_its_space_token_and_leaves_no_gap() {
        let out = group_tokens(&toks(&[" room", " ", "4", "7", " is"]));
        let times: Vec<_> = out.iter().map(|w| (w.start, w.end)).collect();
        assert_eq!(times, [(0.0, 0.1), (0.1, 0.4), (0.4, 0.5)]);
    }

    #[test]
    fn ordinary_words_and_their_times_are_unchanged() {
        let out = group_tokens(&toks(&[" The", " in", "vo", "ice", " let", "'", "s", "."]));
        let got: Vec<_> = out.iter().map(|w| (w.text.as_str(), w.start, w.end)).collect();
        assert_eq!(got, [("The", 0.0, 0.1), ("invoice", 0.1, 0.4), ("let's.", 0.4, 0.8)]);
    }

    #[test]
    fn punctuation_stays_on_its_word() {
        assert_eq!(word_texts(&[" March", " ", "3", ",", " and"]), ["March", "3,", "and"]);
        // Even after a lone space: the text drops the space there too.
        assert_eq!(word_texts(&[" done", " ", ".", " Next"]), ["done.", "Next"]);
        assert_eq!(word_texts(&[" about", " ", "5", "0", "%", "."]), ["about", "50%."]);
    }

    #[test]
    fn an_amount_is_one_word() {
        let amount = ["$", "1", ",", "4", "8", "2", ".", "3", "7"];
        for space in [" ", "▁"] {
            let tokens = [&[" is", space][..], &amount[..], &[",", " due"][..]].concat();
            assert_eq!(word_texts(&tokens), ["is", "$1,482.37,", "due"]);
        }
    }

    #[test]
    fn leading_repeated_and_trailing_blanks_make_no_empty_words() {
        assert_eq!(word_texts(&[" ", "4", "2", " deals"]), ["42", "deals"]);
        assert_eq!(word_texts(&[" at", " ", "▁", "4", " "]), ["at", "4"]);
        assert!(group_tokens(&toks(&[" ", "▁"])).is_empty());
        assert!(group_tokens(&[]).is_empty());
    }

    #[test]
    fn a_currency_symbol_gets_back_only_the_space_its_tokens_had() {
        let fix = |text: &str, tokens: &[&str]| restore_currency_spaces(text, &toks(tokens));
        assert_eq!(fix("is$5, or£6.", &[" is", " ", "$", "5", ",", " or", "▁", "£", "6", "."]), "is $5, or £6.");
        assert_eq!(fix("US$5 is€4", &[" US", "$", "5", " is", " ", "€", "4"]), "US$5 is €4");
        // Nothing to separate it from at the start of the text.
        assert_eq!(fix("$5 more", &[" ", "$", "5", " more"]), "$5 more");
    }

    #[test]
    fn text_without_a_currency_symbol_is_untouched() {
        let text = "Well, it was-5 degrees at 4:15.  Really?";
        assert_eq!(restore_currency_spaces(text, &toks(&[" Well", ",", " it", " was", " -", "5"])), text);
        assert_eq!(restore_currency_spaces("no tokens$5", &[]), "no tokens$5");
    }
}
