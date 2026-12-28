//! LLM cleanup engine: fixes up a raw ASR transcript (filler words, false
//! starts, grammar/punctuation) or restructures it for the target app
//! ("polish"), via an embedded llama.cpp model.
//!
//! # Model choice
//!
//! Qwen3-1.7B-Instruct, GGUF, Q4_K_M
//! (`unsloth/Qwen3-1.7B-GGUF:Qwen3-1.7B-Q4_K_M.gguf`, ~1.1GB, sha256
//! `b139949c5bd74937ad8ed8c8cf3d9ffb1e99c866c823204dc42c0d91fa181897`).
//! `llama-cpp-2` reads the chat template baked into the GGUF via
//! `LlamaModel::chat_template`/`apply_chat_template` rather than hardcoding
//! one, so it handles Qwen3's template the same generic way it'd handle
//! Llama 3.2's — there was no fallback needed.
//!
//! # Timeout model
//!
//! The trait runs generation on the calling thread but checks a shared
//! `cancel` flag once per generated token (see `clean`'s `cancel`
//! parameter), plus a per-call output-token budget (scaled from the input's
//! length, floored at [`MIN_NEW_TOKENS`] and capped at
//! [`MAX_NEW_TOKENS_CEILING`] — see `generate`) as an absolute safety valve.
//! The hard wall-clock deadline itself lives one level up, in
//! `cleanup_manager::spawn`: it races
//! the call on a worker thread against a timer computed by
//! `cleanup_manager::cleanup_deadline_ms`, and if the timer wins it
//! sets `cancel`, waits a short grace period, and **joins** the worker
//! thread before returning the raw transcript — a live llama.cpp
//! context/thread is never detached. (An earlier version of this file did
//! detach on timeout; that orphaned a Metal-backed generation thread and
//! crashed at process exit with `GGML_ASSERT([rsets->data count] == 0)` —
//! cooperative cancellation + join is the fix.)

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use anyhow::{Context, Result};

/// How much (if any) LLM rewriting to apply. `Raw` never touches the LLM —
/// Parakeet already punctuates, so "raw" mode is a pure passthrough.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Raw,
    Clean,
    Polish,
}

impl Mode {
    pub fn parse(s: &str) -> Mode {
        match s.to_lowercase().as_str() {
            "raw" => Mode::Raw,
            "polish" => Mode::Polish,
            _ => Mode::Clean,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Mode::Raw => "raw",
            Mode::Clean => "clean",
            Mode::Polish => "polish",
        }
    }
}

/// Context passed to the cleanup provider so it can tailor its output to
/// where the transcript is headed.
#[derive(Debug, Clone, Default)]
pub struct CleanupContext {
    pub app_name: Option<String>,
    pub tone: String,
    pub dictionary_terms: Vec<String>,
}

/// A cleanup engine. Implementations must be safe to share across threads
/// (the cleanup manager owns one instance behind a lazy-load/idle-unload
/// lifecycle identical to the transcriber's).
pub trait CleanupProvider: Send + Sync {
    /// `cancel` is checked cooperatively (once per generated token) so a
    /// caller can abort a long-running generation from another thread by
    /// setting it — see the module docs on the timeout model.
    ///
    /// Contract: a non-empty result is always *complete* text — never a
    /// generation truncated by `cancel` — so a caller may use a non-empty
    /// result even when it arrives after the deadline (segmented cleanup
    /// returns the segments it finished plus the rest raw). Empty means "no
    /// usable output, fall back to raw".
    fn clean(&self, raw: &str, mode: Mode, ctx: &CleanupContext, cancel: &AtomicBool) -> Result<String>;

    /// Free-form generation on the same resident model, for the callers that
    /// aren't dictation cleanup — the meeting summary and the interview
    /// coach, both of which reach it through `crate::llm`. `system` and
    /// `user` are the entire prompt (nothing is built for you the way
    /// [`build_system_prompt`] builds `clean`'s), and `max_new_tokens` is an
    /// explicit budget rather than one sized from the input: a ~90-token
    /// coaching tip must not be budgeted as though it were a full cleanup
    /// pass, however long the transcript behind it is.
    ///
    /// `cancel` is checked cooperatively, as in [`Self::clean`] — but unlike
    /// `clean`, a cancelled call may return truncated text, so a caller that
    /// set `cancel` must discard the result.
    ///
    /// Defaults to `Ok(String::new())` — the established "no usable output"
    /// contract — so every existing implementor ([`PassthroughProvider`] and
    /// the test providers) is unaffected, and a provider that simply can't do
    /// free-form generation degrades rather than failing.
    fn generate_raw(
        &self,
        _system: &str,
        _user: &str,
        _max_new_tokens: i32,
        _cancel: &AtomicBool,
    ) -> Result<String> {
        Ok(String::new())
    }
}

/// Always returns the input unchanged. Used when no model is loaded (or
/// couldn't be), and in tests.
pub struct PassthroughProvider;

impl CleanupProvider for PassthroughProvider {
    fn clean(&self, raw: &str, _mode: Mode, _ctx: &CleanupContext, _cancel: &AtomicBool) -> Result<String> {
        Ok(raw.to_string())
    }
}

/// Floor on the output-token budget for a single generation call — the
/// previous flat value, kept as the minimum so short dictations (the common
/// case) generate exactly as before.
const MIN_NEW_TOKENS: i32 = 300;

/// Ceiling on the output-token budget regardless of input length, so a
/// pathological input can't turn one cleanup call into a many-minute
/// generation even when the context has room for it. The *wall-clock*
/// deadline (see `cleanup_manager::cleanup_deadline_ms`) is what actually
/// bounds latency in practice; this just bounds compute per call.
const MAX_NEW_TOKENS_CEILING: i32 = 3000;

/// Rough characters-per-token estimate for English dictation text under
/// Qwen3's BPE tokenizer, used only to *size* the output-token budget below
/// — not for exact accounting (the real prompt token count from
/// `str_to_token` is what gates the hard skip-cleanup decision in
/// `generate`).
const CHARS_PER_TOKEN_ESTIMATE: f64 = 4.0;

/// Cleanup output is about as long as its input (grammar/filler-word fixes,
/// not summarization), so the output-token budget starts from a 1:1 token
/// estimate with 30% headroom for cases where the model expands slightly
/// (spelled-out terms, added punctuation). Mirrored by
/// `cleanup_manager::cleanup_deadline_ms`'s own per-char timing derivation.
const OUTPUT_TOKEN_HEADROOM: f64 = 1.3;

/// Raised from 4096 to fit a long-form dictation's prompt (a 10-minute
/// ramble is ~1500 words / ~2000+ tokens) plus a comparable output budget
/// within one context — Qwen3-1.7B supports up to 32K natively, so 8192
/// leaves plenty of headroom while still being cheap to allocate.
const CONTEXT_SIZE: u32 = 8192;

/// Whether a prompt of `prompt_tokens` leaves a safe budget for at least
/// [`MIN_NEW_TOKENS`] of output within `context_size` — if not, cleanup
/// should be skipped outright (raw fallback) rather than truncate the
/// speaker's words to fit. Factored out of `generate` (which is
/// macOS/llama.cpp-only) so it's unit-testable on every platform.
fn prompt_fits_context(prompt_tokens: u32, context_size: u32) -> bool {
    let safe_budget = context_size.saturating_sub(MIN_NEW_TOKENS as u32);
    prompt_tokens < safe_budget
}

/// Sizes the output-token budget for a generation call from the input's
/// character length: a 1:1 token estimate (with headroom) floored at
/// [`MIN_NEW_TOKENS`], capped at [`MAX_NEW_TOKENS_CEILING`], and further
/// clamped to whatever room is actually left in the context after the
/// prompt. Factored out of `generate` so it's unit-testable on every
/// platform. Caller must have already checked [`prompt_fits_context`].
fn max_new_tokens_for(input_char_len: usize, prompt_tokens: u32, context_size: u32) -> i32 {
    let estimated = ((input_char_len as f64 / CHARS_PER_TOKEN_ESTIMATE) * OUTPUT_TOKEN_HEADROOM).ceil() as i32;
    estimated
        .clamp(MIN_NEW_TOKENS, MAX_NEW_TOKENS_CEILING)
        .min((context_size - prompt_tokens) as i32)
}

/// Clamps an explicitly-requested token budget to both the ceiling and the
/// remaining context space. Unlike [`max_new_tokens_for`], this does NOT
/// floor at [`MIN_NEW_TOKENS`] — a caller that requests 90 tokens (e.g. a
/// coaching tip) means 90, not 300. Factored out of `generate` so it's
/// unit-testable on every platform.
fn explicit_new_tokens(requested: i32, prompt_tokens: u32) -> i32 {
    requested
        .min(MAX_NEW_TOKENS_CEILING)
        .min((CONTEXT_SIZE - prompt_tokens) as i32)
        .max(1)
}

#[cfg(target_os = "macos")]
mod llama_impl {
    use super::*;
    use llama_cpp_2::context::params::LlamaContextParams;
    use llama_cpp_2::llama_backend::LlamaBackend;
    use llama_cpp_2::llama_batch::LlamaBatch;
    use llama_cpp_2::model::params::LlamaModelParams;
    use llama_cpp_2::model::{LlamaChatMessage, LlamaChatTemplate, LlamaModel};
    use llama_cpp_2::sampling::LlamaSampler;
    use std::num::NonZeroU32;
    use std::sync::atomic::{AtomicBool as LogFlag, Ordering as LogOrdering};

    /// Keeps llama.cpp's warnings and errors on stderr (the app's log file)
    /// and drops the rest: 0.1.161 writes ~210 KB of debug lines per
    /// generation. Not `void_logs()`, because some failures are *only* logged:
    /// a missing GPU silently falls back to CPU, and an `Err` from `decode`
    /// does not carry its cause.
    fn quiet_logs() {
        unsafe extern "C" fn log(
            level: llama_cpp_sys_2::ggml_log_level,
            text: *const std::os::raw::c_char,
            _user: *mut std::os::raw::c_void,
        ) {
            // CONT continues the previous line, so it shares that line's fate.
            static SHOWN: LogFlag = LogFlag::new(false);
            let show = if level == llama_cpp_sys_2::GGML_LOG_LEVEL_CONT {
                SHOWN.load(LogOrdering::Relaxed)
            } else {
                let s = level == llama_cpp_sys_2::GGML_LOG_LEVEL_WARN
                    || level == llama_cpp_sys_2::GGML_LOG_LEVEL_ERROR;
                SHOWN.store(s, LogOrdering::Relaxed);
                s
            };
            if show && !text.is_null() {
                use std::io::Write;
                // Not `eprint!`, which panics if stderr is closed: unwinding
                // into C++ would abort the app.
                let line = unsafe { std::ffi::CStr::from_ptr(text) };
                let _ = std::io::stderr().write_all(line.to_bytes());
            }
        }
        unsafe { llama_cpp_sys_2::llama_log_set(Some(log), std::ptr::null_mut()) };
    }

    // Bound each native decode and allow cancellation between prefill batches.
    // Preserve the previous native logical batch size for short prompts.
    // The backend still uses its smaller physical micro-batches internally.
    const PROMPT_BATCH_TOKENS: usize = 2048;

    pub struct LlamaCleanupProvider {
        model: LlamaModel,
        backend: LlamaBackend,
        chat_template: LlamaChatTemplate,
        pub load_time: std::time::Duration,
    }

    impl LlamaCleanupProvider {
        pub fn load(model_path: &Path) -> Result<Self> {
            if !model_path.exists() {
                anyhow::bail!(
                    "cleanup model not found at {}. Run `flow models download cleanup` first.",
                    model_path.display()
                );
            }
            let started = Instant::now();
            let backend = LlamaBackend::init().context("failed to init llama.cpp backend")?;
            quiet_logs();
            // Offload every layer to Metal; llama.cpp caps this at the
            // model's actual layer count, so a large number just means
            // "as much as fits".
            let model_params = LlamaModelParams::default().with_n_gpu_layers(1_000_000);
            let model = LlamaModel::load_from_file(&backend, model_path, &model_params)
                .with_context(|| format!("failed to load cleanup model from {}", model_path.display()))?;
            let chat_template = model
                .chat_template(None)
                .context("cleanup model has no baked-in chat template")?;
            Ok(Self { model, backend, chat_template, load_time: started.elapsed() })
        }

