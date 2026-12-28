# VZT Flow — Product Requirements Document

Status: living document, describes the app **as-built** plus near-term
roadmap. Where a claim needs a number, the number is pulled from the README
and `docs/USAGE-macOS.md`, both measured on this repo's own dev hardware (M5
MacBook Air) — re-verify before quoting elsewhere if hardware changes.

## Problem & positioning

Cloud dictation apps — [Wispr Flow](https://wisprflow.ai) chief among them —
cost **$12-15/month ($144-180/yr)** and send every recording (audio, and
sometimes screenshots of the active window for app-aware formatting) to a
third-party server for processing. For a hold-key-and-talk workflow on Apple
Silicon, none of that round-trip is actually necessary: a 0.6B-parameter ASR
model and a 1.7B cleanup LLM both run comfortably local and fast enough that
the cloud trip was never buying meaningful latency or quality headroom.

VZT Flow's position is **not** "beats cloud transcription quality" — Parakeet
TDT 0.6B v3 is very good, not the largest ASR model in existence. The
deliberate trade is: give up a little headroom at the top end in exchange for
**$0 cost, zero network dependency during use, and a privacy guarantee
verifiable by reading the source** (MIT-licensed, this repo).

**Privacy guarantee, precisely stated:** audio, transcripts, and screenshots
never leave the device during normal operation. The only network traffic VZT
Flow ever makes is a one-time download of the Parakeet/Qwen3 model files from
Hugging Face on first use of each feature.

## Users

**Primary: developers.** The two features with no analogue in any cloud
dictation product — `code` mode (spoken-form → real identifiers/punctuation)
and the MCP voice-input tool for Claude Code — only make sense for someone
writing code and prompting an agentic coding tool. Per-app profiles seed
Terminal/iTerm2/Warp to `code` mode out of the box for the same reason.

**Secondary: anyone who wants free, private, hold-key dictation** — the
`clean`/`polish`/`raw` pipeline, per-app profiles, dictionary, and snippets
are all general-purpose and not developer-specific.

## Core requirements — as shipped

Status legend: ✅ shipped and daily-driven · 🚧 shipped, actively being
extended (a concurrent workstream may be mid-merge)

| Requirement | Status | Notes |
|---|---|---|
| Push-to-talk (hold) + hands-free (tap) + cancel (Esc) | ✅ | Hold Right Option (macOS keycode 61) to record/release-to-paste; tap (<300ms, `hold_threshold_ms`) starts hands-free, auto-stops after 2.5s silence (`handsfree_silence_secs`) or a second tap; Esc discards outright. Hard caps: 600s (10min) for both hold and hands-free (`max_hold_secs`/`max_handsfree_secs`) so a stuck key can't record forever — hitting the cap transcribes what was captured. |
| On-device ASR (Parakeet TDT 0.6B v3) | ✅ | int8-quantized ONNX via `transcribe-rs`, CoreML execution provider on Apple Silicon. Measured: 0.83s wall time / **RTF 0.097x (~10x realtime)** on an 8.6s clip, M5 MacBook Air. Windows runs the same model on plain CPU ONNX (no CoreML) — expect a lower RTF, unverified on real hardware. |
| Cleanup modes (`raw`/`clean`/`polish`) with never-block deadline | ✅ | `clean`/`polish` run Qwen3-1.7B-Instruct (Q4_K_M GGUF) via embedded llama.cpp, Metal-offloaded on Apple Silicon. Deadline scales with input length: `cleanup_timeout_ms` (2500ms base) + `cleanup_timeout_per_char_ms` (6ms/char), capped at `cleanup_timeout_max_ms` (20000ms) — miss the deadline and the dictionary-corrected raw transcript pastes instead, worker thread cancelled+joined (never detached). Measured warm generation for a short sentence: ~0.3s, well inside the base deadline. |
| Code mode | ✅ | Deterministic, no-LLM transform (`crates/flow-core/src/codemode.rs`): case keywords (`camel case`/`snake case`/`pascal case`/`kebab case`), symbol words (`open paren`, `fat arrow`, `dollar sign`, ...), language-keyword boundaries, implicit call-name merge (`get user open paren close paren` → `getUser()`). Exact and instant — no model in the loop. |
| Per-app profiles | ✅ | `profiles.toml`, macOS bundle IDs (optional `*` prefix match) → mode/tone pair, resolved via `NSWorkspace` (bundle ID only — no screenshot, no window content). Seeded: Terminal/iTerm2/Warp → `code`; Mail → `clean`/`formal`; Slack → `clean`/`casual`; everything else → `[default]` (`clean`/`neutral`). |
| Personal dictionary | ✅ | `dictionary.json`, hints and names under 8 letters match exactly; longer names also match at one letter's difference. Applied before cleanup/code-mode. Seeded with the project's own stack (Supabase, Whop, Vercel, Tauri, Parakeet, ...). |
| Snippets | ✅ | `snippets.json`, trigger phrase → fixed expansion, fires only when the trigger is the *entire* cleaned transcript (or `"insert <trigger>"`). Applied after cleanup. |
| History | ✅ | `history.jsonl`; `flow history -n <N>` and the tray's "Copy last transcript." Since v0.4.0 each row records a real `rtf` (speech-model time ÷ audio length, summed over rolling chunks and the release tail, model load excluded) and an optional `latency_ms` (key release → text handed off for pasting). Rows from before v0.4.0 have `rtf: 0` and no `latency_ms`; they still parse. |
| Word-level timestamps | ✅ | Shipped v0.4.0. `flow transcribe --json <file>` returns `text`, `raw`, `duration_s`, `rtf`, `segments` and a `words` array (start/end per word); the MCP `transcribe_file` tool exposes the same with `format: "json"`. Works through the chunked path with continuous times across seams — measured on a 97.07s clip: 4 chunks, 274 words, monotonic starts, last end 96.85s, RTF 0.113, 6.72GB peak RSS. Known quirk: a numeral is joined to the preceding word in `words` (`at478`), so `words` can be shorter than the text's word count. |
| CLI + daemon socket | ✅ | `flow listen/transcribe/models/doctor/status/toggle/cancel/history` plus hidden diagnostics `paste-test`/`clean-test`/`code-test`. Daemon-first (drives the desktop app's overlay) with a fully standalone fallback (no daemon required). Transport is a Unix domain socket on macOS/Linux and a **Windows named pipe** (`\\.\pipe\vzt-flow-daemon`, shipped `11493ce`+`519004f`+`3ca31c8`) — so `flow` and the MCP server are daemon-first on Windows too. CI-unit-tested (real pipe connect + status round trip); the full desktop-app-as-daemon path was **verified on real Windows 11 hardware (2026-07-10)**. |
| MCP voice input for Claude Code | ✅ | `mcp/src/index.ts`: `listen`, `transcribe_file` (plain text, or per-word timings with `format: "json"`), `dictation_history`, `meeting_transcript` tools, backed by the daemon socket when available, standalone `flow` CLI otherwise. The headline differentiator — no other dictation product exposes an MCP tool for coding agents. |
| Meeting transcription + summary | ✅ | `flow meeting` — dual-stream capture (ScreenCaptureKit for system/participant audio + mic), both transcribed by the same local Parakeet engine, speaker-labelled Markdown transcript with an echo filter (Jaccard similarity > 0.7 on time-overlapping lines) to dedupe your own mic picking up speaker audio. On stop, local Qwen3 appends a summary + action items. `meeting_transcript` MCP tool exposes transcripts to Claude Code. macOS-only (ScreenCaptureKit is a macOS 13+ framework). |
| Meeting companion (notepad, PDF, interview coach) | ✅ | Shipped v0.4.0. The desktop app opens a notepad with the meeting, autosaves it to a `.notes.txt` sidecar and merges it into the transcript under `## My notes` on stop; the summary and notes are also written as a PDF on `~/Desktop`. Optional interview coaching shows a short local tip after each detected question (Qwen3-1.7B only, nothing leaves the machine); measured on the bench at 8/8 tips parsed, p50 1.72s, p95 2.12s against a 3s target — larger live prompts have measured slower. One resident LLM serves cleanup, summaries and coaching (`cleanup_manager`), with dictation cleanup taking priority. Known limit: a long-meeting summary can omit an early decision. See [MEETINGS.md](MEETINGS.md). |
| Meeting auto-detect | ✅ | Shipped `308b899`. Background detector (`crates/flow-core/src/meeting/detect.rs`) combines a frontmost-app rule table (Zoom/Meet/Teams, localized-dash-tolerant) with mic-live signal (CoreAudio `kAudioDevicePropertyDeviceIsRunningSomewhere`) via a debounced state machine (2 polls to start, 3 absent polls to end; mute never ends a meeting) — 100% local, titles-only, no screenshots/OCR. Tray **Meeting auto-detect ▸ Ask/Auto/Off** submenu, persisted as `meeting_auto` in `config.toml`. "Ask" prompts via a system notification; "Auto" starts `flow meeting` immediately. |
| Long-audio chunking | ✅ | Shipped `4757636`. `transcribe-rs`'s bundled Parakeet engine has **no internal audio chunking** (`supports_streaming: false`) and quadratic memory growth (see Non-functional/memory below) — recordings longer than ~35s are transparently split into ~30s silence-cut chunks (`crates/flow-core/src/chunking.rs`) and transcribed sequentially, bounding peak memory to a single chunk regardless of total length. Measured on a real ~7min (438s) clip: **~32.5s wall time, RTF 0.074, ~8.9GB peak RSS**. |
| Rolling transcription (transcribe-during-recording) | ✅ | Shipped `f3618e8`. `crates/flow-core/src/rolling.rs`. For long holds, silence-completed chunks are cut (reusing the chunker's `plan_cut` + seam-dedup) and transcribed on the shared engine **while recording continues**, so at release only the final <35s tail runs. Measured on a ~7min45s (465s) M5 clip: end-latency after release **25.15s → 0.53s** (batch vs. rolling), identical 7745-char transcript, 15 chunks transcribed during recording. Audio is streamed via an incremental resampler and dropped per-chunk so the capture buffer stays small (peak RSS remains ONNX-inference-bound, ~11GB, unchanged). A subdued live-preview line shows the raw tail during recording. Config `rolling_transcription` (default on); recordings <35s are unaffected (no chunks → single transcribe at release). Verify with hidden `flow rolling-test <file>`. |
| Accidental-press guard | ✅ | Shipped `f3618e8`. Right Option is macOS's special-character modifier (Option+e = ´ …). Holding it and pressing any other key is treated as typing, not push-to-talk: the tap (`crates/flow-core/src/hotkey.rs`) reports the keyDown-during-hold, the coordinator suppresses the hands-free toggle and **discards** any already-started recording. `ListenOnly` tap, so the typed character still reaches the app. |
| Paste verification | ✅ | Shipped `f3618e8`. `crates/flow-core/src/insert.rs`. ~150ms after the synthetic Cmd+V, the focused field's value is read via the Accessibility API (`kAXFocusedUIElement`→`kAXValue`); if readable and the transcript tail is missing, the paste is retried once, then (still missing) left on the clipboard with a "paste may have failed" overlay + notification. Unreadable value (most web/Electron/secure fields) → assume success (prior behavior). Bounded to <400ms. |
| Cross-platform builds | ✅ macOS · 🚧 Windows · 🚧 Linux | CI (`build.yml`/`release.yml`) builds macOS Apple Silicon (`aarch64-apple-darwin`, primary/tested) and Intel (`x86_64-apple-darwin`, CI-built, never run on real Intel hardware — effective OS floor is macOS 13.3, not the 12.0 `tauri.conf.json` advertises). Windows x64 (`x86_64-pc-windows-msvc`) is CI-built and experimental (verified on real Windows 11 hardware 2026-07-10); Windows Arm (`aarch64-pc-windows-msvc`) is attempted as an allowed-to-fail job. Linux x64 (`x86_64-unknown-linux-gnu`) is CI-built + tested (`.deb` + `.AppImage`), never run on real Linux hardware: X11 is full (hotkey/paste/tray/overlay), Wayland is degraded (no global hotkey across native apps, clipboard-only paste) — see [docs/USAGE-Linux.md](USAGE-Linux.md). |

## Non-functional requirements

### Latency targets (measured, M5 MacBook Air)

- **ASR**: RTF ~0.097x (~10x realtime) — 0.83s wall time for an 8.6s clip.
- **Cleanup (warm)**: ~0.3s for a short sentence; deadline formula
  (2500ms base + 6ms/char, capped 20000ms) guarantees a bounded worst case
  regardless of input length.
- **First dictation of a session**: measured on v0.3.5 (M5 MacBook Air,
  before this fix), Parakeet load takes **4.79s** (median of 3 in-process
  runs, range 4.11–6.48s) and the same cost shows up end-to-end over the
  daemon socket on a 4.2s clip as **4.22s cold vs. 0.28s warm** (a ~3.9s
  penalty). The speech model now starts loading the moment you press the
  key, in parallel with your speech, the same way the cleanup model already
  did (model load + a throwaway generation to force Metal kernel JIT) — a
  hold longer than the load is fully covered, a hold shorter than it still
  pays whatever's left uncovered at release. An opt-in
  `preload_models_at_launch` config loads the speech model at app launch
  instead (~2GB RSS while loaded) for a warm first press of the session, and
  it also fires when a Zoom/Meet/Teams call is detected in Ask mode.
  A throwaway warm-up *inference* (as opposed to just the model load) was
  evaluated and **not** added: the first-inference cost is shape-dependent —
  warming on a 4.2s clip left a 14.5s clip's first inference 42%/360ms
  slower in RTF than warming on its own length — so a fixed warm-up clip
  would not reliably pay for real dictations of varying length.

The combined-build integration check measured a 3.648s median ASR load across
three runs, but direct socket transcription was 5.177s cold / 0.315s warm,
versus 4.22s / 0.28s in the installed baseline. The socket route bypasses
recording-start warmup; these results do not establish a cold hotkey speedup.
Ten toggle/cancel trials all returned to idle, with 0.091s median toggle time.

**As released in v0.4.0 (notarized build, 2026-12-28).** Offline, on a loaded
machine: a 4.0s clip transcribed at RTF 0.13–0.14 with 2.2–2.6GB peak RSS; a
97s clip through the chunked path at RTF 0.113 with 6.7GB peak RSS; warm
`clean` cleanup of a short sentence in 0.43s. The first physical hold-to-talk
dictation on the installed build (4.0s of speech into a terminal) recorded RTF
0.166 and **1,078ms from key release to paste** in history — the first press
after a restart, so it is an upper figure, not a warm one. A warm
release-to-paste figure has not been collected yet; history now records it on
every dictation, so it can be read from there rather than measured by hand.

### Memory budget, including the quadratic-ASR lesson

Measured via `ps -o rss` on the dev machine:
- **Idle** (both models unloaded, the steady state after `idle_unload_secs`,
  300s default): **~30-40MB RSS**.
- **ASR loaded, mid-dictation**: ~2GB (engineering estimate from Parakeet's
  ~456MB on-disk footprint + ONNX Runtime session/execution-provider
  overhead).
- **Cleanup also loaded** (`clean`/`polish`): ~3.5GB (adds the ~1.1GB Qwen3
  GGUF + its 8192-token llama.cpp context allocation).

**The quadratic-ASR lesson (why long-audio chunking is a hard requirement,
not a nice-to-have):** the bundled `transcribe-rs` Parakeet engine has no
internal chunking and exhibits **faster-than-linear (measured: roughly
quadratic) memory growth** with audio length. Measured on this repo's M5:
**~15GB peak for 49s of audio, ~37GB for 93s, and an out-of-memory kill for
~146s (2m26s)**. A ~7min clip failed outright with a CoreML "dynamically
resizing for sequence length" error. This is why `max_hold_secs`/
`max_handsfree_secs` are capped at 600s, and why long-audio chunking
(shipped `4757636`, ✅ above) is what makes that cap safe: recordings longer
than ~35s are transparently split into ~30s chunks before ever reaching the
engine, bounding peak memory to a single chunk's footprint regardless of
total recording length. A real ~7min (438s) clip now measures **~32.5s wall
time, RTF 0.074, ~8.9GB peak RSS** — well within budget. The underlying
`transcribe-rs` quadratic growth is unchanged upstream; the chunker is the
fix, not a raised ceiling.

### Reliability: a dead app must not look like a dead hotkey

A menu-bar-only app has no dock icon to vanish and no window to close, so
**every way the dictation path can die presents identically to the user: you
hold the hotkey and nothing happens.** That is also what an ungranted
permission looks like, and what a stale TCC grant after a rebuild looks like.
The failure modes are indistinguishable from outside, which makes them
expensive to diagnose and easy to misattribute — v0.3.3 was reported as "the
speak button doesn't work in VS Code" and was neither the button nor VS Code.

Three distinct classes, and only one of them is catchable in-process:

- **Process abort.** A main-thread-only macOS API called from a worker thread
  (HIToolbox input-source lookups, reached via the keyboard-layout resolution
  in the paste path) aborts the process outright — SIGTRAP/SIGABRT raised by
  Apple's code, *not* a Rust panic. `catch_unwind` cannot contain it and no
  error handling will. The only defence is not making the call: the paste
  sends a raw `kVK_ANSI_V` keycode so no layout lookup happens. **Requirement:
  audit any Carbon/HIToolbox/AppKit call reachable from the coordinator
  thread.** Tauri's window ops are safe because they marshal to the event
  loop; that is a property of Tauri, not of the platform.
- **Thread death.** The release profile unwinds rather than aborts, so a Rust
  panic on the coordinator thread kills only that thread — process, tray icon
  and Settings window all survive while the hotkey silently stops forever,
  with no crash report. Arguably worse than a crash, because there is no
  artifact to diagnose from. **Requirement: the dictation loop is supervised**
  — it catches the unwind, resets the state machine to Idle, tells the user
  via the overlay, and restarts on the same channel. Mutexes recover from
  poisoning rather than propagating it, since a panic holding a lock would
  otherwise make every subsequent press panic on the same line.
- **Wrong binary.** The one no amount of in-process defence can reach: the app
  is alive, healthy and fully granted — it is simply *not the build anyone
  thinks it is*. On 2026-08-01 a "the hotkey stopped working" report resolved
  to an ad-hoc-signed **v0.3.2** dev build sitting in `/Applications`, days
  after v0.3.3 shipped the fix for the abort described above. Every in-process
  signal was green because nothing in-process was wrong. **Requirement: build
  identity is the first question in any triage, not the last** — signature
  flags, team identifier and version, checked against the release, before a
  line of code is read. A menu-bar app gives the user no version affordance,
  so this is diagnosis's blind spot by construction.

**A guard whose clearing condition it also blocks is not a guard.** The
restart is only useful because `reset_after_panic` returns `dictation_state`
to Idle — a supervisor that restarted into a latched `Recording` state would
reproduce the exact symptom it exists to prevent.

That latched state was not hypothetical, and **the panic supervisor did not
cover the route into it**. `start_recording` sets `dictation_state` to
`Recording` when it *sends* `AudioCommand::Start`, before the audio worker has
dequeued it, so the two are never synchronously in step. On 0.3.3 the worker's
outer command loop answered `Stop`/`Cancel` with a no-op — honouring them only
inside the capture loop — so once the two fell out of step the guard was set
with its clearing condition unreachable: every subsequent cancel and toggle was
swallowed, the microphone stayed live, and only a process restart recovered.
The stall was observed directly and twice, but **never reproduced on demand on
any version**, so the mechanism is a sufficient explanation rather than a
confirmed cause.

Fixed in 0.3.4 (`AudioReply::NotRecording`), and the shape generalises to two
requirements. **A recovery command must be able to run from any state,
including the state it is meant to escape** — a cancel that only works while
already cancellable is not a recovery path; the acknowledgement is therefore
unconditional, and the coordinator reconciles only when it still believes it is
`Recording` so a late ack cannot destroy an in-flight transcription. And
**where a sender assumes a transition rather than learning it from the worker
that owns the resource, assume the two will disagree and make the disagreement
recoverable** — the desynchronising interleaving here is still unidentified,
so the invariant that carries the safety is the recovery, not the absence of
the race.

Note the failure is invisible to hold-to-talk — it surfaces only through the
tray toggle, the daemon socket and MCP `listen` — so a verification pass that
exercises only the hotkey will never see it. Any automated dictation check must
assert that state returns to `idle`, rather than assuming it did.

**A second measurement trap, learned the expensive way here.** The obvious probe
— sample `dictation_state` immediately after `flow cancel` returns — does not
measure this fault. A start and cancel issued back-to-back leave state
legitimately `Recording` for well under a second while CoreAudio opens the input
device, so the probe reports a "wedge" that is only device-open latency. An
earlier pass took that at face value and published a 3-in-8 failure rate for a
fault it was not observing; a 1s delay before the cancel yields 0/8, and a
long-window probe reaches Idle within 0–1s in 6 of 6 trials. **A state machine
with asynchronous transitions can only be probed with a settle window** — an
instantaneous read of a transient state is indistinguishable from a permanent
one, and the difference is the entire bug.

**Measurement note.** This class is a *race*: the abort needs concurrent
callers, so a single background call usually survives and the bug reads as
intermittent. The first regression test written for it passed against the
broken code. Anything claiming to reproduce a fault here must be shown to
FAIL before the fix, or it is evidence of nothing — the working control uses
8 concurrent threads and aborts reliably (SIGABRT) pre-fix.

### Offline-only guarantee

No audio, transcript, or screenshot leaves the device during normal
operation. The only network calls are one-time model downloads (Parakeet
~456MB, Qwen3 ~1.1GB) from Hugging Face, explicitly triggered by
`flow models download`. This is a testable claim — the codebase is small
enough to audit end to end (see README's Contributing section).

### Permissions model (macOS)

Three System Settings grants: **Microphone** (auto-prompted on first
recording), **Accessibility** (paste simulation — without it, transcript
lands on the clipboard for manual paste), **Input Monitoring** (hold-to-talk
hotkey via `CGEventTap` — without it, the hotkey silently does nothing, tray
toggle still works). **Screen Recording** is additionally required for
meeting mode's system-audio capture, and macOS attributes that grant to the
*terminal app*, not `flow`, when run from a terminal.

**Known gotcha (unsigned builds):** every unsigned/ad-hoc-signed rebuild
mints a new code signature, and macOS silently revokes Input
Monitoring/Accessibility grants tied to the old signature — no error dialog,
the hotkey just stops working. Documented fix: remove+re-add the grant (not
just re-toggle) after every rebuild. Release builds are signed and notarized,
so their grants survive updates; only local unsigned `cargo tauri build`
rebuilds still drop them.

## Out of scope / roadmap

- **Windows real-hardware validation (DONE, 2026-07-10)** — the Windows daemon control socket
  now ships over a native named pipe (`\\.\pipe\vzt-flow-daemon`, `11493ce`+
  `519004f`+`3ca31c8`): `flow status`/`toggle`/`cancel`, the daemon-driven
  overlay for `flow listen`, and the MCP daemon path are all daemon-first on
  Windows, matching macOS. This is **CI-unit-tested** (a real pipe connect +
  status round trip), and on 2026-07-10 the full desktop-app-as-daemon path —
  along with install, model download, ASR, the Ctrl+Shift+Space hold/tap,
  hands-free auto-stop, the MCP server, and a human dictating by voice — was
  **verified on real Windows 11 hardware**. That run also found that auto-paste
  sent a `VK_PACKET` character event rather than Ctrl+V and silently did
  nothing (fixed in v0.3.2). `set_recv_timeout` on a named-pipe client stream
  fails on **real Windows as well as CI**, so the blocking-read degradation is
  the normal Windows path rather than a runner quirk (safe — callers gate on
  `is_alive` first; `3ca31c8`).
- **Linux Wayland-native hotkey + meeting capture, and real-hardware
  validation** — the Linux build (`x86_64-unknown-linux-gnu`) is CI-built and
  tested but never run on real Linux hardware. On X11 it's full-featured; on
  Wayland the global hotkey (needs the `org.freedesktop.portal.GlobalShortcuts`
  XDG portal, which `global-hotkey` v0.8 doesn't implement) and cross-app
  synthetic paste are degraded to XWayland-only / clipboard-only. Meeting mode
  is unavailable on Linux entirely — it needs a **PipeWire** system-audio
  capture backend (the macOS ScreenCaptureKit equivalent); the pure
  transcript/dedup/chunker sub-modules already compile cross-platform, only the
  capture source is missing. See [docs/USAGE-Linux.md](USAGE-Linux.md).
- **Apple `SpeechAnalyzer` as an alternate ASR engine** — an on-device Apple
  framework alternative to Parakeet, not yet integrated.
- **A `prompt` cleanup mode** — tuned for dictating instructions to a coding
  agent rather than prose for a human reader. Attempted for v0.4.0 and not
  shipped. Replayed against 150 Terminal and 150 Orca dictations from real
  history, the first wording left fillers in and shrank more outputs than
  `clean` (4 vs. 2 under 70% of input length on Terminal rows); the second
  removed fillers but shrank 9, most of them real content lost. Identifier
  preservation was no better than `clean` either (100% on Terminal for all
  three; 91.1% / 93.7% / 89.9% on Orca). The replay harness
  (`cleanup_replay --mode`) is the bar any retry has to clear.
- **Cleanup that cannot shorten a dictation** — the same replay showed `clean`
  itself cutting 2 of 150 Terminal dictations to under 70% of their length,
  and the output-length guard skips inputs of 40 words or fewer.
- **Command mode ("rewrite selection")** — voice-driven editing of existing
  text/code rather than only inserting new dictation.
- **Streaming partial insertion** — today the full transcript pastes after
  the recording stops; no incremental/partial-result insertion while still
  speaking.
- **Windows-only gaps already documented in `docs/USAGE-Windows.md`**: no
  per-app profiles (bundle-ID resolution is macOS-only, `[default]` always
  applies), no `clean`/`polish` cleanup LLM (`LlamaCleanupProvider` is
  `#[cfg(target_os = "macos")]`-gated), no Escape-to-cancel, no secure-field
  paste protection, elevated-window (UIPI) paste can silently fail.

## Success criteria

1. **Replaces Wispr Flow for the owner's daily dictation use, at $0/mo.**
   The owner has stopped paying the $12-15/mo Wispr Flow subscription and
   uses VZT Flow as the daily-driver dictation tool instead — the concrete
   bar this project was built to clear (see the original planning doc,
   `~/.claude/plans/i-want-to-create-lazy-eclipse.md`).
2. **Installable by anyone in one command.**
   `curl -fsSL https://raw.githubusercontent.com/vonzelle-vzt/vzt-flow/main/scripts/install.sh | bash`
   downloads the latest GitHub Release, installs the `.app` to
   `/Applications`, puts `flow` on PATH, and registers the MCP server if the
   `claude` CLI is present — no manual build step required for a Release
   install (source build remains available and documented for
   contributors/Windows/unreleased-commit use).

## Meeting accuracy: measured outcome

On seven frozen synthetic speech fixtures (252 reference words), all eight
pipeline options reduced word error rate from **21.43% (54 errors)** to
**17.06% (43 errors)**. The true baseline is commit `08f23f8`; the final
measurement is pinned at `774d92d`, including live-worker LineBuffer wiring.
This is an offline replay benchmark, not a measured live-call accuracy rate.

The spelling-tolerant echo filter removed one echoed sentence while keeping
“yes that works for me.” Hard-cut seam repair reduced the seam case from three
errors to two (one substitution and one deletion, with no inserted repeats).
The total improvement removes eleven inserted words. Reference-word alignment
counts were harmful=0 and helpful=0: that metric counts lost/recovered matches,
so it does not itself count removed insertions. Names and numbers remain
challenging; those fixtures did not improve.

The pipeline uses minimum voiced duration, quiet-audio normalization, low-information
filtering, token and character-based echo matching with a one-second overlap
tolerance, and overlap repair at hard chunk cuts. The other isolated switches
showed no WER gain on this small corpus. Exact suffix/prefix dedup alone could
not repair a boundary heard as “the” in one chunk and “that” in the next;
seam repair holds the hard-cut line until its successor can resolve the boundary.
The reproducible fixtures and per-change harness live in
`scripts/make-accuracy-corpus.sh` and `crates/flow-core/examples/meeting_replay.rs`.
