//! Ad-hoc verification helper (not part of the CLI): replays a corpus of raw
//! transcripts through the real `LlamaCleanupProvider` and reports how many
//! came back as a glossary echo — the failure where the model, handed a
//! dictionary-injected system prompt, answers by reciting the term list
//! instead of correcting the speaker's words (see `cleanup::is_glossary_echo`).
//!
//! Exists because the per-input alternative (`flow clean-test`) pays the
//! model load plus several seconds of one-time Metal pipeline JIT on *every*
//! invocation, which is far too slow for a corpus. This loads the provider
//! once and reuses it, so a 70-line corpus runs in under a minute.
//!
//! Usage:
//!
//! ```text
//! cargo run --release --example cleanup_replay -- <corpus.jsonl>
//! ```
//!
//! The corpus is JSON Lines, one record per dictation, mirroring the shape
//! of `~/.config/vzt-flow/history.jsonl`:
//!
//! ```json
//! {"raw_text": "Merge.", "mode": "clean"}
//! ```
//!
//! `mode` is optional and defaults to `clean`. An optional `expect_clean`
//! field (the `clean_text` the same row produced historically) is ignored by
//! the pass/fail verdict — small-model output is not stable enough across
//! builds to assert on verbatim — but is printed so a control run can be
//! eyeballed for "still cleaned, not silently falling back to raw".
//!
//! Runs against the machine's REAL dictionary (`dictionary::load_or_seed`),
//! because the term list is exactly the input that triggers the bug.
//!
//! Exits non-zero if any input echoed the glossary, so it works as a gate.
//! Rejections by the other output guards (length, dropped content) are counted
//! and reported but don't fail the run: a rejected generation is a guard doing
//! its job, and the user gets their raw words.
//!
//! ```text
//! cargo run --release --example cleanup_replay -- --offline <history.jsonl>
//! ```
//!
//! `--offline` loads no model. It runs `cleanup::dropped_content_words` over
//! the (`raw_text`, `clean_text`) pairs already in the file and prints the rows
//! it would have rejected, with the words it says were lost — the way to
//! measure a change to that guard's excuse rules, in milliseconds and on every
//! platform. Its output quotes the corpus; keep it out of the repo too.

use flow_core::cleanup::{self, DROP_GUARD_MAX_WORDS};
use flow_core::dictionary;

#[derive(serde::Deserialize)]
struct Row {
    raw_text: String,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default, alias = "clean_text")]
    expect_clean: Option<String>,
}

fn main() -> anyhow::Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let is_offline = args.iter().any(|a| a == "--offline");
    args.retain(|a| a != "--offline");
    let path = args.first().expect("usage: cleanup_replay [--offline] <corpus.jsonl>");
    let corpus = std::fs::read_to_string(path)?;
    let mut rows: Vec<Row> = corpus
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let dict = dictionary::load_or_seed().unwrap_or_default();
    // History records `raw_text` as the ASR produced it. Cleanup (and so its
    // guards) sees it after the dictionary pass, so apply that here too —
    // otherwise a term the dictionary fixed reads as a word the LLM dropped.
    for row in &mut rows {
        row.raw_text = dictionary::correct(&row.raw_text, &dict);
    }
    let terms: Vec<String> = dict.into_iter().map(|d| d.term).collect();

    if is_offline {
        offline(&rows, &terms);
        return Ok(());
    }
    replay(&rows, &terms)
}

/// Why the guards refuse `out` as a clean-mode cleanup of `raw`, in the order
/// `cleanup::accept_generation` applies them. "dropped" is reported at every
/// length; the caller decides whether DROP_GUARD_MAX_WORDS applies.
fn rejection(raw: &str, out: &str, terms: &[String]) -> Option<&'static str> {
    if cleanup::is_glossary_echo(out, terms) {
        Some("echo")
    } else if cleanup::output_length_out_of_bounds(raw, out) {
        Some("length")
    } else if !cleanup::dropped_content_words(raw, out).is_empty() {
        Some("dropped")
    } else {
        None
    }
}