        /// `max_new_tokens`: `None` sizes the output budget from
        /// `input_char_len` via [`max_new_tokens_for`] — the dictation path,
        /// floored at [`MIN_NEW_TOKENS`] so a short dictation is never cut
        /// short. `Some(n)` takes `n` as the caller's own budget, clamped
        /// only to the context room actually left after the prompt and
        /// deliberately **not** floored: a caller that asks for 90 tokens
        /// (a coaching tip) means 90, not 300.
        ///
        /// Returns the generation and whether it stopped because `cancel`
        /// was set (i.e. the text is truncated).
        fn generate(
            &self,
            prompt_messages: &[(&str, String)],
            input_char_len: usize,
            max_new_tokens: Option<i32>,
            cancel: &AtomicBool,
        ) -> Result<(String, bool)> {
            let messages: Vec<LlamaChatMessage> = prompt_messages
                .iter()
                .map(|(role, content)| LlamaChatMessage::new(role.to_string(), content.clone()))
                .collect::<std::result::Result<_, _>>()
                .context("failed to build chat messages")?;
            let prompt = self
                .model
                .apply_chat_template(&self.chat_template, &messages, true)
                .context("failed to apply chat template")?;

            let ctx_params = LlamaContextParams::default()
                .with_n_ctx(NonZeroU32::new(CONTEXT_SIZE))
                .with_n_batch(PROMPT_BATCH_TOKENS as u32);
            let mut llama_ctx = self
                .model
                .new_context(&self.backend, ctx_params)
                .context("failed to create llama context")?;

            // `add_special = true, parse_special = true`: BOS if the model is
            // configured for one, and the chat template's `<|im_start|>`-style
            // markers tokenized as control tokens rather than plain text.
            let vocab = self.model.vocab();
            let tokens = vocab.tokenize(prompt.as_bytes(), true, true);
            if tokens.is_empty() {
                return Ok((String::new(), false));
            }

            // If the prompt alone doesn't leave a safe budget for output,
            // don't attempt cleanup at all — SKIP deliberately (raw
            // fallback, via the same empty-output path the caller already
            // treats as "no usable output") rather than truncate the
            // speaker's words to fit.
            let prompt_tokens = tokens.len() as u32;
            if !prompt_fits_context(prompt_tokens, CONTEXT_SIZE) {
                eprintln!(
                    "[vzt-flow] cleanup: prompt is {prompt_tokens} tokens (context budget {CONTEXT_SIZE}); \
                     skipping cleanup and pasting the raw transcript rather than truncating it"
                );
                return Ok((String::new(), false));
            }

            // Size the output-token budget from the input length so long
            // dictations aren't cut off at the old flat 300-token limit;
            // still clamped to the remaining context room so it can never
            // overrun what's actually left after the prompt. An explicit
            // budget from the caller skips the sizing (and the floor) but
            // still applies the ceiling — `prompt_fits_context` above
            // guarantees the subtraction leaves at least MIN_NEW_TOKENS, so
            // the `.max(1)` is belt-and-braces rather than load-bearing.
            let max_new_tokens = match max_new_tokens {
                None => max_new_tokens_for(input_char_len, prompt_tokens, CONTEXT_SIZE),
                Some(n) => explicit_new_tokens(n, prompt_tokens),
            };

            let mut batch = LlamaBatch::new(PROMPT_BATCH_TOKENS, 1);
            let last_index = tokens.len() - 1;
            // Allocating a larger LlamaBatch does not enlarge the context's
            // n_batch. Sending the whole merge prompt could abort in native
            // code before Rust could return an error. Decode bounded slices,
            // preserving absolute positions and requesting only final logits.
            for (chunk_index, chunk) in tokens.chunks(PROMPT_BATCH_TOKENS).enumerate() {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    return Ok((String::new(), true));
                }
                batch.clear();
                for (i, token) in chunk.iter().enumerate() {
                    let position = chunk_index * PROMPT_BATCH_TOKENS + i;
                    batch.add(*token, position as i32, &[0], position == last_index)?;
                }
                llama_ctx.decode(&mut batch).context("prompt prefill decode failed")?;
            }

            let mut sampler = LlamaSampler::chain_simple([LlamaSampler::dist(1234), LlamaSampler::greedy()]);
            let mut n_cur = tokens.len() as i32;
            let mut decoder = encoding_rs::UTF_8.new_decoder();
            let mut output = String::new();
            let mut cancelled = false;

            for _ in 0..max_new_tokens {
                // Checked once per token (not mid-decode — llama.cpp gives
                // no hook to interrupt a single `decode` call in flight) so
                // a timeout from the caller stops us within one token's
                // worth of work instead of running to max_new_tokens.
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    cancelled = true;
                    break;
                }
                let token = sampler.sample(&llama_ctx, batch.n_tokens() - 1);
                sampler.accept(token);
                if vocab.is_eog(token) {
                    break;
                }
                let bytes = vocab.token_to_piece(token, true, None);
                // llama.cpp reports an unknown token type as a zero-length
                // piece; fail the generation (raw fallback) rather than
                // silently decode on past it.
                anyhow::ensure!(!bytes.is_empty(), "failed to decode token {token}: unknown token type");
                push_piece(&mut decoder, &bytes, &mut output);

                batch.clear();
                batch.add(token, n_cur, &[0], true)?;
                n_cur += 1;
                llama_ctx.decode(&mut batch).context("decode step failed")?;
            }

            Ok((strip_think_block(&output), cancelled))
        }

        /// Summarizes a meeting transcript into `## Summary` + `## Action
        /// items` markdown (see [`build_summary_prompt`]). Reuses the same
        /// token-budgeted, cooperatively-cancellable generation path as
        /// cleanup — the caller (meeting mode) truncates an over-long
        /// transcript to a context-safe tail before calling, so `generate`'s
        /// prompt-fits-context guard is never the thing that trips here.
        pub fn summarize(&self, transcript: &str, cancel: &AtomicBool) -> Result<String> {
            let system = build_summary_prompt();
            // Same Qwen3 `/no_think` suppression rationale as `clean`.
            let user = format!("{transcript} /no_think");
            self.generate(&[("system", system), ("user", user)], transcript.chars().count(), None, cancel)
                .map(|(text, _)| text)
        }

        /// One cleanup generation for `text` (a whole short dictation, or one
        /// segment of a long one), through [`accept_generation`].
        fn clean_once(&self, text: &str, mode: Mode, ctx: &CleanupContext, cancel: &AtomicBool) -> Result<String> {
            let system = build_system_prompt(mode, ctx);
            // Qwen3's chat template enables its <think>...</think>
            // reasoning mode by default; left on, the model spends the
            // entire token budget reasoning out loud and never reaches the
            // actual corrected text within the deadline. `/no_think` is
            // Qwen3's own documented per-turn switch to suppress it — far
            // cheaper than trying to parse past a (possibly truncated)
            // thinking block.
            let user = format!("{text} /no_think");
            let (out, cancelled) =
                self.generate(&[("system", system), ("user", user)], text.chars().count(), None, cancel)?;
            Ok(accept_generation(text, out, mode, &ctx.dictionary_terms, cancelled))
        }
    }

    impl CleanupProvider for LlamaCleanupProvider {
        fn clean(&self, raw: &str, mode: Mode, ctx: &CleanupContext, cancel: &AtomicBool) -> Result<String> {
            // An empty (or whitespace-only) user turn has nothing for the
            // model to "correct" — sent through the dictionary-injected
            // system prompt anyway (any mode but Raw, which never touches
            // the LLM to begin with), Qwen3 completes by echoing the
            // glossary term list back instead (e.g. `flow clean-test ""`
            // pasted 19 brand names on a silent hotkey press). Short-circuit
            // before the prompt is even built, for every mode.
            // `Ok(String::new())` (not `Ok(raw.to_string())`) so this hits
            // the exact same `text.trim().is_empty()` "no usable output"
            // branch every caller already has for a failed/empty
            // generation — both `cleanup_manager::spawn` and
            // `clean_test::run` fall back to the original raw text there,
            // which for an empty/whitespace `raw` means pasting nothing (or
            // harmless whitespace), never LLM output.
            if raw.trim().is_empty() {
                return Ok(String::new());
            }
            if mode == Mode::Raw {
                return Ok(raw.to_string());
            }
            // Every generation — the whole input, or each segment of a long
            // one — passes `accept_generation`: the glossary-echo guard (the
            // empty-input check above is not enough; the model also recites
            // the glossary for healthy input with little to correct — 13 of
            // 699 real dictations), the output-length guard, and the
            // deadline-truncation check. All return `Ok(String::new())` on
            // rejection, the contract every caller already treats as "no
            // usable output → raw", so no call site changes.
            Ok(clean_in_segments(raw, mode, cancel, |text| self.clean_once(text, mode, ctx, cancel)))
        }

        /// Free-form generation on the same context/sampler/cancel machinery
        /// as `clean`, with the caller's own token budget. No dictionary
        /// block and no `/no_think` are added here — the caller owns the
        /// whole prompt, and the meeting/coaching prompts append their own.
        fn generate_raw(
            &self,
            system: &str,
            user: &str,
            max_new_tokens: i32,
            cancel: &AtomicBool,
        ) -> Result<String> {
            self.generate(
                &[("system", system.to_string()), ("user", user.to_string())],
                user.chars().count(),
                Some(max_new_tokens),
                cancel,
            )
            .map(|(text, _)| text)
        }
    }
}

#[cfg(target_os = "macos")]
pub use llama_impl::LlamaCleanupProvider;

/// Strips a leading `<think>...</think>` block (and any surrounding
/// whitespace) from a generation. Even with `/no_think` appended to the
/// user turn, Qwen3 still emits an (empty) think block as an artifact of
/// its chat template before the real answer — this removes it rather than
/// leaving `<think>\n\n</think>\n\n` glued onto the front of every result.
pub fn strip_think_block(text: &str) -> String {
    if let Some(start) = text.find("<think>") {
        if let Some(end_rel) = text[start..].find("</think>") {
            let end = start + end_rel + "</think>".len();
            let mut stripped = String::new();
            stripped.push_str(&text[..start]);
            stripped.push_str(&text[end..]);
            return stripped.trim().to_string();
        }
    }
    text.trim().to_string()
}

/// Lead-in sentence for the dictionary block in the system prompt. Held as a
/// constant because [`is_glossary_echo`] matches on it — the two must not
/// drift apart.
const GLOSSARY_LEAD_IN: &str = "Spell these terms exactly if the speaker says them:";

/// The lead-in used before the prompt was reordered (see
/// [`build_system_prompt`]). Still recognized by [`is_glossary_echo`]: it is
/// the exact string users were seeing pasted, and a model that has seen this
/// phrasing in training can reach for it regardless of what we now prompt
/// with.
const LEGACY_GLOSSARY_LEAD_IN: &str = "These terms are spelled:";

/// Whether `term` occurs in `haystack` (case-insensitively) as a standalone
/// term rather than buried inside a longer word — so the dictionary entry
/// "Expo" doesn't match "exposure". Boundaries are checked on raw bytes
/// because both sides are already lowercased ASCII-folded copies, and a
/// non-ASCII neighbour is treated as a boundary (a term butted against a CJK
/// character or an em-dash is still a standalone mention).
fn contains_term(haystack_lower: &str, term_lower: &str) -> bool {
    if term_lower.is_empty() {
        return false;
    }
    let bytes = haystack_lower.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = haystack_lower[from..].find(term_lower) {
        let start = from + rel;
        let end = start + term_lower.len();
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let after_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        // Overlapping occurrences matter ("VZT" inside "VZT Flow"), so step
        // one byte past the *start* of this match, not past its end.
        from = start + 1;
        if from >= haystack_lower.len() {
            break;
        }
    }
    false
}

