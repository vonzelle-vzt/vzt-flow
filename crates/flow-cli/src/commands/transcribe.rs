use std::path::Path;
use std::time::Instant;

use anyhow::Result;
use flow_core::{
    dictionary, parakeet_model_dir, transcribe_long, ParakeetTranscriber, TimestampGranularity,
    TranscriptSegment,
};
use serde::Serialize;

use super::listen::apply_standalone_pipeline;
use super::load_audio_as_f32;

/// `--json` output. Stable shape — downstream editors (vzt-reel-clipper) cut
/// and caption against it, so fields are added, never renamed or removed.
#[derive(Serialize)]
struct JsonOutput<'a> {
    /// Final text: dictionary-corrected, then run through `--mode` if given.
    text: &'a str,
    /// Pre-cleanup model output, dictionary-corrected.
    raw: &'a str,
    duration_s: f64,
    rtf: f64,
    /// Sentence-ish spans, regrouped from `words`.
    segments: &'a [TranscriptSegment],
    /// One entry per word, in absolute seconds from the start of the file.
    ///
    /// Word texts are dictionary-corrected but never LLM-cleaned: `--mode
    /// polish` rewrites whole sentences, which would leave the timings
    /// pointing at words that are no longer there.
    words: &'a [TranscriptSegment],
}

pub fn run(file: &Path, mode: Option<&str>, json: bool) -> Result<()> {
    // Every human-facing line is suppressed under --json so stdout carries
    // exactly one JSON object. Chunk progress already goes to stderr.
    macro_rules! say {
        ($($arg:tt)*) => { if !json { println!($($arg)*); } };
    }

    say!("Loading audio: {}", file.display());
    let (samples, duration) = load_audio_as_f32(file)?;
    say!("Audio duration: {:.2}s", duration.as_secs_f64());

    let model_dir = parakeet_model_dir()?;
    say!("Loading Parakeet model from {}...", model_dir.display());
    let mut engine = ParakeetTranscriber::load(&model_dir)?;
    say!("Model load time: {:.2}s", engine.load_time.as_secs_f64());

    // Word timings only matter to machine consumers, and asking for them
    // changes what the engine returns, so keep the human path on the default.
    if json {
        engine = engine.with_granularity(TimestampGranularity::Word);
    }

    let started = Instant::now();
    // Route through the chunker so multi-minute clips don't OOM the engine;
    // audio ≤35s still takes the single-pass path inside `transcribe_long`.
    let transcript = transcribe_long(&samples, &mut engine)?;
    let elapsed = started.elapsed();

    let rtf = if duration.as_secs_f64() > 0.0 {
        elapsed.as_secs_f64() / duration.as_secs_f64()
    } else {
        0.0
    };

    let dict = dictionary::load_or_seed().unwrap_or_default();
    let corrected = dictionary::correct(&transcript.text, &dict);

    let final_text = match mode {
        Some(m) => apply_standalone_pipeline(&corrected, m),
        None => corrected.clone(),
    };

    if json {
        let correct_span = |s: &TranscriptSegment| TranscriptSegment {
            start: s.start,
            end: s.end,
            text: dictionary::correct(&s.text, &dict),
        };
        let words: Vec<TranscriptSegment> =
            transcript.words.as_deref().unwrap_or_default().iter().map(correct_span).collect();
        let segments: Vec<TranscriptSegment> =
            transcript.segments.as_deref().unwrap_or_default().iter().map(correct_span).collect();

        let out = JsonOutput {
            text: &final_text,
            raw: &corrected,
            duration_s: duration.as_secs_f64(),
            rtf,
            segments: &segments,
            words: &words,
        };
        println!("{}", serde_json::to_string(&out)?);
        return Ok(());
    }

    println!("\n--- Transcript ---");
    println!("{final_text}");
    println!("------------------\n");
    println!(
        "Transcription wall time: {:.3}s | audio: {:.2}s | realtime factor: {:.3}x",
        elapsed.as_secs_f64(),
        duration.as_secs_f64(),
        rtf
    );

    if let Some(segments) = transcript.segments {
        println!("\nSegments:");
        for seg in segments {
            println!("  [{:.2}s - {:.2}s] {}", seg.start, seg.end, seg.text);
        }
    }

    Ok(())
}