fn offline(rows: &[Row], terms: &[String]) {
    // [at or under DROP_GUARD_MAX_WORDS, over it (where the app doesn't apply
    // the dropped-content guard — measured to show why)]
    let (mut evaluated, mut older_guards, mut dropped) = ([0usize; 2], [0usize; 2], [0usize; 2]);
    for (i, row) in rows.iter().enumerate() {
        let Some(clean) = row.expect_clean.as_deref().filter(|c| !c.trim().is_empty()) else { continue };
        // Matched on the string: `Mode::parse` maps "code" rows to Clean.
        if row.mode.as_deref().unwrap_or("clean") != "clean" || clean == row.raw_text {
            continue;
        }
        let n = row.raw_text.split_whitespace().count();
        let band = usize::from(n > DROP_GUARD_MAX_WORDS);
        evaluated[band] += 1;
        match rejection(&row.raw_text, clean, terms) {
            Some("dropped") => {
                dropped[band] += 1;
                println!("[{i:>4}] {n} words, lost {:?}", cleanup::dropped_content_words(&row.raw_text, clean));
            }
            Some(_) => older_guards[band] += 1,
            None => {}
        }
    }
    println!();
    for (band, sign) in ["<=", "> "].iter().enumerate() {
        println!(
            "{sign} {DROP_GUARD_MAX_WORDS} words : {} evaluated, {} dropped content, {} echo/length",
            evaluated[band], dropped[band], older_guards[band]
        );
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn replay(rows: &[Row], terms: &[String]) -> anyhow::Result<()> {
    use flow_core::cleanup::{CleanupContext, CleanupProvider, Mode};
    use std::sync::atomic::AtomicBool;

    eprintln!("dictionary  : {} terms", terms.len());

    let model_path = flow_core::models::cleanup_model_path()?;
    let provider = flow_core::cleanup::LlamaCleanupProvider::load(&model_path)?;
    eprintln!("model load  : {:.2}s", provider.load_time.as_secs_f64());

    // Untimed warm-up, same rationale as `clean_test`: forces the one-time
    // Metal kernel-pipeline JIT outside the measured replay.
    let cancel = AtomicBool::new(false);
    let _ = provider.clean("this is a warm up call", Mode::Clean, &CleanupContext::default(), &cancel);

    let mut echoes = 0usize;
    let mut fallbacks = 0usize;
    let mut rejections: std::collections::BTreeMap<&str, usize> = Default::default();
    let mut latencies_ms: Vec<u128> = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let ctx = CleanupContext {
            app_name: None,
            tone: "neutral".to_string(),
            dictionary_terms: terms.to_vec(),
        };
        let mode = Mode::parse(row.mode.as_deref().unwrap_or("clean"));
        let cancel = AtomicBool::new(false);
        let started = std::time::Instant::now();
        let out = provider.clean(&row.raw_text, mode, &ctx, &cancel)?;
        let latency_ms = started.elapsed().as_millis();
        latencies_ms.push(latency_ms);

        // Judge the *generation*, not the guard: `clean()` converts a
        // rejected echo into an empty string (the "no usable output → raw
        // fallback" contract every caller shares), so an empty result for a
        // non-empty input is exactly what a working guard looks like, and a
        // surviving echo is what a broken one looks like. Both are counted.
        let echoed = cleanup::is_glossary_echo(&out, terms);
        let fell_back = out.trim().is_empty() && !row.raw_text.trim().is_empty();
        if echoed {
            echoes += 1;
        }
        if fell_back {
            fallbacks += 1;
        }
        // `clean()` doesn't say which guard refused a generation, or that it
        // kept one segment of a long input raw. Decoding is greedy, so asking
        // again without the guards reproduces what they saw.
        let segments = cleanup::split_into_segments(&row.raw_text);
        if mode == Mode::Clean && (fell_back || segments.len() > 1) {
            let system = cleanup::build_system_prompt(mode, &ctx);
            for seg in &segments {
                // The app's own output budget (`cleanup::max_new_tokens_for`):
                // a looping generation must be cut off here as it is there.
                let budget = 300.max((seg.chars().count() as f64 / 4.0 * 1.3).ceil() as i32);
                let unguarded = provider.generate_raw(&system, &format!("{seg} /no_think"), budget, &cancel)?;
                let long = seg.split_whitespace().count() > DROP_GUARD_MAX_WORDS;
                if let Some(why) = rejection(seg, &unguarded, terms).filter(|&w| !(long && w == "dropped")) {
                    *rejections.entry(why).or_default() += 1;
                } else if fell_back {
                    *rejections.entry("other").or_default() += 1;
                }
            }
        }

        let verdict = if echoed {
            "ECHO"
        } else if fell_back {
            "fallback"
        } else {
            "ok"
        };
        // Word counts, so a content drop (a summary instead of a correction)
        // is visible per row; `clean()`'s length guard turns one into a
        // fallback, logged on stderr as "output has N words for a M-word input".
        println!(
            "[{:>3}] {:<8} {:>5}ms words {}→{} in={:?}",
            i,
            verdict,
            latency_ms,
            row.raw_text.split_whitespace().count(),
            out.split_whitespace().count(),
            truncate(&row.raw_text, 60)
        );
        println!("            out={:?}", truncate(&out, 90));
        if let Some(expected) = &row.expect_clean {
            if expected.trim() != out.trim() {
                println!("            was={:?}", truncate(expected, 90));
            }
        }
    }

    println!();
    println!("echoes    : {}/{}", echoes, rows.len());
    println!("fallbacks : {}/{}", fallbacks, rows.len());
    println!("rejected generations, by guard : {rejections:?}");
    latencies_ms.sort_unstable();
    let percentile = |p: usize| latencies_ms.get((latencies_ms.len() * p / 100).min(latencies_ms.len().saturating_sub(1)));
    println!("latency   : p50 {:?} ms, p95 {:?} ms", percentile(50).unwrap_or(&0), percentile(95).unwrap_or(&0));

    // Drop the provider (and with it the llama.cpp model, backend and Metal
    // residency sets) BEFORE exiting. `std::process::exit` skips destructors,
    // and tearing the process down with a live Metal context trips ggml's
    // `GGML_ASSERT([rsets->data count] == 0)` — which aborts with 134 and
    // makes this harness's exit code useless as a gate.
    drop(provider);
    if echoes > 0 {
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let head: String = s.chars().take(n).collect();
    format!("{head}…")
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn replay(_rows: &[Row], _terms: &[String]) -> anyhow::Result<()> {
    eprintln!("cleanup_replay needs the embedded llama.cpp provider (Apple Silicon macOS only); --offline does not");
    std::process::exit(2);
}