/// Minimum number of distinct dictionary terms an output must recite before
/// it can be judged a glossary echo at all. Stops a small dictionary from
/// tripping the guard on an ordinary sentence — with a 4-term dictionary,
/// "I pushed Supabase and Whop to VZT" is 3 of 4 terms and perfectly real
/// speech. The consequence is that dictionaries below ~8 terms can't trip
/// [`is_glossary_echo`]; their echo is a handful of words rather than the
/// whole-transcript loss this guards against.
const MIN_ECHOED_TERMS: usize = 5;

/// Fraction of the dictionary an output must recite to count as an echo,
/// in tenths (7 = 70%).
const ECHO_TERM_RATIO_TENTHS: usize = 7;

/// Whether a generation is the model reciting the dictionary instead of
/// correcting the speaker — the failure where a dictation of "Merge." came
/// back as the full 19-term glossary and the speaker's words were lost
/// outright.
///
/// Two observed shapes, both matched here:
/// - `"These terms are spelled: Supabase, Whop, …"` — the prompt's own
///   sentence, regurgitated verbatim
/// - `"Supabase Whop VZT Resend …"` — the bare term list with no lead-in
///
/// The lead-in test is exact and unambiguous. Failing that, the test is
/// simply *how much of the dictionary the output recites*: a real transcript
/// essentially never contains 70% of the user's glossary, whereas an echo
/// contains all of it. Deliberately biased toward detection — a false
/// positive costs the user an LLM cleanup pass (they still get their raw,
/// dictionary-corrected transcript), while a false negative costs them
/// everything they just said.
///
/// Kept as a free function (not tied to the llama-only impl) so it's
/// unit-testable on every platform, mirroring [`build_system_prompt`].
pub fn is_glossary_echo(out: &str, terms: &[String]) -> bool {
    let out = out.trim();
    if out.is_empty() || terms.is_empty() {
        return false;
    }
    let lower = out.to_lowercase();
    if lower.contains(&GLOSSARY_LEAD_IN.to_lowercase())
        || lower.contains(&LEGACY_GLOSSARY_LEAD_IN.to_lowercase())
    {
        return true;
    }
    let matched = terms
        .iter()
        .filter(|t| contains_term(&lower, &t.to_lowercase()))
        .count();
    matched >= MIN_ECHOED_TERMS && matched * 10 >= terms.len() * ECHO_TERM_RATIO_TENTHS
}

/// Appends one token's bytes to `out`. A character can span several tokens (an
/// emoji usually does): `decoder` holds the incomplete bytes until the rest
/// arrive. The reservation must allow for those held bytes, because
/// `decode_to_string` writes only into spare capacity and silently drops a
/// character that does not fit.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn push_piece(decoder: &mut encoding_rs::Decoder, bytes: &[u8], out: &mut String) {
    out.reserve(decoder.max_utf8_buffer_length(bytes.len()).unwrap_or(bytes.len() * 3 + 16));
    let _ = decoder.decode_to_string(bytes, out, false);
}

/// Inputs at or below this many words are never length-guarded: a short
/// dictation's filler removal can legitimately halve it ("um, so, yes" → "Yes").
pub const LENGTH_GUARD_MIN_WORDS: usize = 40;
/// A cleanup keeping fewer than this fraction of a long input's words dropped
/// content (summarized, truncated, or answered instead of corrected).
pub const LENGTH_GUARD_MIN_RATIO: f64 = 0.75;
/// ...and one exceeding this fraction added content.
pub const LENGTH_GUARD_MAX_RATIO: f64 = 1.40;

/// Whether `output` is implausibly shorter or longer than `input` for a
/// correction pass. Cleanup only removes fillers and fixes grammar; a 1.7B
/// model occasionally summarizes instead — measured in this machine's history:
/// a 51-word dictation came back as the 9-word "TX3 / Create the design / Give
/// me three more designs" (ratio 0.18), and a 61-word one lost a third of its
/// sentences (0.62). Pure and platform-independent so it is unit-testable and
/// reusable by the replay harness.
pub fn output_length_out_of_bounds(input: &str, output: &str) -> bool {
    let n_in = input.split_whitespace().count();
    if n_in <= LENGTH_GUARD_MIN_WORDS {
        return false;
    }
    let ratio = output.split_whitespace().count() as f64 / n_in as f64;
    !(LENGTH_GUARD_MIN_RATIO..=LENGTH_GUARD_MAX_RATIO).contains(&ratio)
}

/// One word of a transcript, normalized for [`dropped_content_words`].
struct SpokenWord {
    text: String,
    /// First word of the text, or preceded by punctuation — where a discourse
    /// marker ("Well, …", "…, right?") sits, as opposed to "works well".
    after_pause: bool,
}

/// Inputs longer than this are not checked by the dropped-content guard;
/// [`output_length_out_of_bounds`] takes over there. Calibrated on this
/// machine's history: past this length most of what the model leaves out is a
/// restart or a restated sentence, not a loss (6 of 8 rejections, 8.8% of the
/// long cleanups), while up to it the guard caught 12 real losses in 78.
pub const DROP_GUARD_MAX_WORDS: usize = LENGTH_GUARD_MIN_WORDS;

/// Hesitation sounds: never content, dropped from both sides up front.
const HESITATIONS: &[&str] = &["um", "umm", "uh", "uhh", "uhm", "erm", "er", "ah", "eh", "hm", "hmm", "mm", "mhm"];

/// Fillers the clean prompt asks the model to remove, plus the additive
/// adverbs it drops from the front of a sentence ("Also, …", "and then …"),
/// wherever they occur.
const FILLERS: &[&str] =
    &["so", "basically", "actually", "literally", "honestly", "anyway", "oh", "also", "then", "just"];

/// Fillers only when used as discourse markers; otherwise real words ("turn
/// right", "works well", "is that okay"). See [`is_excusable_alone`].
const DISCOURSE_MARKERS: &[&str] = &["well", "right", "okay", "alright", "yes", "now"];

/// Short grammatical words a grammar fix legitimately adds, drops or swaps.
/// Deliberately absent: negations ([`NEGATIONS`]) and the connectives that
/// carry a condition or an order ("if", "unless", "before", "after", "until",
/// "without", "except") — losing one of those changes what was said.
const FUNCTION_WORDS: &[&str] = &[
    "a", "an", "the", "and", "or", "but", "of", "to", "in", "on", "at", "for", "from", "by", "with", "as", "than",
    "into", "onto", "up", "out", "off", "over", "about", "is", "am", "are", "was", "were", "be", "been", "being",
    "do", "does", "did", "done", "doing", "have", "has", "had", "having", "will", "would", "shall", "should", "can",
    "could", "may", "might", "i", "me", "my", "mine", "you", "your", "yours", "he", "him", "his", "she", "her",
    "hers", "it", "its", "we", "us", "our", "ours", "they", "them", "their", "theirs", "this", "that", "these",
    "those", "there", "here", "who", "whom", "which", "what", "because",
    "lets",
];

/// Function words by category, but losing one inverts the sentence. Contracted
/// forms arrive here as "not" ([`push_word`] expands "don't" to "do not").
const NEGATIONS: &[&str] = &["not", "no", "never", "none", "nothing", "nobody", "nowhere", "neither", "nor"];

const NUMBER_WORDS: &[&str] = &[
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve",
    "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen", "twenty", "thirty", "forty",
    "fifty", "sixty", "seventy", "eighty", "ninety", "hundred", "thousand", "million", "billion", "first", "second",
    "third", "fourth", "fifth", "sixth", "seventh", "eighth", "ninth", "tenth", "half", "quarter",
];

/// Endings that make two words with the same beginning the same word inflected.
const INFLECTIONS: &[&str] =
    &["", "s", "es", "ies", "y", "ed", "d", "ied", "ing", "er", "r", "est", "ly", "ally", "n", "en", "t"];

fn is_number(w: &str) -> bool {
    w.starts_with(|c: char| c.is_ascii_digit()) || NUMBER_WORDS.contains(&w)
}

/// Appends `w` (lowercase, apostrophes intact) to `words`, expanding
/// contractions so "don't" and "do not" are the same two words.
fn push_word(words: &mut Vec<SpokenWord>, w: &str, after_pause: bool) {
    let w = w.trim_matches('\'');
    let expanded: Vec<&str> = match w {
        "" => return,
        "can't" | "cant" | "cannot" => vec!["can", "not"],
        "won't" | "wont" => vec!["will", "not"],
        "ain't" | "aint" => vec!["is", "not"],
        "let's" => vec!["lets"],
        "gonna" => vec!["going", "to"],
        "wanna" => vec!["want", "to"],
        "gotta" => vec!["got", "to"],
        "gimme" => vec!["give", "me"],
        "lemme" => vec!["let", "me"],
        "kinda" => vec!["kind", "of"],
        "sorta" => vec!["sort", "of"],
        "cuz" | "cause" => vec!["because"],
        "yeah" | "yep" | "yup" => vec!["yes"],
        "ok" => vec!["okay"],
        "dont" | "doesnt" | "didnt" | "isnt" | "arent" | "wasnt" | "werent" | "havent" | "hasnt" | "hadnt"
        | "couldnt" | "shouldnt" | "wouldnt" => vec![&w[..w.len() - 2], "not"],
        _ => match w.split_once('\'') {
            Some((base, "t")) if base.ends_with('n') => vec![&base[..base.len() - 1], "not"],
            Some((base, "m")) => vec![base, "am"],
            Some((base, "re")) => vec![base, "are"],
            Some((base, "ll")) => vec![base, "will"],
            Some((base, "ve")) => vec![base, "have"],
            Some((base, "d")) => vec![base, "would"],
            Some((base, "s")) => vec![base],
            _ => vec![w],
        },
    };
    for (i, text) in expanded.into_iter().enumerate() {
        let text: String = text.chars().filter(|&c| c != '\'').collect();
        if !text.is_empty() && !HESITATIONS.contains(&text.as_str()) {
            words.push(SpokenWord { text, after_pause: after_pause && i == 0 });
        }
    }
}

/// Lowercase words of `text` with punctuation removed, contractions expanded,
/// hyphenated words split, `%`/`$`/`&`/`#` spelled out, hesitations gone and
/// back-to-back repeats ("the the", "I think I think") collapsed to one.
fn spoken_words(text: &str) -> Vec<SpokenWord> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut after_pause = true;
    // "$50" is spoken "fifty dollars": the symbol's word follows the amount.
    let mut owed_dollars = false;
    for c in text.to_lowercase().chars().chain([' ']) {
        let c = if c == '’' { '\'' } else { c };
        if c.is_alphanumeric() || c == '\'' {
            cur.push(c);
            continue;
        }
        if !cur.is_empty() {
            push_word(&mut words, &std::mem::take(&mut cur), after_pause);
            after_pause = false;
        }
        match c {
            '%' => push_word(&mut words, "percent", false),
            '$' => owed_dollars = true,
            '&' => push_word(&mut words, "and", false),
            '#' => push_word(&mut words, "number", false),
            c if !c.is_whitespace() => after_pause = true,
            _ if std::mem::take(&mut owed_dollars) => push_word(&mut words, "dollars", false),
            _ => {}
        }
    }
    for n in 1..=MAX_REPEATED_PHRASE_WORDS {
        let mut i = 0;
        while i + 2 * n <= words.len() {
            let same = (i..i + n).all(|k| words[k].text == words[k + n].text);
            // "five five five" is a phone number, not a stutter.
            if same && !(i..i + n).all(|k| is_number(&words[k].text)) {
                words.drain(i + n..i + 2 * n);
            } else {
                i += 1;
            }
        }
    }
    words
}

/// Longest phrase treated as a back-to-back repeat by [`spoken_words`].
const MAX_REPEATED_PHRASE_WORDS: usize = 5;

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diag = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let next = (diag + usize::from(ca != *cb)).min(row[j] + 1).min(row[j + 1] + 1);
            diag = std::mem::replace(&mut row[j + 1], next);
        }
    }
    row[b.len()]
}

/// Whether `b` is `a` respelled: a small edit distance for the length, and the
/// same first letter ("possible"/"impossible", "monday"/"sunday" are not).
fn is_respelling(a: &str, b: &str) -> bool {
    let len = a.chars().count().max(b.chars().count());
    len >= 5 && a.chars().next() == b.chars().next() && edit_distance(a, b) <= (len - 1) / 4
}

/// Whether `a` and `b` are the same word inflected ("move"/"moving",
/// "stop"/"stopped", "try"/"tries").
fn is_inflection(a: &str, b: &str) -> bool {
    let shared: usize = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).map(|(x, _)| x.len_utf8()).sum();
    if shared < 2 {
        return false;
    }
    let ending = |w: &str, other: &str| {
        let rest = &w[shared..];
        // "stop|ped", "big|ger": the ending after a doubled consonant.
        let undoubled = rest.strip_prefix(|c| w[..shared].ends_with(c)).unwrap_or(rest);
        INFLECTIONS.contains(&rest)
            || INFLECTIONS.contains(&undoubled)
            // "mak|e" vs "mak|ing" — but not "car" vs "car|e".
            || (rest == "e" && other.len() > shared)
    };
    ending(a, b) && ending(b, a)
}

/// Whether dropping `words[i]` is fine whatever the output holds: a filler or
/// a grammatical word in a position where it carries no content of its own.
fn is_excusable_alone(words: &[SpokenWord], i: usize) -> bool {
    let before = |n: usize| i.checked_sub(n).map(|k| words[k].text.as_str()).unwrap_or("");
    let w = words[i].text.as_str();
    let is_filler = |w: &str| FILLERS.contains(&w) || DISCOURSE_MARKERS.contains(&w) || w == "like";
    if NEGATIONS.contains(&w) {
        return false;
    }
    match w {
        // "you know" / "I mean", but not "do you know" / "what I mean".
        "know" => before(1) == "you" && !["do", "did", "if", "let", "as", "that", "will"].contains(&before(2)),
        "mean" => before(1) == "i" && before(2) != "what",
        "kind" | "sort" => words.get(i + 1).is_some_and(|n| n.text == "of"),
        // The verb ("I like it") and the comparison ("looks like it") are content.
        "like" => {
            !["i", "you", "we", "they", "would", "not", "look", "looks", "sound", "sounds", "feel", "feels"]
                .contains(&before(1))
        }
        "well" if before(1) == "as" => true,
        _ if DISCOURSE_MARKERS.contains(&w) => {
            words[i].after_pause || ["and", "but", "or"].contains(&before(1)) || is_filler(before(1))
        }
        _ => FILLERS.contains(&w) || FUNCTION_WORDS.contains(&w),
    }
}

/// Whether the dropped `words[i]` is one copy of something the speaker said
/// twice while starting over, with the other copy `kept` in the output:
///
/// - a cut-off word: "temp temporary";
/// - the same word again, with everything in between abandoned too: "paint
///   it paint the fence";
/// - a phrase already said moments before: "she asked him to sweep and she
///   asked him to mop".
///
/// "Everything in between" is what separates the second case from the bug
/// being guarded against: in "call Dana and call Bob" the words between the
/// two "call"s survive, so a missing "call" is a loss, not a restart.
///
/// Only ever excuses the repeated words: whatever else was abandoned still has
/// to be accounted for. Never excuses a negation — which of two nearby "not"s
/// went missing decides what the sentence means.
fn is_restart(words: &[SpokenWord], kept: &[bool], i: usize) -> bool {
    let w = words[i].text.as_str();
    if NEGATIONS.contains(&w) || is_number(w) {
        return false;
    }
    if words.get(i + 1).is_some_and(|next| next.text.len() > w.len() && next.text.starts_with(w)) {
        return true;
    }
    (0..words.len()).filter(|&k| kept[k] && words[k].text == w).any(|k| {
        let abandoned_between = (k.min(i) + 1..k.max(i)).all(|m| !kept[m]);
        abandoned_between || (k < i && i - k <= RESTART_PHRASE_WITHIN && repeated_phrase_len(words, kept, k, i) >= 3)
    })
}

/// How far back, in words, a repeated phrase may start.
const RESTART_PHRASE_WITHIN: usize = 10;

/// Length of the dropped run around `i` that repeats, word for word, the kept
/// run around `k`.
fn repeated_phrase_len(words: &[SpokenWord], kept: &[bool], k: usize, i: usize) -> usize {
    let same = |k: usize, i: usize| kept[k] && !kept[i] && words[k].text == words[i].text;
    let back = (1..=k).take_while(|d| same(k - d, i - d)).count();
    let ahead = (1..words.len() - i).take_while(|d| same(k + d, i + d)).count();
    back + 1 + ahead
}

/// The content words `raw` holds that `out` lost — empty for a faithful
/// cleanup.
///
/// The two texts are aligned word by word, so it is each *occurrence* that has
/// to be accounted for: dropping one "move" is caught even if the speaker says
/// "move" again later. A word missing from the output is excused when it is a
/// filler or grammatical word ([`is_excusable_alone`]), a repeat that was
/// collapsed ([`spoken_words`]), or has a counterpart among the words the output
/// put in its place: the same word moved, inflected, respelled, split or joined
/// ("super base" → "Supabase"), or a number written another way ("three
/// thirty" → "3:30"). Negations are only ever excused by another negation.
///
/// Biased toward detection, for the reason given on [`is_glossary_echo`]: a
/// false positive costs one cleanup pass (the user gets their own raw words),
/// a false negative silently costs words they said. That is why an abandoned
/// false start ("I went to I walked to the store") counts as a drop — telling
/// it from "call the plumber call the electrician" takes understanding, not
/// string matching.
///
/// Pure and platform-independent, so it is unit-testable and can be run
/// over history offline (`examples/cleanup_replay.rs --offline`).
pub fn dropped_content_words(raw: &str, out: &str) -> Vec<String> {
    let raw = spoken_words(raw);
    let out = spoken_words(out);

    // Longest common subsequence; `lcs[i][j]` covers raw[i..] and out[j..].
    let mut lcs = vec![vec![0u32; out.len() + 1]; raw.len() + 1];
    for i in (0..raw.len()).rev() {
        for j in (0..out.len()).rev() {
            lcs[i][j] = if raw[i].text == out[j].text {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }

    // Walk the alignment into gaps: the raw words missing between two aligned
    // words, and the output words standing in their place.
    let mut gaps: Vec<(Vec<usize>, Vec<usize>)> = vec![Default::default()];
    let mut kept = vec![false; raw.len()];
    let (mut i, mut j) = (0, 0);
    while i < raw.len() || j < out.len() {
        let gap = gaps.last_mut().expect("starts non-empty");
        if i < raw.len() && j < out.len() && raw[i].text == out[j].text {
            gaps.push(Default::default());
            kept[i] = true;
            (i, j) = (i + 1, j + 1);
        } else if j == out.len() || (i < raw.len() && lcs[i + 1][j] >= lcs[i][j + 1]) {
            gap.0.push(i);
            i += 1;
        } else {
            gap.1.push(j);
            j += 1;
        }
    }

    // A word that merely moved: same word, unaligned on both sides. Each
    // output word answers for one raw word.
    for g in 0..gaps.len() {
        let missing = std::mem::take(&mut gaps[g].0);
        let still_missing = missing
            .into_iter()
            .filter(|&i| !is_excusable_alone(&raw, i) && !is_restart(&raw, &kept, i))
            .filter(|&i| {
                for (_, added) in gaps.iter_mut() {
                    if let Some(k) = added.iter().position(|&j| out[j].text == raw[i].text) {
                        added.remove(k);
                        return false;
                    }
                }
                true
            })
            .collect();
        gaps[g].0 = still_missing;
    }

    let mut dropped = Vec::new();
    for (missing, mut added) in gaps {
        let mut k = 0;
        while k < missing.len() {
            let i = missing[k];
            let word = raw[i].text.as_str();
            if let Some(n) = counterpart_len(&raw, &missing[k..], &out, &mut added) {
                k += n;
                continue;
            }
            // Not consumed: "twenty five" is one "25".
            let renumbered = is_number(word) && added.iter().any(|&j| is_number(&out[j].text));
            if !renumbered {
                dropped.push(word.to_string());
            }
            k += 1;
        }
    }
    dropped
}

/// Looks among `added` (output words of the same gap) for a counterpart of the
/// raw word `missing[0]`, alone or joined with the missing words right after
/// it. Returns how many raw words the counterpart accounts for and removes it
/// from `added`.
fn counterpart_len(
    raw: &[SpokenWord],
    missing: &[usize],
    out: &[SpokenWord],
    added: &mut Vec<usize>,
) -> Option<usize> {
    let word = raw[missing[0]].text.as_str();
    if NEGATIONS.contains(&word) {
        let k = added.iter().position(|&j| NEGATIONS.contains(&out[j].text.as_str()))?;
        added.remove(k);
        return Some(1);
    }
    let same = |a: &str, b: &str| is_inflection(a, b) || is_respelling(a, b);
    if let Some(k) = added.iter().position(|&j| same(word, &out[j].text)) {
        added.remove(k);
        return Some(1);
    }
    let join = |words: &[SpokenWord], ids: &[usize]| ids.iter().map(|&i| words[i].text.as_str()).collect::<String>();
    for n in 1..=missing.len().min(MAX_JOINED_WORDS) {
        for m in 1..=added.len().min(MAX_JOINED_WORDS) {
            for k in 0..=added.len() - m {
                let (a, b) = (join(raw, &missing[..n]), join(out, &added[k..k + m]));
                if !is_respelling(&a, &b) {
                    continue;
                }
                // Every raw word must be part of the match, or a joined "go
                // database" would hide a dropped "go" behind "database".
                let d = edit_distance(&a, &b);
                let padded = n > 1
                    && (edit_distance(&join(raw, &missing[1..n]), &b) <= d
                        || edit_distance(&join(raw, &missing[..n - 1]), &b) <= d);
                if !padded {
                    added.drain(k..k + m);
                    return Some(n);
                }
            }
        }
    }
    None
}

/// Most words joined when looking for a respelling across word boundaries.
const MAX_JOINED_WORDS: usize = 4;

/// Inputs longer than this are cleaned in sentence-aligned segments.
pub const SEGMENT_ABOVE_WORDS: usize = 120;
/// A segment is closed once it reaches this many words...
const SEGMENT_MIN_WORDS: usize = 80;
/// ...and never grows past this many (an unpunctuated run-on is hard-split).
const SEGMENT_MAX_WORDS: usize = 120;
/// A final remainder shorter than this joins the previous segment.
const SEGMENT_MIN_TAIL_WORDS: usize = 30;

fn ends_sentence(word: &str) -> bool {
    word.trim_end_matches(['"', '\'', ')', ']', '”', '’'])
        .ends_with(['.', '!', '?'])
}

/// Splits a long transcript into segments of whole sentences, ~80–120 words
/// each, so every LLM call sees a span a 1.7B model reliably corrects in full
/// rather than one long input it is tempted to summarize. Input at or under
/// [`SEGMENT_ABOVE_WORDS`] comes back as one segment, unchanged. Words are
/// never added, dropped or reordered (whitespace is normalized to single
/// spaces).
pub fn split_into_segments(text: &str) -> Vec<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() <= SEGMENT_ABOVE_WORDS {
        return vec![text.to_string()];
    }
    // Sentences, with any over-long one hard-split into ≤MAX pieces.
    let mut pieces: Vec<&[&str]> = Vec::new();
    let mut start = 0;
    for (i, w) in words.iter().enumerate() {
        if ends_sentence(w) || i + 1 == words.len() {
            pieces.extend(words[start..=i].chunks(SEGMENT_MAX_WORDS));
            start = i + 1;
        }
    }
    let mut segments: Vec<Vec<&str>> = Vec::new();
    let mut cur: Vec<&str> = Vec::new();
    for p in pieces {
        if !cur.is_empty() && cur.len() + p.len() > SEGMENT_MAX_WORDS {
            segments.push(std::mem::take(&mut cur));
        }
        cur.extend_from_slice(p);
        if cur.len() >= SEGMENT_MIN_WORDS {
            segments.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        match segments.last_mut() {
            Some(last) if cur.len() < SEGMENT_MIN_TAIL_WORDS => last.extend(cur),
            _ => segments.push(cur),
        }
    }
    segments.into_iter().map(|s| s.join(" ")).collect()
}

/// The acceptance checks every generation passes through before it may
/// replace the speaker's words. Returns the text to use, or an empty string —
/// the shared "no usable output → fall back to raw" contract (gotcha l), so
/// every caller (desktop, daemon/MCP, `clean-test`) is covered with no
/// call-site changes.
///
/// `cancelled`: generation stopped because the deadline set the cancel flag,
/// so `out` is whatever was decoded so far — a sentence cut off mid-way.
/// Never accept it. (Before segmented cleanup the manager discarded every
/// post-deadline result anyway; now it keeps complete ones, so `clean()` must
/// never hand back a truncated one.)
pub fn accept_generation(raw: &str, out: String, mode: Mode, terms: &[String], cancelled: bool) -> String {
    if cancelled {
        eprintln!("[vzt-flow] cleanup: generation was cut short by the deadline; discarding the partial output");
        return String::new();
    }
    if is_glossary_echo(&out, terms) {
        eprintln!(
            "[vzt-flow] cleanup: model echoed the dictionary instead of correcting the \
             transcript; discarding it and pasting the raw text"
        );
        return String::new();
    }
    if output_length_out_of_bounds(raw, &out) {
        eprintln!(
            "[vzt-flow] cleanup: output has {} words for a {}-word input (outside {:.0}%–{:.0}%) — \
             the model likely dropped or invented content; discarding it and pasting the raw text",
            out.split_whitespace().count(),
            raw.split_whitespace().count(),
            LENGTH_GUARD_MIN_RATIO * 100.0,
            LENGTH_GUARD_MAX_RATIO * 100.0
        );
        return String::new();
    }
    // Clean mode only: polish is asked to restructure, so its missing words
    // are not evidence of anything.
    if mode == Mode::Clean && raw.split_whitespace().count() <= DROP_GUARD_MAX_WORDS {
        let dropped = dropped_content_words(raw, &out);
        if !dropped.is_empty() {
            // The count only: the words themselves are the user's dictation.
            eprintln!(
                "[vzt-flow] cleanup: output lost {} content word(s) the speaker said; \
                 discarding it and pasting the raw text",
                dropped.len()
            );
            return String::new();
        }
    }
    out
}

/// Cleans `raw` through `clean_one`. Short input is one call; input over
/// [`SEGMENT_ABOVE_WORDS`] is cleaned segment by segment ([`split_into_segments`]),
/// sequentially, under the caller's single deadline: once `cancel` is set the
/// remaining segments keep their raw words, and any segment whose cleanup is
/// rejected or fails keeps its raw words too. So a long dictation can lose
/// polish to the deadline, never content. Returns empty (→ raw fallback) when
/// nothing at all was cleaned.
pub fn clean_in_segments(
    raw: &str,
    mode: Mode,
    cancel: &AtomicBool,
    mut clean_one: impl FnMut(&str) -> Result<String>,
) -> String {
    let segments = split_into_segments(raw);
    if segments.len() <= 1 {
        return match clean_one(raw) {
            Ok(t) if !t.trim().is_empty() => t,
            Ok(_) => String::new(),
            Err(e) => {
                eprintln!("[vzt-flow] cleanup: generation failed ({e})");
                String::new()
            }
        };
    }
    let mut out = Vec::with_capacity(segments.len());
    let mut kept_raw = 0usize;
    for (i, seg) in segments.iter().enumerate() {
        let cleaned = if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            None
        } else {
            match clean_one(seg) {
                Ok(t) if !t.trim().is_empty() => Some(t.trim().to_string()),
                Ok(_) => None,
                Err(e) => {
                    eprintln!("[vzt-flow] cleanup: segment {}/{} failed ({e})", i + 1, segments.len());
                    None
                }
            }
        };
        out.push(cleaned.unwrap_or_else(|| {
            kept_raw += 1;
            seg.clone()
        }));
    }
    eprintln!(
        "[vzt-flow] cleanup: {} words in {} segments; {} cleaned, {} kept raw",
        raw.split_whitespace().count(),
        segments.len(),
        segments.len() - kept_raw,
        kept_raw
    );
    if kept_raw == segments.len() {
        return String::new();
    }
    // Polish restructures into paragraphs; keep segment boundaries as breaks.
    out.join(if mode == Mode::Polish { "\n\n" } else { " " })
}

/// Builds the system-message instructions for a given mode/context. Kept as
/// a free function (not tied to the llama-only impl) so it's unit-testable
/// on every platform and reusable by any future provider.
///
/// The dictionary block leads rather than trails. It used to be appended
/// last, and that placement is what made the model recite it: Qwen3-1.7B
/// under greedy decoding, handed an input with nothing much to fix, takes
/// the highest-probability continuation available and copies the most recent
/// text it saw. Putting the task instruction ("Output only the corrected
/// text") at the tail instead makes the *instruction* the thing in recency
/// position. [`is_glossary_echo`] is the backstop for when it recites the
/// list anyway.
pub fn build_system_prompt(mode: Mode, ctx: &CleanupContext) -> String {
    let instructions = match mode {
        Mode::Raw => String::new(),
        Mode::Clean => {
            "Fix transcription of dictated speech: remove filler words (um, uh, like, you know), \
             false starts and repeated words; fix grammar and punctuation. PRESERVE the speaker's \
             meaning, wording and tone — do NOT summarize, shorten, rephrase or add anything. \
             Output only the corrected text. Also strip other verbal fillers such as \"so\", \
             \"well\", \"basically\", \"actually\", \"kind of\", \"sort of\" when they are not part \
             of the sentence's meaning, and collapse any word or short phrase the speaker repeated \
             back-to-back (e.g. \"I I\", \"the the\") down to one occurrence."
                .to_string()
        }
        Mode::Polish => {
            let target = ctx
                .app_name
                .as_deref()
                .map(|a| format!("for {a}"))
                .unwrap_or_else(|| "for this context".to_string());
            format!(
                "Restructure this dictated text into clear, well-formatted, {} writing {target}. \
                 Fix grammar, punctuation, and structure. PRESERVE the speaker's meaning and intent \
                 — do NOT invent new content or add information that wasn't said. Output only the \
                 rewritten text.",
                ctx.tone
            )
        }
    };
    if ctx.dictionary_terms.is_empty() || mode == Mode::Raw {
        return instructions;
    }
    format!(
        "{GLOSSARY_LEAD_IN} {}. Never list or mention these terms unless the speaker said them.\n\n{instructions}",
        ctx.dictionary_terms.join(", ")
    )
}

/// System prompt for meeting-transcript summarization. Asks for exactly two
/// markdown sections — a short `## Summary` bullet list and a `## Action
/// items` checkbox list — so the output can be appended verbatim to the
/// transcript file. Kept as a free function (not tied to the llama-only impl)
/// so it's unit-testable on every platform, mirroring `build_system_prompt`.
pub fn build_summary_prompt() -> String {
    "You summarize a meeting transcript. The transcript lines are labelled \
     \"Them:\" (other participants) and \"Me:\" (the user). Produce EXACTLY two \
     markdown sections and nothing else:\n\n\
     ## Summary\n\
     - 3 to 6 concise bullet points capturing the key topics, decisions, and \
     outcomes.\n\n\
     ## Action items\n\
     - A markdown checkbox list (\"- [ ] ...\") of concrete follow-up tasks, \
     each with the owner if stated. If there are no action items, write \
     exactly \"- [ ] none\".\n\n\
     Base everything strictly on the transcript — do NOT invent participants, \
     decisions, or tasks that weren't said. Do NOT invent owners, dates or \
     deadlines. If an action item has no stated owner, give it no owner. \
     Them and Me are speaker labels, not named owners. Omit transcript item \
     numbers. Prioritize explicit decisions, dates and commitments, even when \
     mentioned only once; merge repeated discussion topics into one bullet. \
     Do not turn general discussion into assigned tasks. \
     Output only the two sections."
        .to_string()
}

/// Minimum number of consecutive words an output must have lifted from the
/// context before it can be judged a context echo at all. Plays the role
/// [`MIN_ECHOED_TERMS`] plays for [`is_glossary_echo`]: under this length a
/// shared run is ordinary phrasing ("tell me about a time when you"), not
/// recitation.
const MIN_ECHOED_CONTEXT_WORDS: usize = 8;

/// Fraction of the output that must be lifted from the context for it to
/// count as an echo, in tenths (7 = 70%).
const CONTEXT_ECHO_RATIO_TENTHS: usize = 7;

/// Whether a generation is just the *context* recited back rather than an
/// answer derived from it — the free-form analogue of [`is_glossary_echo`],
/// and the same failure: Qwen3-1.7B decodes greedily, so given a prompt it
/// has little to add to, the highest-probability continuation is a copy of
/// the most recent text in its context window (gotcha (l)). For the
/// interview coach that context is the user's own resume/notes, and the
/// symptom is a "tip" that is a paragraph of their CV.
///
/// True when the output's longest run of words that also appears
/// *contiguously* in `context` is at least [`MIN_ECHOED_CONTEXT_WORDS`] long
/// **and** covers at least [`CONTEXT_ECHO_RATIO_TENTHS`] of the output. A
/// contiguous run is the discriminator: a real tip reuses the context's
/// vocabulary scattered through new sentences, whereas an echo reproduces
/// its word order verbatim.
///
/// Same bias as `is_glossary_echo` — a false positive costs one tip (the
/// caller degrades to no tip), a false negative shows the user their own
/// resume and calls it advice.
pub fn is_context_echo(out: &str, context: &str) -> bool {
    let out_words = comparable_words(out);
    let ctx_words = comparable_words(context);
    if out_words.is_empty() || ctx_words.is_empty() {
        return false;
    }
    let lifted = longest_shared_run(&out_words, &ctx_words);
    lifted >= MIN_ECHOED_CONTEXT_WORDS
        && lifted * 10 >= out_words.len() * CONTEXT_ECHO_RATIO_TENTHS
}

/// Splits text into lowercased words with surrounding punctuation stripped,
/// so "resume." and "Resume" compare equal and a re-wrapped or re-punctuated
/// copy of the context still reads as a copy.
fn comparable_words(s: &str) -> Vec<String> {
    s.split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase())
        .filter(|w| !w.is_empty())
        .collect()
}

/// Length of the longest run of words present, in the same order and with no
/// gaps, in both slices. Rolling-row DP: O(a*b) time, O(b) space — a coaching
/// tip is ~90 words against a context capped in the low thousands, so this is
/// microseconds, not a hot path worth optimizing further.
fn longest_shared_run(a: &[String], b: &[String]) -> usize {
    let mut prev = vec![0usize; b.len() + 1];
    let mut cur = vec![0usize; b.len() + 1];
    let mut best = 0usize;
    for a_word in a {
        for (j, b_word) in b.iter().enumerate() {
            cur[j + 1] = if a_word == b_word { prev[j] + 1 } else { 0 };
            best = best.max(cur[j + 1]);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_character_split_across_tokens_is_kept() {
        // Every way of cutting the text into two or into single bytes, since
        // the model's vocabulary decides where a character splits.
        let text = "launch 🎉 and café";
        let bytes = text.as_bytes();
        for cut in 0..=bytes.len() {
            let mut decoder = encoding_rs::UTF_8.new_decoder();
            let mut out = String::new();
            push_piece(&mut decoder, &bytes[..cut], &mut out);
            push_piece(&mut decoder, &bytes[cut..], &mut out);
            assert_eq!(out, text, "cut at byte {cut}");
        }
        let mut decoder = encoding_rs::UTF_8.new_decoder();
        let mut out = String::new();
        for b in bytes {
            push_piece(&mut decoder, std::slice::from_ref(b), &mut out);
        }
        assert_eq!(out, text);
    }

    #[test]
    fn raw_mode_is_a_pure_passthrough() {
        let provider = PassthroughProvider;
        let ctx = CleanupContext::default();
        let cancel = AtomicBool::new(false);
        assert_eq!(
            provider.clean("um so like hello", Mode::Raw, &ctx, &cancel).unwrap(),
            "um so like hello"
        );
    }

    /// A provider that ignores its input entirely and "echoes" the
    /// dictionary terms baked into `ctx`, standing in for what a real LLM
    /// does with a dictionary-injected system prompt and an empty user
    /// turn (nothing to correct, so it completes by reciting the glossary).
    /// Used to prove callers never see that echo once `clean()` itself
    /// short-circuits on empty/whitespace input — this provider intentionally
    /// has no such guard, so a test bug in the guard would show up as this
    /// echo leaking through.
    struct GlossaryEchoProvider;
    impl CleanupProvider for GlossaryEchoProvider {
        fn clean(&self, raw: &str, _mode: Mode, ctx: &CleanupContext, _cancel: &AtomicBool) -> Result<String> {
            if raw.trim().is_empty() {
                return Ok(ctx.dictionary_terms.join(" "));
            }
            Ok(raw.to_string())
        }
    }

    #[test]
    fn glossary_echo_provider_reproduces_the_bug_when_unguarded() {
        // Sanity check on the stand-in itself: without a guard, an empty
        // user turn against a dictionary-injected prompt echoes the
        // glossary — this is the bug `flow clean-test ""` hit in
        // production before the `raw.trim().is_empty()` short-circuit was
        // added to the real `LlamaCleanupProvider::clean`.
        let provider = GlossaryEchoProvider;
        let ctx = CleanupContext {
            dictionary_terms: vec!["Supabase".into(), "Whop".into(), "VZT".into(), "Resend".into()],
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let out = provider.clean("", Mode::Clean, &ctx, &cancel).unwrap();
        assert_eq!(out, "Supabase Whop VZT Resend");
    }

    #[cfg(target_os = "macos")]
    mod llama_provider_empty_input {
        use super::*;

        /// End-to-end regression test for the empty-input glossary echo,
        /// against the real `LlamaCleanupProvider` (not a mock) — but never
        /// reaches generation, since `clean()` short-circuits before
        /// building the prompt or creating an llama.cpp context, so it's
        /// cheap: only pays the one-time model load, no token decoding.
        /// Skips (rather than failing) if the cleanup model isn't
        /// downloaded on this machine, since CI/dev boxes without it
        /// shouldn't fail the suite over a missing multi-GB download.
        fn load_or_skip() -> Option<LlamaCleanupProvider> {
            let path = match crate::models::cleanup_model_path() {
                Ok(p) if p.exists() => p,
                _ => {
                    eprintln!("skipping: cleanup model not downloaded on this machine");
                    return None;
                }
            };
            LlamaCleanupProvider::load(&path).ok()
        }

        #[test]
        fn empty_input_returns_empty_without_touching_the_glossary() {
            let Some(provider) = load_or_skip() else { return };
            let ctx = CleanupContext {
                dictionary_terms: vec!["Supabase".into(), "Whop".into(), "VZT".into(), "Resend".into()],
                ..Default::default()
            };
            let cancel = AtomicBool::new(false);
            let out = provider.clean("", Mode::Clean, &ctx, &cancel).unwrap();
            assert_eq!(out, "");
        }

        #[test]
        fn whitespace_only_input_returns_empty_without_touching_the_glossary() {
            let Some(provider) = load_or_skip() else { return };
            let ctx = CleanupContext {
                dictionary_terms: vec!["Supabase".into(), "Whop".into(), "VZT".into(), "Resend".into()],
                ..Default::default()
            };
            let cancel = AtomicBool::new(false);
            let out = provider.clean("   \n\t  ", Mode::Polish, &ctx, &cancel).unwrap();
            assert_eq!(out, "");
        }

        #[test]
        #[ignore = "loads the real model and prefills a multi-batch prompt"]
        fn generate_raw_prefills_a_prompt_larger_than_the_native_batch() {
            let Some(provider) = load_or_skip() else { return };
            let user = format!("{}\nThe final codeword is cobalt. Return only that codeword.",
                "This is background material that is not the answer. ".repeat(256));
            assert!(user.split_whitespace().count() > 2048);
            let out = provider.generate_raw("Return the final codeword from the end of the input. No explanation.",
                &user, 12, &AtomicBool::new(false)).unwrap();
            assert!(out.to_lowercase().contains("cobalt"), "tail of the prompt must survive prefill: {out:?}");
        }

        /// The free-form path against the real model. Everything else that
        /// covers `generate_raw` exercises either the default trait body or
        /// the scheduler's fake provider, so without this the *production*
        /// implementation — and specifically the explicit-budget branch that
        /// bypasses the [`MIN_NEW_TOKENS`] floor — is never actually run.
        ///
        /// `#[ignore]`d because, unlike the two tests above, this one really
        /// decodes tokens: it pays the one-time Metal pipeline JIT (seconds)
        /// on top of the model load, which is too much for every `cargo test`.
        /// Run it explicitly:
        /// `cargo test --release -p flow-core generate_raw_ -- --ignored --nocapture`
        #[test]
        #[ignore = "loads the real cleanup model and decodes tokens; run explicitly"]
        fn generate_raw_respects_an_explicit_small_token_budget() {
            let Some(provider) = load_or_skip() else { return };
            let cancel = AtomicBool::new(false);
            let started = Instant::now();
            let out = provider
                .generate_raw(
                    "Answer in one short sentence. Output only the answer.",
                    "What colour is a clear midday sky? /no_think",
                    24,
                    &cancel,
                )
                .unwrap();
            let elapsed = started.elapsed();
            eprintln!("generate_raw(24 tokens) -> {:?} in {:.2}s", out, elapsed.as_secs_f64());
            assert!(!out.trim().is_empty(), "the real model produced nothing");
            // 24 tokens at ~4 chars/token is ~96 characters. The assertion is
            // deliberately loose (a 3x margin) — the point is that the budget
            // was honoured at all, i.e. the explicit `Some(n)` branch ran and
            // did not silently get floored up to MIN_NEW_TOKENS (300 tokens,
            // ~1200 characters).
            assert!(
                out.chars().count() < 300,
                "a 24-token budget produced {} chars; the explicit budget was ignored:\n{out}",
                out.chars().count()
            );
        }

        /// A cancel already set before the call must stop the free-form path
        /// before it decodes anything — the same cooperative contract `clean`
        /// has, and what the manager's preemption path depends on.
        #[test]
        #[ignore = "loads the real cleanup model; run explicitly"]
        fn generate_raw_honours_a_preset_cancel() {
            let Some(provider) = load_or_skip() else { return };
            let cancel = AtomicBool::new(true);
            let out = provider
                .generate_raw("You are terse.", "Say something.", 300, &cancel)
                .unwrap();
            assert_eq!(out, "", "a pre-cancelled generation still produced output");
        }
    }

    /// A provider that "generates" one token per loop iteration and
    /// checks `cancel` between iterations, exactly like
    /// `LlamaCleanupProvider::generate` — exercises the cooperative-cancel
    /// contract in a unit test without needing a real model.
    struct CountingProvider;
    impl CleanupProvider for CountingProvider {
        fn clean(&self, _raw: &str, _mode: Mode, _ctx: &CleanupContext, cancel: &AtomicBool) -> Result<String> {
            let mut tokens_emitted = 0;
            for _ in 0..1_000_000 {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                tokens_emitted += 1;
                if tokens_emitted >= 5 {
                    // Simulate "someone flips cancel mid-generation" after a
                    // few tokens, the way a deadline-timer thread would.
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            Ok(format!("{tokens_emitted} tokens"))
        }
    }

    #[test]
    fn cooperative_cancel_stops_generation_promptly() {
        let provider = CountingProvider;
        let ctx = CleanupContext::default();
        let cancel = AtomicBool::new(false);
        let result = provider.clean("raw text", Mode::Clean, &ctx, &cancel).unwrap();
        // Stopped at 5 tokens, not the full 1_000_000-iteration budget —
        // proves the loop actually honors `cancel` instead of running to
        // completion regardless.
        assert_eq!(result, "5 tokens");
        assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn cancel_flag_preset_stops_before_any_work() {
        let provider = CountingProvider;
        let ctx = CleanupContext::default();
        let cancel = AtomicBool::new(true); // already cancelled before the call
        let result = provider.clean("raw text", Mode::Clean, &ctx, &cancel).unwrap();
        assert_eq!(result, "0 tokens");
    }

    #[test]
    fn strip_think_block_removes_empty_think_artifact() {
        assert_eq!(strip_think_block("<think>\n\n</think>\n\nHello there."), "Hello there.");
    }

    #[test]
    fn strip_think_block_removes_populated_think_block() {
        let text = "<think>reasoning about it here</think>\nThe final answer.";
        assert_eq!(strip_think_block(text), "The final answer.");
    }

    #[test]
    fn strip_think_block_is_noop_without_a_think_tag() {
        assert_eq!(strip_think_block("just the answer"), "just the answer");
    }

    #[test]
    fn mode_parse_defaults_to_clean() {
        assert_eq!(Mode::parse("raw"), Mode::Raw);
        assert_eq!(Mode::parse("polish"), Mode::Polish);
        assert_eq!(Mode::parse("clean"), Mode::Clean);
        assert_eq!(Mode::parse("nonsense"), Mode::Clean);
        assert_eq!(Mode::parse("CLEAN"), Mode::Clean);
    }

    #[test]
    fn clean_prompt_includes_core_instructions() {
        let ctx = CleanupContext { dictionary_terms: vec!["Supabase".into()], ..Default::default() };
        let prompt = build_system_prompt(Mode::Clean, &ctx);
        assert!(prompt.contains("remove filler words"));
        assert!(prompt.contains("do NOT summarize"));
        assert!(prompt.contains("Spell these terms exactly if the speaker says them: Supabase"));
    }

    /// The dictionary block must not be the last thing in the prompt — that
    /// placement is what the model copied when it had nothing to correct.
    /// Pins the ordering, not just the presence, so a future edit that
    /// re-appends the glossary reintroduces the bug loudly instead of
    /// silently.
    #[test]
    fn glossary_leads_the_prompt_and_the_task_instruction_trails_it() {
        let ctx = CleanupContext {
            dictionary_terms: vec!["Supabase".into(), "Whop".into()],
            ..Default::default()
        };
        for mode in [Mode::Clean, Mode::Polish] {
            let prompt = build_system_prompt(mode, &ctx);
            let glossary_at = prompt.find(GLOSSARY_LEAD_IN).expect("glossary present");
            let instruction_at = prompt.find("Output only").expect("task instruction present");
            assert!(
                glossary_at < instruction_at,
                "{:?}: glossary must precede the task instruction, got {prompt:?}",
                mode
            );
            assert!(
                !prompt.trim_end().ends_with("Whop.")
                    && !prompt.trim_end().ends_with("terms unless the speaker said them."),
                "{:?}: prompt must not end on the dictionary block, got {prompt:?}",
                mode
            );
        }
    }

    #[test]
    fn polish_prompt_mentions_tone_and_app() {
        let ctx = CleanupContext {
            app_name: Some("Mail".to_string()),
            tone: "formal".to_string(),
            dictionary_terms: vec![],
        };
        let prompt = build_system_prompt(Mode::Polish, &ctx);
        assert!(prompt.contains("formal"));
        assert!(prompt.contains("for Mail"));
        // No dictionary block at all when the dictionary is empty — neither
        // the current lead-in nor the one it replaced.
        assert!(!prompt.contains(GLOSSARY_LEAD_IN));
        assert!(!prompt.contains(LEGACY_GLOSSARY_LEAD_IN));
    }

    #[test]
    fn raw_mode_prompt_is_empty() {
        assert_eq!(build_system_prompt(Mode::Raw, &CleanupContext::default()), "");
        // Even with a dictionary loaded — raw never reaches the LLM, so it
        // must not grow a system prompt just because terms exist.
        let ctx = CleanupContext { dictionary_terms: vec!["Supabase".into()], ..Default::default() };
        assert_eq!(build_system_prompt(Mode::Raw, &ctx), "");
    }

    /// The user's real dictionary, as it stood when the bug was diagnosed —
    /// the exact input that produced the echoes in `history.jsonl`.
    fn real_dictionary() -> Vec<String> {
        [
            "Supabase", "Whop", "VZT", "Resend", "Vercel", "Tauri", "Parakeet", "TradeScriptAI",
            "FlagPlay", "NextPlay", "Anthropic", "Claude", "Stripe", "Expo", "Postgres", "Next.js",
            "TypeScript", "Whisper", "VZT Flow",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    }

    #[test]
    fn glossary_echo_with_lead_in_is_caught() {
        // Verbatim from history.jsonl, 2026-08-02 09:47 — what got pasted
        // instead of "Also, when they are removed, the students are removed…".
        let out = "These terms are spelled: Supabase, Whop, VZT, Resend, Vercel, Tauri, \
                   Parakeet, TradeScriptAI, FlagPlay, NextPlay, Anthropic, Claude, Stripe, \
                   Expo, Postgres, Next.js, TypeScript, Whisper, VZT Flow.";
        assert!(is_glossary_echo(out, &real_dictionary()));
    }

    #[test]
    fn bare_term_list_echo_is_caught() {
        // Verbatim from history.jsonl, 2026-08-01 23:17 — what got pasted
        // instead of "Merge.". No lead-in, so this one is caught purely by
        // the how-much-of-the-dictionary test.
        let out = "Supabase Whop VZT Resend Vercel Tauri Parakeet TradeScriptAI FlagPlay \
                   NextPlay Anthropic Claude Stripe Expo Postgres Next.js TypeScript Whisper \
                   VZT Flow";
        assert!(is_glossary_echo(out, &real_dictionary()));
    }

    #[test]
    fn echo_wrapped_in_the_new_prompt_wording_is_caught() {
        // If the model copies the *reordered* prompt's phrasing instead, the
        // lead-in test still fires — the reorder and the guard must not be
        // able to fail together.
        let out = format!(
            "{GLOSSARY_LEAD_IN} {}. Never list or mention these terms unless the speaker said them.",
            real_dictionary().join(", ")
        );
        assert!(is_glossary_echo(&out, &real_dictionary()));
    }

    #[test]
    fn ordinary_transcript_mentioning_a_few_terms_is_not_an_echo() {
        let dict = real_dictionary();
        // Real speech naming several dictionary terms at once must survive —
        // a false positive here would silently disable cleanup for exactly
        // the technical dictation this tool is built for.
        assert!(!is_glossary_echo("Push the Supabase migration to Vercel and check Stripe.", &dict));
        assert!(!is_glossary_echo(
            "I need Claude to wire the Whop webhook into the Next.js app on Vercel, then \
             redeploy Supabase and test Stripe billing with Expo.",
            &dict
        ));
        assert!(!is_glossary_echo("Merge.", &dict));
        assert!(!is_glossary_echo("", &dict));
    }

    #[test]
    fn empty_dictionary_can_never_produce_an_echo_verdict() {
        // `flow listen`/`flow transcribe` run with `CleanupContext::default()`
        // (no terms); nothing they generate may be discarded by this guard.
        assert!(!is_glossary_echo("Supabase Whop VZT Resend Vercel", &[]));
    }

    #[test]
    fn a_small_dictionary_does_not_trip_on_ordinary_speech() {
        // With few terms, reciting "most of the dictionary" and simply
        // talking about your stack are indistinguishable — the absolute
        // floor (MIN_ECHOED_TERMS) is what keeps this from firing.
        let small: Vec<String> = ["Supabase", "Whop", "VZT", "Resend"].iter().map(|s| s.to_string()).collect();
        assert!(!is_glossary_echo("Supabase and Whop and VZT and Resend", &small));
    }

    #[test]
    fn term_matching_respects_word_boundaries() {
        let dict = real_dictionary();
        // "Expo" inside "exposure", "Claude" inside "Claudette" etc. must not
        // count toward the echo score.
        let lower = "exposure claudette stripes".to_lowercase();
        assert!(!contains_term(&lower, "expo"));
        assert!(!contains_term(&lower, "claude"));
        assert!(!contains_term(&lower, "stripe"));
        assert!(contains_term(&"we shipped expo today".to_lowercase(), "expo"));
        // "VZT" occurs inside "VZT Flow"; both terms must be counted, which
        // needs overlapping matches to be found.
        assert!(contains_term(&"vzt flow".to_lowercase(), "vzt"));
        assert!(contains_term(&"vzt flow".to_lowercase(), "vzt flow"));
        assert!(!is_glossary_echo("We shipped VZT Flow today.", &dict));
    }

    #[test]
    fn summary_prompt_requests_both_sections_and_grounding() {
        let p = build_summary_prompt();
        assert!(p.contains("## Summary"));
        assert!(p.contains("## Action items"));
        assert!(p.contains("- [ ] none"));
        // Must instruct the model not to fabricate content.
        assert!(p.contains("do NOT invent"));
    }

    /// Gotcha (l): whatever trails the system prompt is what the model
    /// recites when it has little to say. The no-invention rule is a
    /// constraint, not the task — it must be *in* the prompt but never the
    /// last thing in it.
    #[test]
    fn summary_prompt_keeps_the_task_instruction_last() {
        let p = build_summary_prompt();
        let no_invention = "Do NOT invent owners, dates or deadlines. If an action item has no \
                            stated owner, give it no owner.";
        assert!(p.contains(no_invention), "the no-invention rule is missing:\n{p}");
        assert!(
            p.trim_end().ends_with("Output only the two sections."),
            "the task instruction must be in tail position:\n{p}"
        );
        assert!(
            !p.trim_end().ends_with(no_invention),
            "the no-invention rule displaced the task instruction from the tail"
        );
    }

    /// The default trait body is what keeps every existing implementor
    /// compiling, and it must degrade (empty = "no usable output") rather
    /// than error, because every `generate_raw` caller is best-effort.
    #[test]
    fn generate_raw_default_impl_returns_empty() {
        let cancel = AtomicBool::new(false);
        assert_eq!(PassthroughProvider.generate_raw("sys", "user", 90, &cancel).unwrap(), "");
    }

    #[test]
    fn context_echo_catches_a_verbatim_slice_of_the_context() {
        let context = "I led the migration of the billing service from Rails to Go, cutting \
                       p99 latency by 40 percent and mentoring two junior engineers.";
        let out = "I led the migration of the billing service from Rails to Go, cutting p99 \
                   latency by 40 percent";
        assert!(is_context_echo(out, context));
    }

    #[test]
    fn context_echo_ignores_a_real_answer_that_merely_reuses_the_vocabulary() {
        let context = "I led the migration of the billing service from Rails to Go, cutting \
                       p99 latency by 40 percent and mentoring two junior engineers.";
        // Same nouns, different sentence: not a recitation.
        let out = "Name the billing migration, then give the p99 number — a concrete latency \
                   figure lands better than the word 'mentoring', and they asked about impact.";
        assert!(!is_context_echo(out, context));
    }

    #[test]
    fn context_echo_needs_a_long_enough_run_and_never_panics_on_empty() {
        let context = "Tell me about a time you shipped something hard.";
        // Seven shared words: under the floor, so ordinary shared phrasing
        // rather than an echo.
        assert!(!is_context_echo("Tell me about a time you shipped", context));
        assert!(!is_context_echo("", context));
        assert!(!is_context_echo("anything at all", ""));
    }

    #[test]
    fn short_input_uses_the_min_token_floor() {
        // A one-sentence dictation (~40 chars) shouldn't get a smaller
        // output budget than the old flat 300-token default.
        assert_eq!(max_new_tokens_for(40, 200, CONTEXT_SIZE), MIN_NEW_TOKENS);
    }

    #[test]
    fn long_input_scales_the_token_budget_up() {
        // ~1500-word ramble (~8000 chars): 8000/4 * 1.3 = 2600 estimated
        // tokens, well above the 300 floor, below the 3000 ceiling, and
        // comfortably inside an 8192 context after a modest prompt.
        let budget = max_new_tokens_for(8_000, 2_500, CONTEXT_SIZE);
        assert!(budget > MIN_NEW_TOKENS, "long input should scale past the floor: got {budget}");
        assert_eq!(budget, 2600);
    }

    #[test]
    fn token_budget_is_capped_regardless_of_input_length() {
        let budget = max_new_tokens_for(1_000_000, 200, CONTEXT_SIZE);
        assert_eq!(budget, MAX_NEW_TOKENS_CEILING);
    }

    #[test]
    fn token_budget_never_exceeds_remaining_context() {
        // A near-full context (8000 of 8192 tokens already used by the
        // prompt) must clamp the output budget to what's actually left,
        // even though the input-length estimate would ask for more.
        let budget = max_new_tokens_for(8_000, 8_000, CONTEXT_SIZE);
        assert_eq!(budget, (CONTEXT_SIZE - 8_000) as i32);
        assert!(budget < MIN_NEW_TOKENS, "sanity: this is the near-overflow case prompt_fits_context should catch");
    }

    #[test]
    fn prompt_fits_context_true_for_small_prompt() {
        assert!(prompt_fits_context(500, CONTEXT_SIZE));
    }

    #[test]
    fn prompt_fits_context_false_when_no_room_for_min_output() {
        // Exactly at the boundary: context_size - MIN_NEW_TOKENS tokens of
        // prompt leaves zero room, must be rejected (not just "tight").
        let boundary = CONTEXT_SIZE - MIN_NEW_TOKENS as u32;
        assert!(!prompt_fits_context(boundary, CONTEXT_SIZE));
        assert!(prompt_fits_context(boundary - 1, CONTEXT_SIZE));
    }

    #[test]
    fn prompt_fits_context_never_panics_on_pathological_input() {
        assert!(!prompt_fits_context(u32::MAX, CONTEXT_SIZE));
        assert!(!prompt_fits_context(CONTEXT_SIZE, 0));
    }

    #[test]
    fn explicit_budget_is_clamped_by_the_ceiling() {
        // A request of 100_000 tokens should be clamped to MAX_NEW_TOKENS_CEILING,
        // not silently allowed because the context has theoretical room for it.
        assert_eq!(explicit_new_tokens(100_000, 500), MAX_NEW_TOKENS_CEILING);
        // With a nearly-full context (8000 of 8192 tokens used), the remainder
        // should be the limiting factor instead (8192 - 8000 = 192 < 3000).
        let remainder = (CONTEXT_SIZE - 8000) as i32;
        assert_eq!(explicit_new_tokens(100_000, 8000), remainder);
        assert!(explicit_new_tokens(100_000, 8000) < MAX_NEW_TOKENS_CEILING);
        // A modest explicit budget within the ceiling should pass through unchanged,
        // clamped only to the context remainder.
        assert_eq!(explicit_new_tokens(90, 500), 90);
    }

    // ---- B6: long-text cleanup cannot drop content ----

    /// Verbatim raw text from history.jsonl (2026-07-15 21:49): 51 words.
    const REAL_SUMMARIZED_RAW: &str = "Use this part of the logo just TX3 and then create the design we \
        don't need to go elaborate like this like we see how all the other cards are I want to keep it \
        simple like that and then give me three more designs that we can choose from so we can see \
        what works best for the brand";

    #[test]
    fn a_cleanup_that_summarized_a_long_dictation_is_rejected() {
        // What the model actually pasted for it (ratio 0.18).
        let out = "TX3\n\nCreate the design\n\nGive me three more designs";
        assert!(REAL_SUMMARIZED_RAW.split_whitespace().count() > LENGTH_GUARD_MIN_WORDS);
        assert!(output_length_out_of_bounds(REAL_SUMMARIZED_RAW, out));
        assert_eq!(accept_generation(REAL_SUMMARIZED_RAW, out.to_string(), Mode::Clean, &[], false), "");
    }

    fn words(n: usize, w: &str) -> String {
        vec![w; n].join(" ")
    }

    #[test]
    fn a_normal_filler_cleanup_of_a_long_dictation_is_accepted() {
        // 60 words in, 10% fillers removed.
        let raw = format!("{} um uh um uh um uh", words(54, "word"));
        let out = format!("{}.", words(54, "word"));
        assert!(!output_length_out_of_bounds(&raw, &out));
        assert_eq!(accept_generation(&raw, out.clone(), Mode::Clean, &[], false), out);
    }

    #[test]
    fn an_expanded_output_is_rejected() {
        let raw = words(50, "word");
        let out = words(71, "word"); // 142%
        assert!(output_length_out_of_bounds(&raw, &out));
        assert!(!output_length_out_of_bounds(&raw, &words(70, "word")), "140% is the inclusive edge");
    }

    #[test]
    fn short_dictations_are_never_length_guarded() {
        assert!(!output_length_out_of_bounds("um so yes please", "Yes."));
        assert!(!output_length_out_of_bounds(&words(40, "w"), "w"));
    }

    #[test]
    fn a_generation_cut_short_by_the_deadline_is_never_accepted() {
        // The cancel flag stops generation mid-sentence and returns what was
        // decoded so far. That truncated text must not pass as a cleanup.
        let raw = "Please send the report to Dana before Friday.";
        assert_eq!(accept_generation(raw, "Please send the".to_string(), Mode::Clean, &[], true), "");
    }

    // ---- dropped-content guard ----

    /// The reported bug, end to end through the acceptance checks: the model
    /// removed "uh" and took the verb next to it along.
    #[test]
    fn a_cleanup_that_dropped_the_verb_of_a_short_dictation_is_rejected() {
        let raw = "um so I think we should uh move the the meeting to friday";
        let out = "I I think we should the the meeting to friday";
        assert_eq!(dropped_content_words(raw, out), ["move"]);
        assert_eq!(accept_generation(raw, out.to_string(), Mode::Clean, &[], false), "");
        // The same sentence cleaned properly is untouched.
        let good = "I think we should move the meeting to Friday.";
        assert_eq!(accept_generation(raw, good.to_string(), Mode::Clean, &[], false), good);
    }

    #[test]
    fn a_faithful_cleanup_loses_no_content_words() {
        for (why, raw, out) in [
            ("filler-only input", "um, so, yes", "Yes"),
            ("fillers", "um so basically we ship it on monday uh okay", "We ship it on Monday, okay?"),
            ("filler phrases", "it's you know kind of slow I mean the build", "It's slow, the build."),
            ("discourse markers", "Well, okay, the build is, like, broken, right?", "The build is broken."),
            ("additive adverbs", "Also, just water the tomatoes as well", "Water the tomatoes."),
            ("collapsed word", "send the the report to to dana", "Send the report to Dana."),
            ("collapsed content word", "send send the report", "Send the report."),
            ("collapsed phrase", "I think we I think we need tests", "I think we need tests."),
            ("cut-off word", "a temp temporary fix", "A temporary fix."),
            ("restarted word", "paint it paint the fence", "Paint the fence."),
            (
                "restarted phrase",
                "she asked him to sweep the porch and she asked him to mop it",
                "She asked him to sweep the porch and mop it.",
            ),
            ("case and punctuation", "ship it on friday please", "Ship it on Friday, please!"),
            ("time", "meet me at three thirty", "Meet me at 3:30."),
            ("compound number", "order twenty five chairs", "Order 25 chairs."),
            ("spelled out number", "order 2 chairs", "Order two chairs."),
            ("symbols", "take ten percent off fifty dollars", "Take 10% off $50."),
            ("contracted", "we do not ship on friday", "We don't ship on Friday."),
            ("expanded", "I can't open it, it won't load", "I cannot open it, it will not load."),
            ("curly apostrophe", "don't open it", "Don’t open it."),
            ("spoken contraction", "I'm gonna call dana cuz she wanna help", "I am going to call Dana because she wants to help."),
            ("inflection", "he move the box and stop, then carry it", "He moved the box and stopped, then carries it."),
            ("dropped e", "keep make the videos", "Keep making the videos."),
            ("dictionary respelling", "push it to super base tonight", "Push it to Supabase tonight."),
            ("single-word respelling", "deploy it to versel", "Deploy it to Vercel."),
            ("joined", "back up the data base", "Back up the database."),
            ("split", "send a followup email", "Send a follow-up e-mail."),
            ("moved", "tomorrow we ship", "We ship tomorrow."),
            ("moved negation", "I do not think it works", "I think it does not work."),
        ] {
            assert_eq!(dropped_content_words(raw, out), [""; 0], "{why}: {raw:?} -> {out:?}");
        }
    }

    #[test]
    fn lost_content_is_named() {
        for (why, raw, out, lost) in [
            ("verb", "please email the invoice to dana", "Please the invoice to Dana.", &["email"][..]),
            ("noun", "please email the invoice to dana", "Please email to Dana.", &["invoice"]),
            ("adjective", "paint the green fence", "Paint the fence.", &["green"]),
            ("number", "order three chairs", "Order chairs.", &["three"]),
            ("condition", "ship it if the tests pass", "Ship it, the tests pass.", &["if"]),
            ("order", "test it before the launch", "Test it, the launch.", &["before"]),
            ("whole sentence", "Water the tomatoes. Lock the gate.", "Water the tomatoes.", &["lock", "gate"]),
            ("substitution", "we meet on tuesday", "We meet on Thursday.", &["tuesday"]),
            ("one occurrence of two", "call dana and call bob", "Dana and call Bob.", &["call"]),
            (
                "far occurrence of two",
                "move the meeting to friday and tell dana to move the standup",
                "The meeting to Friday and tell Dana to move the standup.",
                &["move"],
            ),
            ("hidden behind a joined word", "go database shopping", "Database shopping.", &["go"]),
            ("false start with new content", "I went to I walked to the store", "I walked to the store.", &["went"]),
            // Fillers and markers in positions where they are the content.
            ("verb like", "I like the design", "I the design.", &["like"]),
            ("adverb well", "it works well", "It works.", &["well"]),
            ("direction right", "turn right at the light", "Turn at the light.", &["right"]),
            ("know", "do you know the password", "Do you the password?", &["know"]),
        ] {
            assert_eq!(dropped_content_words(raw, out), lost, "{why}: {raw:?} -> {out:?}");
            assert_eq!(accept_generation(raw, out.to_string(), Mode::Clean, &[], false), "", "{why}");
        }
    }

    #[test]
    fn a_lost_negation_is_rejected_even_though_it_is_a_function_word() {
        for (raw, out) in [
            ("do not send the invoice", "Send the invoice."),
            ("don't send the invoice", "Do send the invoice."),
            ("we can't ship today", "We can ship today."),
            ("we cannot ship today", "We can ship today."),
            ("I never said that", "I said that."),
            ("there is no budget", "There is budget."),
            // The other "not" survives, but it negates something else.
            ("do not call dana and do not call bob", "Do not call Dana and call Bob."),
        ] {
            assert!(!dropped_content_words(raw, out).is_empty(), "{raw:?} -> {out:?}");
            assert_eq!(accept_generation(raw, out.to_string(), Mode::Clean, &[], false), "");
        }
    }

    /// The bug's shape in general: whichever single content word goes missing
    /// from an otherwise perfect cleanup, the guard sees it — including when
    /// the same word appears elsewhere in the sentence.
    #[test]
    fn deleting_any_single_content_word_is_detected() {
        let mut deletions = 0;
        for raw in [
            "um so I think we should uh move the the meeting to friday",
            "please send the latest invoice to dana before the call with bob",
            "open the settings page and change the color of the button",
            "call dana about the contract and call bob about the invoice",
            "we never tested the export button on the old phone",
        ] {
            let words = spoken_words(raw);
            for i in 0..words.len() {
                if is_excusable_alone(&words, i) {
                    continue;
                }
                let out: Vec<&str> =
                    words.iter().enumerate().filter(|(k, _)| *k != i).map(|(_, w)| w.text.as_str()).collect();
                assert_eq!(dropped_content_words(raw, &out.join(" ")), [words[i].text.as_str()], "{raw:?}");
                deletions += 1;
            }
        }
        assert!(deletions >= 25, "the sentences must exercise real content words: {deletions}");
    }

    #[test]
    fn polish_mode_and_long_inputs_are_not_checked_for_dropped_content() {
        let raw = "please email the invoice to dana";
        let out = "Please the invoice to Dana.";
        assert_eq!(accept_generation(raw, out.to_string(), Mode::Polish, &[], false), out);
        // One word over the limit; one content word lost.
        let long = format!("{} email", words(DROP_GUARD_MAX_WORDS, "word"));
        let long_out = words(DROP_GUARD_MAX_WORDS, "word");
        assert_eq!(accept_generation(&long, long_out.clone(), Mode::Clean, &[], false), long_out);
    }

    #[test]
    fn dropped_content_handles_degenerate_text() {
        for (raw, out) in [("", ""), ("  \n", ""), ("", "Hello"), ("...", "?!"), ("um uh", ""), ("'' ' ’", "'")] {
            assert_eq!(dropped_content_words(raw, out), [""; 0], "{raw:?} -> {out:?}");
        }
        assert_eq!(dropped_content_words("send it", "   "), ["send"]);
        // Multi-byte text on either side of every comparison must not split a char.
        assert_eq!(dropped_content_words("un café très élégant", "Un café très élégant."), [""; 0]);
        let _ = dropped_content_words("éé éàé 会議 会 ǅ straße", "é éé 議会 会議 strasse ééà");
    }

    /// 30 sentences of 10 words.
    fn thirty_sentences() -> String {
        (1..=30)
            .map(|i| format!("Sentence number {i} has exactly ten words in it ok."))
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn long_input_splits_on_sentence_boundaries_into_80_to_120_word_segments() {
        let text = thirty_sentences();
        let segs = split_into_segments(&text);
        assert!(segs.len() >= 3, "300 words must split: {}", segs.len());
        for s in &segs {
            let n = s.split_whitespace().count();
            assert!((80..=120).contains(&n) || s == segs.last().unwrap(), "segment of {n} words");
            assert!(s.trim_end().ends_with('.'), "segment must end on a sentence: {s:?}");
        }
        let rejoined: Vec<&str> = segs.iter().flat_map(|s| s.split_whitespace()).collect();
        let original: Vec<&str> = text.split_whitespace().collect();
        assert_eq!(rejoined, original, "segmentation must not add, drop or reorder a word");
    }

    #[test]
    fn a_run_on_sentence_with_no_punctuation_is_still_bounded() {
        let text = words(300, "and");
        let segs = split_into_segments(&text);
        assert!(segs.iter().all(|s| s.split_whitespace().count() <= 120));
        assert_eq!(segs.iter().map(|s| s.split_whitespace().count()).sum::<usize>(), 300);
    }

    #[test]
    fn inputs_at_or_under_the_threshold_are_one_segment() {
        let t = words(120, "w");
        assert_eq!(split_into_segments(&t), vec![t.clone()]);
    }

    #[test]
    fn a_segment_the_model_mangles_keeps_its_raw_words_and_the_rest_are_cleaned() {
        let raw = thirty_sentences();
        let cancel = AtomicBool::new(false);
        let mut n = 0;
        let out = clean_in_segments(&raw, Mode::Clean, &cancel, |seg| {
            n += 1;
            if n == 2 {
                Ok(String::new()) // this segment's generation was rejected
            } else {
                Ok(seg.replace("ok.", "OK."))
            }
        });
        let segs = split_into_segments(&raw);
        assert!(n >= 3);
        assert!(out.contains(&segs[1]), "segment 2 must survive verbatim");
        assert!(out.contains("OK."), "the other segments must still be cleaned");
        assert_eq!(out.split_whitespace().count(), raw.split_whitespace().count());
    }

    #[test]
    fn segments_after_the_deadline_fall_back_to_raw_instead_of_being_lost() {
        let raw = thirty_sentences();
        let cancel = AtomicBool::new(false);
        let out = clean_in_segments(&raw, Mode::Clean, &cancel, |seg| {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed); // deadline hits during seg 1
            Ok(seg.replace("ok.", "OK."))
        });
        assert_eq!(out.split_whitespace().count(), raw.split_whitespace().count());
        assert!(out.ends_with("in it ok."), "later segments must be raw, not dropped: {out}");
    }
}
