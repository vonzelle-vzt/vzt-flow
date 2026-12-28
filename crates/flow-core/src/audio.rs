//! Microphone capture + resampling to the 16 kHz mono f32 PCM that
//! transcribe-rs engines expect.

use std::any::Any;
use std::io::{self, BufRead};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, SampleFormat, StreamConfig, SupportedStreamConfig, SupportedStreamConfigRange};

use crate::rolling::IncrementalResampler;

pub const TARGET_SAMPLE_RATE: u32 = 16_000;

/// Rolling mode: emit a `RollingSamples` batch once this many settled 16 kHz
/// samples (~0.25s) have accumulated, so the coordinator gets a steady trickle
/// without a message per mic callback.
const ROLLING_EMIT_MIN_SAMPLES: usize = TARGET_SAMPLE_RATE as usize / 4;

/// **Test-only.** When set to an audio file path, every recording the audio
/// worker starts streams that file (at real-time pace, then silence) instead
/// of opening the microphone. Everything downstream — rolling cuts, the model
/// manager, cleanup, paste — runs exactly as for a live mic.
///
/// Exists because the end-to-end long-dictation check cannot rely on a
/// speaker-to-mic loop: the dev Mac's default input is a Bluetooth headset and
/// its default output a virtual device, and re-routing a user's audio to run a
/// test is not acceptable. Never set in production; unset costs one
/// `var_os` per recording.
pub const TEST_INPUT_WAV_ENV: &str = "VZT_FLOW_TEST_INPUT_WAV";

/// Block size the test input feeder sends at, matching a typical CoreAudio
/// input callback (20ms at 16 kHz).
const TEST_FEED_BLOCK: usize = TARGET_SAMPLE_RATE as usize / 50;

/// Streams `samples` (16 kHz mono) into `data_tx` on an absolute real-time
/// schedule, then silence, until the receiver is dropped at the end of the
/// recording. See [`TEST_INPUT_WAV_ENV`].
fn spawn_test_input_feeder(samples: Vec<f32>, data_tx: mpsc::Sender<MicEvent>) {
    std::thread::Builder::new()
        .name("vzt-flow-test-input".into())
        .spawn(move || {
            let started = Instant::now();
            let block_secs = TEST_FEED_BLOCK as f64 / TARGET_SAMPLE_RATE as f64;
            let silence = vec![0.0f32; TEST_FEED_BLOCK];
            let mut sent_blocks: u64 = 0;
            let mut chunks = samples.chunks(TEST_FEED_BLOCK);
            loop {
                let block = chunks.next().map(|c| c.to_vec()).unwrap_or_else(|| silence.clone());
                if data_tx.send(MicEvent::Block(Instant::now(), block)).is_err() {
                    return; // recording ended
                }
                sent_blocks += 1;
                let due = started + Duration::from_secs_f64(sent_blocks as f64 * block_secs);
                if let Some(wait) = due.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
            }
        })
        .expect("failed to spawn test input feeder thread");
}

/// Info about the default input device, used by `flow doctor`.
pub struct InputDeviceInfo {
    pub name: String,
    pub sample_rate: u32,
    pub channels: u16,
}

pub fn default_input_device_info() -> Result<InputDeviceInfo> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .context("no default input (microphone) device found")?;
    let name = device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    let config = capture_config(&device).context("failed to read default input config")?;
    Ok(InputDeviceInfo {
        name,
        sample_rate: config.sample_rate(),
        channels: config.channels(),
    })
}

/// Sample formats the capture paths convert to f32.
fn is_convertible(format: SampleFormat) -> bool {
    matches!(format, SampleFormat::F32 | SampleFormat::I16 | SampleFormat::U16)
}

/// The config to open the microphone with: cpal's default for the device,
/// unless that is in a format we don't convert.
///
/// cpal 0.18 ranks I32/I24/F64 above I16, so an ALSA device without F32 that
/// 0.15 opened as I16 now defaults to a format the capture paths reject. For
/// those, fall back to the best convertible config with the same channel
/// count. Never needed on macOS, where the default is only ever F32 or I16.
fn capture_config(device: &cpal::Device) -> Result<SupportedStreamConfig, cpal::Error> {
    let default = device.default_input_config()?;
    if is_convertible(default.sample_format()) {
        return Ok(default);
    }
    let fallback = device
        .supported_input_configs()
        .ok()
        .and_then(|ranges| best_convertible_config(ranges, default.channels()));
    Ok(fallback.unwrap_or(default))
}

fn best_convertible_config(
    ranges: impl Iterator<Item = SupportedStreamConfigRange>,
    channels: u16,
) -> Option<SupportedStreamConfig> {
    ranges
        .filter(|r| r.channels() == channels && is_convertible(r.sample_format()))
        .max_by(|a, b| a.cmp_default_heuristics(b))
        .map(|r| r.try_with_standard_sample_rate().unwrap_or_else(|| r.with_max_sample_rate()))
}

/// Whether an error from cpal's stream error callback means the capture is over.
///
/// That callback used to carry only faults, so any call meant a lost device.
/// Since 0.18 it also carries notices about a stream that keeps running, and
/// those must not cut a recording short: an overrun, a refused real-time
/// priority, or `DeviceChanged`, which means the backend has already moved the
/// stream to the new default input (PipeWire does this).
///
/// WASAPI cannot move a stream. There a change of default input arrives as
/// `StreamInvalidated`, or `DeviceNotAvailable` if no input is left, and both
/// end the capture. cpal before 0.18.2 wrongly reported it as `DeviceChanged`.
pub(crate) fn stream_error_ends_capture(err: &cpal::Error) -> bool {
    !matches!(
        err.kind(),
        ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged
    )
}

/// What an open microphone delivers. One channel carries both kinds, so audio
/// captured before a fault is always handled before the fault.
pub(crate) enum MicEvent {
    /// Interleaved samples, and when the device handed them over.
    Block(
        // Only meetings, which are macOS-only, place audio on a clock.
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))] Instant,
        Vec<f32>,
    ),
    /// The stream is dead and will deliver nothing more.
    Lost(String),
}

/// An open microphone, in the device's own rate and channel count.
pub(crate) struct MicStream {
    pub(crate) rate: u32,
    pub(crate) channels: usize,
    pub(crate) events: mpsc::Receiver<MicEvent>,
    /// Keeps the capture running; dropping it closes the device.
    pub(crate) guard: Box<dyn Any + Send>,
}

/// Opens a microphone. Injected so tests need no device, and shareable because
/// [`ReopenMic`] calls it from a thread of its own.
pub(crate) type OpenMic = Arc<dyn Fn() -> Result<MicStream> + Send + Sync>;

/// Opens the current default input device and starts capturing from it.
pub(crate) fn open_default_mic() -> Result<MicStream> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .context("no default input (microphone) device found")?;
    let config = capture_config(&device).context("failed to read default input config")?;

    let sample_format = config.sample_format();
    let stream_config: StreamConfig = config.into();
    let rate = stream_config.sample_rate;
    let channels = stream_config.channels as usize;

    let (data_tx, events) = mpsc::channel();
    let error_tx = data_tx.clone();
    let err_fn = move |err: cpal::Error| {
        if stream_error_ends_capture(&err) {
            let _ = error_tx.send(MicEvent::Lost(err.to_string()));
        } else {
            eprintln!("[vzt-flow] microphone notice: {err}");
        }
    };

    let stream = match sample_format {
        SampleFormat::F32 => device.build_input_stream(
            stream_config,
            move |data: &[f32], _| {
                let _ = data_tx.send(MicEvent::Block(Instant::now(), data.to_vec()));
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            stream_config,
            move |data: &[i16], _| {
                let _ = data_tx.send(MicEvent::Block(Instant::now(), i16_to_f32(data)));
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_input_stream(
            stream_config,
            move |data: &[u16], _| {
                let _ = data_tx.send(MicEvent::Block(Instant::now(), u16_to_f32(data)));
            },
            err_fn,
            None,
        ),
        other => anyhow::bail!("unsupported sample format: {other:?}"),
    }
    .context("failed to build input stream")?;

    stream.play().context("failed to start input stream")?;
    Ok(MicStream { rate, channels, events, guard: Box::new(stream) })
}

/// A lost microphone being reopened, on a thread of its own: an open can block
/// for seconds while the system is switching devices, and neither a Stop nor
/// the end of a meeting may wait for that.
///
/// Tries every `retry` until the default input opens, waiting before the first
/// attempt too: the default is often still changing when the old device
/// reports its loss. Dropping this abandons the attempt, and a stream that
/// still comes up afterwards is closed at once.
pub(crate) struct ReopenMic {
    opened: mpsc::Receiver<MicStream>,
    wanted: Arc<AtomicBool>,
}

impl ReopenMic {
    pub(crate) fn start(open: OpenMic, retry: Duration) -> Self {
        let (opened_tx, opened) = mpsc::channel();
        let wanted = Arc::new(AtomicBool::new(true));
        let still_wanted = Arc::clone(&wanted);
        let spawned = std::thread::Builder::new()
            .name("vzt-flow-mic-reopen".into())
            .spawn(move || loop {
                std::thread::sleep(retry);
                if !still_wanted.load(Ordering::SeqCst) {
                    return;
                }
                if let Ok(stream) = open() {
                    // Fails if abandoned meanwhile, which drops the stream.
                    let _ = opened_tx.send(stream);
                    return;
                }
            });
        if let Err(e) = spawned {
            eprintln!("[vzt-flow] can't reopen the microphone: {e}");
        }
        Self { opened, wanted }
    }

    /// Waits up to `timeout` for the reopened stream.
    pub(crate) fn poll(&self, timeout: Duration) -> Option<MicStream> {
        match self.opened.recv_timeout(timeout) {
            Ok(stream) => Some(stream),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // The thread died; keep the caller's loop paced regardless.
                std::thread::sleep(timeout);
                None
            }
        }
    }
}

impl Drop for ReopenMic {
    fn drop(&mut self) {
        self.wanted.store(false, Ordering::SeqCst);
    }
}

/// How a take rides out a lost microphone. Injected so tests don't wait.
#[derive(Clone, Copy)]
struct TakeTiming {
    /// Wait before each reopen attempt.
    retry: Duration,
    /// How long after the loss audio must be arriving again before the take
    /// ends with what it has.
    give_up: Duration,
}

const TAKE_TIMING: TakeTiming = TakeTiming {
    retry: Duration::from_millis(200),
    give_up: Duration::from_secs(2),
};

/// The microphone for one take, reopened when its stream is lost. macOS stops
/// a stream when its device disappears or merely changes sample rate, and
/// Windows when the default input changes; none of those should cut a
/// dictation short.
struct TakeMic {
    open: OpenMic,
    timing: TakeTiming,
    /// `None` while the microphone is lost and `reopening`.
    stream: Option<MicStream>,
    reopening: Option<ReopenMic>,
    /// Set from a loss until audio arrives again.
    give_up_at: Option<Instant>,
}

/// What [`TakeMic::poll`] found.
enum MicPoll {
    Block(Vec<f32>),
    /// The microphone is back; blocks from here on are in this format.
    Reopened { rate: u32, channels: usize },
    Idle,
    /// Lost, and not back in time.
    Gone,
}

impl TakeMic {
    /// Opens the microphone and an empty [`Take`] in its format.
    fn open(open: OpenMic, timing: TakeTiming, rolling: bool) -> Result<(Self, Take)> {
        let stream = open()?;
        let take = Take::new(rolling, stream.rate, stream.channels);
        let mic = Self { open, timing, stream: Some(stream), reopening: None, give_up_at: None };
        Ok((mic, take))
    }

    fn poll(&mut self, timeout: Duration) -> MicPoll {
        if let Some(stream) = self.reopening.as_ref().and_then(|r| r.poll(timeout)) {
            let format = MicPoll::Reopened { rate: stream.rate, channels: stream.channels };
            self.reopening = None;
            self.stream = Some(stream);
            return format;
        }
        // Checked only once nothing has arrived, so a late poll can't give up
        // on audio that is already waiting.
        let nothing = match self.give_up_at {
            Some(at) if Instant::now() >= at => MicPoll::Gone,
            _ => MicPoll::Idle,
        };
        let Some(stream) = &self.stream else {
            return nothing;
        };
        let error = match stream.events.recv_timeout(timeout) {
            Ok(MicEvent::Block(_, samples)) => {
                if self.give_up_at.take().is_some() {
                    eprintln!("[vzt-flow] microphone reconnected; the recording continues");
                }
                return MicPoll::Block(samples);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => return nothing,
            Ok(MicEvent::Lost(error)) => error,
            Err(mpsc::RecvTimeoutError::Disconnected) => "audio capture disconnected".to_string(),
        };
        // A reopened stream that dies before delivering is still the same loss.
        if self.give_up_at.is_none() {
            eprintln!("[vzt-flow] microphone lost mid-recording ({error}); reconnecting");
            self.give_up_at = Some(Instant::now() + self.timing.give_up);
        }
        self.stream = None;
        self.reopening = Some(ReopenMic::start(Arc::clone(&self.open), self.timing.retry));
        MicPoll::Idle
    }

    /// Releases the microphone and returns what it had already delivered.
    fn close(self) -> Vec<f32> {
        let mut rest = Vec::new();
        if let Some(MicStream { events, guard, .. }) = self.stream {
            drop(guard);
            while let Ok(event) = events.try_recv() {
                if let MicEvent::Block(_, samples) = event {
                    rest.extend(samples);
                }
            }
        }
        rest
    }
}

/// The audio of one take. A reopened microphone can have another rate and
/// channel count, so each stream is converted on its own and the results are
/// joined at 16 kHz.
struct Take {
    rate: u32,
    channels: usize,
    /// Rolling mode converts as audio arrives and never retains the input;
    /// otherwise `raw` holds the current stream's input until it ends.
    resampler: Option<IncrementalResampler>,
    raw: Vec<f32>,
    /// Mono input samples `resampler` has consumed.
    resampled: usize,
    /// Converted 16 kHz mono not yet handed on.
    ready: Vec<f32>,
    /// Length of the streams that have ended.
    ended_secs: f64,
}

impl Take {
    fn new(rolling: bool, rate: u32, channels: usize) -> Self {
        Self {
            rate,
            channels,
            resampler: rolling.then(|| IncrementalResampler::new(rate, TARGET_SAMPLE_RATE)),
            raw: Vec::new(),
            resampled: 0,
            ready: Vec::new(),
            ended_secs: 0.0,
        }
    }

    /// Adds interleaved input from the current stream.
    fn push(&mut self, block: Vec<f32>) {
        match self.resampler.as_mut() {
            Some(resampler) => {
                let mono = downmix_to_mono(&block, self.channels);
                self.resampled += mono.len();
                resampler.push(&mono);
                self.ready.extend(resampler.drain_ready());
            }
            None => self.raw.extend(block),
        }
    }

    /// Converts whatever is left of the current stream.
    fn end_stream(&mut self) {
        let mono_len = match self.resampler.as_mut() {
            Some(resampler) => {
                self.ready.extend(resampler.finish());
                std::mem::take(&mut self.resampled)
            }
            None => {
                let mono = downmix_to_mono(&std::mem::take(&mut self.raw), self.channels);
                self.ready.extend(resample_linear(&mono, self.rate, TARGET_SAMPLE_RATE));
                mono.len()
            }
        };
        self.ended_secs += mono_len as f64 / self.rate as f64;
    }

    /// Continues the take from a stream in another format.
    fn switch_to(&mut self, rate: u32, channels: usize) {
        self.end_stream();
        self.rate = rate;
        self.channels = channels;
        if let Some(resampler) = self.resampler.as_mut() {
            *resampler = IncrementalResampler::new(rate, TARGET_SAMPLE_RATE);
        }
    }

    /// The converted audio not yet handed on, and the length of the whole take.
    fn finish(mut self) -> (Vec<f32>, Duration) {
        self.end_stream();
        (self.ready, Duration::from_secs_f64(self.ended_secs))
    }
}

/// i16 capture samples as f32 in `[-1, 1]`.
pub(crate) fn i16_to_f32(data: &[i16]) -> Vec<f32> {
    data.iter().map(|&s| s as f32 / i16::MAX as f32).collect()
}

/// u16 capture samples (silence at mid-scale) as f32 in `[-1, 1]`.
pub(crate) fn u16_to_f32(data: &[u16]) -> Vec<f32> {
    data.iter()
        .map(|&s| (s as f32 - u16::MAX as f32 / 2.0) / (u16::MAX as f32 / 2.0))
        .collect()
}

pub struct AudioRecorder;

impl AudioRecorder {
    /// Record from the default input device until Enter is pressed on
    /// stdin, or `max_seconds` elapses (whichever comes first). Returns
    /// mono f32 samples resampled to 16 kHz, plus the recorded duration.
    pub fn record_until_enter(max_seconds: Option<u64>) -> Result<(Vec<f32>, Duration)> {
        let (mut mic, mut take) = TakeMic::open(Arc::new(open_default_mic), TAKE_TIMING, false)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = stop.clone();

        // Wait for Enter on stdin (spawned so we can also honor a timeout),
        // unless max_seconds is set with no interactive wait desired.
        let stdin_thread = std::thread::spawn(move || {
            let mut line = String::new();
            let _ = io::stdin().lock().read_line(&mut line);
            stop_clone.store(true, Ordering::SeqCst);
        });

        eprintln!("Recording... press Enter to stop{}.",
            max_seconds.map(|s| format!(" (auto-stops after {s}s)")).unwrap_or_default());

        let started = Instant::now();
        loop {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            if let Some(max) = max_seconds {
                if started.elapsed().as_secs() >= max {
                    break;
                }
            }
            match mic.poll(Duration::from_millis(50)) {
                MicPoll::Block(block) => take.push(block),
                MicPoll::Reopened { rate, channels } => take.switch_to(rate, channels),
                MicPoll::Idle => {}
                MicPoll::Gone => {
                    eprintln!("[vzt-flow] microphone disconnected; using what was recorded");
                    break;
                }
            }
        }
        take.push(mic.close());

        // The stdin-reading thread will only exit once Enter is pressed;
        // if we stopped due to the timeout instead, detach it rather than
        // block the caller waiting for a keypress that may never come.
        if !stop.load(Ordering::SeqCst) {
            drop(stdin_thread);
        } else {
            let _ = stdin_thread.join();
        }

        Ok(take.finish())
    }
}

/// Commands accepted by the audio worker thread spawned by
/// [`spawn_audio_worker`]. The worker owns the cpal `Stream` for the
/// lifetime of a recording (it never leaves the thread that created it) and
/// is driven entirely by this channel instead.
pub enum AudioCommand {
    /// Open the input stream and start accumulating samples. `max_secs` is a
    /// hard cap: once the recording reaches it the worker auto-stops and
    /// delivers what it captured (see [`AudioReply::Stopped`] `capped`).
    /// `handsfree_silence_secs`, when set, enables energy-based auto-stop:
    /// once at least one loud frame has been seen, this many seconds of
    /// continuous sub-threshold audio afterward auto-stops the recording
    /// (see [`AudioReply::Stopped`] `auto_stopped_silence`). `None` for
    /// hold-to-talk recordings, where releasing the key is the only stop
    /// signal.
    ///
    /// `rolling` enables during-recording transcription (Feature B): when set,
    /// the worker resamples incrementally and streams settled 16 kHz mono via
    /// [`AudioReply::RollingSamples`] as audio arrives (dropping consumed raw
    /// input so the capture buffer stays small), and the final
    /// [`AudioReply::Stopped`] carries an *empty* `samples` — the coordinator
    /// reconstructs the full audio from the streamed increments. When `false`
    /// the worker buffers everything and `Stopped` carries the whole recording,
    /// exactly as before.
    Start { max_secs: u64, handsfree_silence_secs: Option<f64>, rolling: bool },
    /// Stop the current recording and reply with the resampled 16kHz mono
    /// audio plus its real-world duration.
    Stop,
    /// Stop the current recording and discard whatever was captured.
    Cancel,
}

/// Messages the audio worker sends back to the coordinator.
pub enum AudioReply {
    Started,
    /// A recording finished. `capped` is true when it ended because it hit
    /// the max-duration cap rather than a user Stop — the coordinator uses
    /// that to reset mode flags and mark the in-flight key press consumed.
    /// `auto_stopped_silence` is true when it ended because the hands-free
    /// VAD detected trailing silence; the coordinator treats it the same as
    /// `capped` (system-initiated stop) but logs a distinct message.
    Stopped {
        samples: Vec<f32>,
        duration: Duration,
        capped: bool,
        auto_stopped_silence: bool,
    },
    Cancelled,
    /// The input device was lost mid-recording and did not come back within a
    /// couple of seconds. `samples` carries what was captured when it's long enough to be
    /// worth transcribing (>1s), otherwise it is empty and should be
    /// discarded. Either way the coordinator returns to Idle.
    Disconnected {
        samples: Vec<f32>,
        duration: Duration,
    },
    /// Roughly-15Hz input level updates (peak amplitude in `[0, 1]`) for
    /// driving the overlay's level bars while recording.
    Level(f32),
    /// Rolling mode only (Feature B): a batch of newly-settled 16 kHz mono
    /// samples, streamed during recording so the coordinator can cut and
    /// transcribe chunks before release. Concatenating every `RollingSamples`
    /// batch (in order) yields the complete recording; the terminal `Stopped`
    /// then carries an empty `samples`.
    RollingSamples { samples: Vec<f32> },
    Error(String),
    /// A `Stop`/`Cancel` arrived while no recording was in progress.
    ///
    /// This is an *acknowledgement*, not a failure: it exists so a stop or
    /// cancel can never be silently swallowed. `dictation_state` is set by the
    /// coordinator when it *sends* `Start`, before this worker has dequeued it,
    /// so the two can disagree — and once they do, a coordinator that believes
    /// it is `Recording` while the worker is idle would latch there forever,
    /// microphone live, with every later stop/cancel hitting the no-recording
    /// branch below and doing nothing. Recovery therefore cannot depend on the
    /// worker being mid-capture. See `docs/PRD.md` — "a recovery command must
    /// be able to run from any state, including the state it is meant to
    /// escape".
    ///
    /// The coordinator reconciles to Idle **only** if it still believes it is
    /// Recording; a late/stale ack must never tear down an in-flight
    /// transcription.
    NotRecording,
}

const LEVEL_UPDATE_INTERVAL: Duration = Duration::from_millis(66); // ~15 Hz

/// Minimum captured duration worth transcribing after a mid-recording device
/// fault; shorter than this we discard as noise.
const MIN_SALVAGE_SECS: f64 = 1.0;

/// Number of raw (interleaved, pre-downmix) input samples that `max_secs` of
/// audio occupies, plus a generous margin. Used as a byte/length backstop so
/// the capture buffer can never grow without bound even if the wall-clock cap
/// check is somehow starved.
pub fn max_raw_samples(max_secs: u64, sample_rate: u32, channels: usize) -> usize {
    // +5s of headroom so the time-based cap is what normally fires first.
    (max_secs.saturating_add(5) as usize)
        .saturating_mul(sample_rate.max(1) as usize)
        .saturating_mul(channels.max(1))
}

/// Spawns a dedicated OS thread that waits for [`AudioCommand`]s and drives
/// microphone capture. Runs until `cmd_rx` disconnects.
pub fn spawn_audio_worker(
    cmd_rx: mpsc::Receiver<AudioCommand>,
    reply_tx: mpsc::Sender<AudioReply>,
) -> std::thread::JoinHandle<()> {
    spawn_audio_worker_with(Arc::new(open_take_input), TAKE_TIMING, cmd_rx, reply_tx)
}

fn spawn_audio_worker_with(
    open: OpenMic,
    timing: TakeTiming,
    cmd_rx: mpsc::Receiver<AudioCommand>,
    reply_tx: mpsc::Sender<AudioReply>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("vzt-flow-audio-worker".into())
        .spawn(move || {
            while let Ok(cmd) = cmd_rx.recv() {
                match cmd {
                    AudioCommand::Start { max_secs, handsfree_silence_secs, rolling } => {
                        if let Err(e) = run_one_recording(
                            &open,
                            timing,
                            &cmd_rx,
                            &reply_tx,
                            max_secs,
                            handsfree_silence_secs,
                            rolling,
                        ) {
                            let _ = reply_tx.send(AudioReply::Error(e.to_string()));
                        }
                    }
                    // Stop/Cancel with no recording in progress. There is no
                    // capture to end, but staying silent here is what allowed
                    // `dictation_state` to latch on `Recording` with the mic
                    // live and no way out but restarting the app: the
                    // coordinator sets Recording when it *sends* `Start`, so
                    // if it and this worker ever fall out of step, every
                    // subsequent stop/cancel landed here and did nothing.
                    // Always acknowledge, so the coordinator can reconcile.
                    AudioCommand::Stop | AudioCommand::Cancel => {
                        let _ = reply_tx.send(AudioReply::NotRecording);
                    }
                }
            }
        })
        .expect("failed to spawn audio worker thread")
}

/// The input for a take: the microphone, unless [`TEST_INPUT_WAV_ENV`] is set.
fn open_take_input() -> Result<MicStream> {
    let Some(path) = std::env::var_os(TEST_INPUT_WAV_ENV).filter(|v| !v.is_empty()) else {
        return open_default_mic();
    };
    let (samples, _) = load_audio_file_as_f32(std::path::Path::new(&path))?;
    eprintln!(
        "[vzt-flow] TEST INPUT: streaming {} ({:.1}s) instead of the microphone",
        std::path::Path::new(&path).display(),
        samples.len() as f64 / TARGET_SAMPLE_RATE as f64
    );
    let (data_tx, events) = mpsc::channel();
    spawn_test_input_feeder(samples, data_tx);
    Ok(MicStream { rate: TARGET_SAMPLE_RATE, channels: 1, events, guard: Box::new(()) })
}

/// Opens the input stream, accumulates samples until a `Stop`/`Cancel`
/// command (or the sender disconnects), and replies accordingly. A microphone
/// lost on the way is reopened and the same take goes on; see [`TakeMic`].
fn run_one_recording(
    open: &OpenMic,
    timing: TakeTiming,
    cmd_rx: &mpsc::Receiver<AudioCommand>,
    reply_tx: &mpsc::Sender<AudioReply>,
    max_secs: u64,
    handsfree_silence_secs: Option<f64>,
    rolling: bool,
) -> Result<()> {
    let (mut mic, mut take) = TakeMic::open(Arc::clone(open), timing, rolling)?;
    let _ = reply_tx.send(AudioReply::Started);

    let mut last_level_sent = Instant::now();
    let mut cancelled = false;
    let mut capped = false;
    let mut auto_stopped_silence = false;
    let mut disconnected = false;

    let started = Instant::now();
    let max_elapsed = Duration::from_secs(max_secs);

    let mut silence_detector = handsfree_silence_secs.map(SilenceDetector::new);
    let mut frame_accum: Vec<f32> = Vec::new();

    'capture: loop {
        // Hard duration cap (and its buffer-length backstop): auto-stop and
        // keep what we captured so a stuck key can't record forever.
        if started.elapsed() >= max_elapsed
            || take.raw.len() >= max_raw_samples(max_secs, take.rate, take.channels)
        {
            capped = true;
            break 'capture;
        }

        // Drain whatever audio has arrived, then check for a control
        // command, with a short timeout so level updates stay responsive
        // even during silence.
        match mic.poll(Duration::from_millis(20)) {
            MicPoll::Block(block) => {
                if last_level_sent.elapsed() >= LEVEL_UPDATE_INTERVAL {
                    let peak = block.iter().fold(0.0f32, |m, s| m.max(s.abs())).min(1.0);
                    let _ = reply_tx.send(AudioReply::Level(peak));
                    last_level_sent = Instant::now();
                }
                if let Some(detector) = silence_detector.as_mut() {
                    // ~100ms of interleaved samples
                    let frame_len = (take.rate as usize / 10).max(1) * take.channels;
                    frame_accum.extend_from_slice(&block);
                    while frame_accum.len() >= frame_len {
                        let frame: Vec<f32> = frame_accum.drain(..frame_len).collect();
                        if detector.push_frame(rms(&frame)) {
                            auto_stopped_silence = true;
                        }
                    }
                }
                take.push(block);
                if rolling && take.ready.len() >= ROLLING_EMIT_MIN_SAMPLES {
                    let samples = std::mem::take(&mut take.ready);
                    let _ = reply_tx.send(AudioReply::RollingSamples { samples });
                }
                if auto_stopped_silence {
                    break 'capture;
                }
            }
            MicPoll::Reopened { rate, channels } => {
                take.switch_to(rate, channels);
                // A partial frame in the old format means nothing in the new.
                frame_accum.clear();
            }
            MicPoll::Idle => {}
            MicPoll::Gone => {
                disconnected = true;
                break 'capture;
            }
        }

        match cmd_rx.try_recv() {
            Ok(AudioCommand::Stop) => break 'capture,
            Ok(AudioCommand::Cancel) => {
                cancelled = true;
                break 'capture;
            }
            Ok(AudioCommand::Start { .. }) => {} // already recording; ignore
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => break 'capture,
        }
    }

    let rest = mic.close();
    if cancelled {
        let _ = reply_tx.send(AudioReply::Cancelled);
        return Ok(());
    }
    take.push(rest);
    let (mut samples, duration) = take.finish();

    // Rolling: the coordinator already holds the streamed audio, so terminal
    // replies carry no samples — just flush the final increment and report
    // duration/stop-reason. The full recording is the concatenation of every
    // RollingSamples batch.
    if rolling {
        let samples = std::mem::take(&mut samples);
        if !samples.is_empty() {
            let _ = reply_tx.send(AudioReply::RollingSamples { samples });
        }
    }

    if disconnected {
        // Salvage the take only if it's long enough to be worth transcribing;
        // otherwise hand back an empty buffer so the coordinator discards it.
        if duration.as_secs_f64() < MIN_SALVAGE_SECS {
            samples.clear();
        }
        let _ = reply_tx.send(AudioReply::Disconnected { samples, duration });
        return Ok(());
    }

    if auto_stopped_silence {
        eprintln!(
            "[vzt-flow] hands-free recording auto-stopped after {:.1}s of trailing silence",
            duration.as_secs_f64()
        );
    }

    let _ = reply_tx.send(AudioReply::Stopped { samples, duration, capped, auto_stopped_silence });
    Ok(())
}

/// Loads an arbitrary audio file (wav directly via `hound`; anything else
/// shelled out to the system `ffmpeg`) and returns 16kHz mono f32 PCM plus
/// its real-world duration. Shared by the CLI's `transcribe`/`clean-test`
/// commands and the daemon's `transcribe` socket command so both go through
/// identical file-loading logic.
pub fn load_audio_file_as_f32(path: &std::path::Path) -> Result<(Vec<f32>, Duration)> {
    let is_wav = path.extension().map(|e| e.eq_ignore_ascii_case("wav")).unwrap_or(false);

    let wav_path: std::path::PathBuf = if is_wav {
        path.to_path_buf()
    } else {
        let tmp = std::env::temp_dir().join(format!("flow-convert-{}.wav", std::process::id()));
        let status = std::process::Command::new("ffmpeg")
            .args(["-y", "-i"])
            .arg(path)
            .args(["-ar", "16000", "-ac", "1", "-f", "wav"])
            .arg(&tmp)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .context("failed to invoke ffmpeg (is it installed and on PATH?)")?;
        if !status.success() {
            anyhow::bail!("ffmpeg conversion failed for {}", path.display());
        }
        tmp
    };

    let mut reader = hound::WavReader::open(&wav_path)
        .with_context(|| format!("failed to open wav {}", wav_path.display()))?;
    let spec = reader.spec();
    let duration = Duration::from_secs_f64(reader.duration() as f64 / spec.sample_rate as f64);

    let raw_samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("failed to read f32 wav samples")?,
        hound::SampleFormat::Int => {
            let max = (1i64 << (spec.bits_per_sample - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|s| s.map(|v| v as f32 / max))
                .collect::<std::result::Result<Vec<_>, _>>()
                .context("failed to read int wav samples")?
        }
    };

    let mono = if spec.channels > 1 {
        raw_samples
            .chunks(spec.channels as usize)
            .map(|frame| frame.iter().sum::<f32>() / frame.len() as f32)
            .collect()
    } else {
        raw_samples
    };

    let resampled = resample_linear(&mono, spec.sample_rate, TARGET_SAMPLE_RATE);

    if !is_wav {
        let _ = std::fs::remove_file(&wav_path);
    }

    Ok((resampled, duration))
}

fn downmix_to_mono(samples: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return samples.to_vec();
    }
    samples
        .chunks(channels)
        .map(|frame| frame.iter().sum::<f32>() / frame.len() as f32)
        .collect()
}

/// Simple linear-interpolation resampler. transcribe-rs models are trained
/// on speech, not music, and linear resampling is transparent enough at
/// this ratio (typically 48kHz -> 16kHz, a clean 3:1) that it doesn't
/// measurably hurt recognition accuracy — chosen over `rubato` to avoid an
/// extra dependency/API surface for what is a straightforward decimation.
pub fn resample_linear(input: &[f32], in_rate: u32, out_rate: u32) -> Vec<f32> {
    if in_rate == out_rate || input.is_empty() {
        return input.to_vec();
    }
    let ratio = in_rate as f64 / out_rate as f64;
    let out_len = (input.len() as f64 / ratio).ceil() as usize;
    let mut output = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src_pos = i as f64 * ratio;
        let idx = src_pos.floor() as usize;
        let frac = (src_pos - idx as f64) as f32;
        let a = input.get(idx).copied().unwrap_or(0.0);
        let b = input.get(idx + 1).copied().unwrap_or(a);
        output.push(a + (b - a) * frac);
    }
    output
}

/// Root-mean-square energy of a frame of samples, used by the hands-free
/// silence detector. Independent of `downmix_to_mono`/resampling — this
/// runs on raw (possibly multi-channel, native sample rate) frames.
fn rms(frame: &[f32]) -> f32 {
    if frame.is_empty() {
        return 0.0;
    }
    let sum_sq: f32 = frame.iter().map(|s| s * s).sum();
    (sum_sq / frame.len() as f32).sqrt()
}

/// Number of ~100ms frames the initial noise-floor calibration spans.
const CALIBRATION_FRAMES: usize = 3; // ~300ms

/// How far above the calibrated noise floor a frame's RMS must be to count
/// as "loud" (speech), and the absolute floor under which we never treat a
/// frame as loud regardless of a near-zero noise floor.
const LOUD_MULTIPLIER: f32 = 4.0;
const MIN_LOUD_THRESHOLD: f32 = 0.01;

/// Energy-based voice activity detector for hands-free auto-stop: after
/// calibrating a noise floor from the first [`CALIBRATION_FRAMES`] frames,
/// it watches for at least one "loud" (speech) frame, then counts
/// consecutive quiet frames afterward. Once that trailing-silence run
/// reaches the configured duration, [`Self::push_frame`] returns `true`.
///
/// Deliberately simple (energy threshold, no spectral/ML VAD) per the
/// brief — good enough for "did the user stop talking", and avoids an ONNX
/// VAD dependency in this phase.
pub struct SilenceDetector {
    calibration_sum: f32,
    calibration_count: usize,
    noise_floor: Option<f32>,
    loud_threshold: f32,
    had_loud_frame: bool,
    quiet_frames: usize,
    stop_after_quiet_frames: usize,
}

impl SilenceDetector {
    /// `silence_secs` is the trailing-silence duration required to trigger
    /// a stop; frames are assumed to be ~100ms each (matching the caller's
    /// `frame_len_samples` = sample_rate/10 * channels).
    pub fn new(silence_secs: f64) -> Self {
        Self {
            calibration_sum: 0.0,
            calibration_count: 0,
            noise_floor: None,
            loud_threshold: MIN_LOUD_THRESHOLD,
            had_loud_frame: false,
            quiet_frames: 0,
            stop_after_quiet_frames: ((silence_secs * 10.0).round() as usize).max(1),
        }
    }

    /// Feeds one ~100ms frame's RMS energy. Returns `true` once enough
    /// trailing silence has elapsed following at least one loud frame.
    pub fn push_frame(&mut self, frame_rms: f32) -> bool {
        if self.noise_floor.is_none() {
            self.calibration_sum += frame_rms;
            self.calibration_count += 1;
            if self.calibration_count >= CALIBRATION_FRAMES {
                let floor = self.calibration_sum / self.calibration_count as f32;
                self.noise_floor = Some(floor);
                self.loud_threshold = (floor * LOUD_MULTIPLIER).max(MIN_LOUD_THRESHOLD);
            }
            return false; // never trigger mid-calibration
        }

        if frame_rms > self.loud_threshold {
            self.had_loud_frame = true;
            self.quiet_frames = 0;
            false
        } else {
            if !self.had_loud_frame {
                return false; // haven't heard speech yet; nothing to end
            }
            self.quiet_frames += 1;
            self.quiet_frames >= self.stop_after_quiet_frames
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_sample_cap_matches_duration_plus_margin() {
        // 120s hold cap at 48kHz stereo = 120*48000*2 plus a 5s margin.
        let cap = max_raw_samples(120, 48_000, 2);
        assert_eq!(cap, (120 + 5) * 48_000 * 2);

        // 300s hands-free cap at 44.1kHz mono.
        let cap = max_raw_samples(300, 44_100, 1);
        assert_eq!(cap, (300 + 5) * 44_100 * 1);
    }

    #[test]
    fn raw_sample_cap_at_new_max_hold_is_reasonable_memory() {
        // 600s (the new max_hold_secs/max_handsfree_secs default) at 48kHz
        // stereo f32 -- the worst-case native mic format, and this is a
        // backstop only (the wall-clock check normally fires first). Should
        // land well under a few hundred MB, not gigabytes.
        let cap = max_raw_samples(600, 48_000, 2);
        let bytes = cap * std::mem::size_of::<f32>();
        assert!(bytes < 300 * 1024 * 1024, "raw capture backstop grew unexpectedly large: {bytes} bytes");
        // Sanity: still comfortably larger than the old 120s cap's backstop.
        let old_cap_bytes = max_raw_samples(120, 48_000, 2) * std::mem::size_of::<f32>();
        assert!(bytes > old_cap_bytes);
    }

    #[test]
    fn raw_sample_cap_is_saturating_and_nonzero() {
        // Degenerate inputs must not panic or produce a zero budget that
        // would instantly cap every recording.
        assert!(max_raw_samples(0, 0, 0) > 0);
        assert_eq!(max_raw_samples(u64::MAX, u32::MAX, usize::MAX), usize::MAX);
    }

    #[test]
    fn min_salvage_threshold_is_one_second() {
        // Guards the >1s salvage decision used on device disconnect.
        assert!(0.5 < MIN_SALVAGE_SECS);
        assert!(1.5 >= MIN_SALVAGE_SECS);
    }

    #[test]
    fn rms_of_silence_is_zero() {
        assert_eq!(rms(&[0.0; 100]), 0.0);
    }

    #[test]
    fn rms_of_constant_amplitude_equals_that_amplitude() {
        let frame = vec![0.5f32; 100];
        assert!((rms(&frame) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn silence_detector_never_fires_during_calibration() {
        let mut d = SilenceDetector::new(2.5);
        // Even loud frames during the first CALIBRATION_FRAMES must not
        // trigger a stop — they're establishing the noise floor, not
        // counted as "heard speech yet".
        assert!(!d.push_frame(0.9));
        assert!(!d.push_frame(0.9));
        assert!(!d.push_frame(0.9));
    }

    #[test]
    fn silence_detector_requires_a_loud_frame_before_it_can_fire() {
        let mut d = SilenceDetector::new(0.3); // 3 quiet frames to trigger
        // Calibrate on near-silence.
        for _ in 0..CALIBRATION_FRAMES {
            d.push_frame(0.001);
        }
        // Continuing quiet frames with no loud frame ever seen must never
        // trigger — there's no speech to end yet.
        for _ in 0..20 {
            assert!(!d.push_frame(0.001));
        }
    }

    #[test]
    fn silence_detector_fires_after_configured_trailing_silence() {
        let mut d = SilenceDetector::new(0.3); // 3 quiet (100ms) frames
        for _ in 0..CALIBRATION_FRAMES {
            d.push_frame(0.001); // calibrate on near-silence
        }
        assert!(!d.push_frame(0.5)); // loud (speech) frame
        assert!(!d.push_frame(0.001)); // quiet frame 1
        assert!(!d.push_frame(0.001)); // quiet frame 2
        assert!(d.push_frame(0.001)); // quiet frame 3 -> trailing silence complete
    }

    #[test]
    fn silence_detector_resets_the_quiet_run_on_renewed_speech() {
        let mut d = SilenceDetector::new(0.3);
        for _ in 0..CALIBRATION_FRAMES {
            d.push_frame(0.001);
        }
        assert!(!d.push_frame(0.5));
        assert!(!d.push_frame(0.001));
        assert!(!d.push_frame(0.001));
        // Speech resumes right before the silence run would have fired —
        // the quiet counter must reset instead of firing on the next frame.
        assert!(!d.push_frame(0.5));
        assert!(!d.push_frame(0.001));
        assert!(!d.push_frame(0.001));
        assert!(d.push_frame(0.001)); // now 3 quiet frames since the last loud one
    }

    // BEGIN capture-format pins
    // Literal expected values, not a re-derivation: these are what cpal 0.15
    // capture produced, and a silent change here garbles every dictation.
    #[test]
    fn i16_capture_scaling_is_pinned() {
        assert_eq!(
            i16_to_f32(&[0, 1, -1, 16_384, i16::MAX, -i16::MAX, i16::MIN]),
            [0.0, 3.051_851e-5, -3.051_851e-5, 0.500_015_26, 1.0, -1.0, -1.000_030_5]
        );
    }

    #[test]
    fn u16_capture_scaling_is_pinned() {
        assert_eq!(
            u16_to_f32(&[0, 16_384, 32_767, 32_768, 49_152, u16::MAX]),
            [-1.0, -0.499_992_37, -1.525_902_2e-5, 1.525_902_2e-5, 0.500_022_9, 1.0]
        );
    }

    #[test]
    fn downmix_averages_interleaved_frames() {
        assert_eq!(downmix_to_mono(&[0.25, -0.5, 1.0], 1), [0.25, -0.5, 1.0]);
        assert_eq!(downmix_to_mono(&[1.0, 0.0, -0.5, -0.25], 2), [0.5, -0.375]);
        assert_eq!(downmix_to_mono(&[0.75, 0.0, 0.0, 0.0, 0.5, 1.0], 3), [0.25, 0.5]);
    }

    /// The same 440 Hz stereo tone delivered as f32, i16 and u16 must reach
    /// the engine as the same 16 kHz mono audio.
    #[test]
    fn every_capture_format_yields_the_same_16k_mono() {
        let tone: Vec<f32> = (0..4_800)
            .flat_map(|i| {
                let s = 0.5 * (std::f32::consts::TAU * 440.0 * i as f32 / 48_000.0).sin();
                [s, s * 0.5] // left louder than right, so a lost channel shows
            })
            .collect();
        let as_i16: Vec<i16> = tone.iter().map(|s| (s * 32_767.0).round() as i16).collect();
        let as_u16: Vec<u16> = tone.iter().map(|s| (s * 32_767.5 + 32_767.5).round() as u16).collect();
        let to_engine = |raw: &[f32]| resample_linear(&downmix_to_mono(raw, 2), 48_000, TARGET_SAMPLE_RATE);

        let want = to_engine(&tone);
        assert_eq!(want.len(), 1_600); // 0.1s
        let peak = want.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!((peak - 0.375).abs() < 1e-3, "mean of 0.5 and 0.25, got {peak}");
        for got in [to_engine(&i16_to_f32(&as_i16)), to_engine(&u16_to_f32(&as_u16))] {
            assert_eq!(got.len(), want.len());
            for (g, w) in got.iter().zip(&want) {
                assert!((g - w).abs() < 5e-5, "{g} vs {w}");
            }
        }
    }
    // END capture-format pins

    #[test]
    fn only_real_faults_end_a_capture() {
        let ends = |kind: ErrorKind| stream_error_ends_capture(&kind.into());
        for kind in [
            ErrorKind::DeviceNotAvailable,
            // A new sample rate on macOS, a new default input on Windows.
            ErrorKind::StreamInvalidated,
            ErrorKind::PermissionDenied,
            ErrorKind::BackendError,
            ErrorKind::Other,
        ] {
            assert!(ends(kind), "{kind:?} must end the capture");
        }
        for kind in [ErrorKind::Xrun, ErrorKind::RealtimeDenied, ErrorKind::DeviceChanged] {
            assert!(!ends(kind), "the stream is still running after {kind:?}");
        }
    }

    #[test]
    fn capture_falls_back_to_a_format_we_convert() {
        let range = |channels, min, max, format| {
            SupportedStreamConfigRange::new(channels, min, max, cpal::SupportedBufferSize::Unknown, format)
        };
        // A raw ALSA device with no F32: cpal 0.18 would default to I32.
        let hw = [
            range(2, 8_000, 192_000, SampleFormat::U16),
            range(2, 8_000, 192_000, SampleFormat::I16),
            range(2, 8_000, 192_000, SampleFormat::I32),
            range(1, 8_000, 192_000, SampleFormat::F32),
        ];
        let got = best_convertible_config(hw.into_iter(), 2).expect("I16 is available");
        assert_eq!(
            (got.sample_format(), got.channels(), got.sample_rate()),
            (SampleFormat::I16, 2, 48_000)
        );

        // No standard rate in range: the device's maximum, never a rate it lacks.
        let slow = [range(1, 8_000, 16_000, SampleFormat::I16)];
        let got = best_convertible_config(slow.into_iter(), 1).expect("I16 is available");
        assert_eq!(got.sample_rate(), 16_000);

        let i32_only = [range(2, 8_000, 192_000, SampleFormat::I32)];
        assert!(best_convertible_config(i32_only.into_iter(), 2).is_none());
    }

    /// What the fake microphone does on one open. Audio is given as interleaved
    /// samples and delivered in 100ms blocks.
    enum Open {
        /// Delivers the audio and stays open.
        Plays(u32, usize, Vec<f32>),
        /// Delivers the audio, then reports the device lost.
        Loses(u32, usize, Vec<f32>),
        Hangs,
        Fails,
        /// Sits in the open call until the sender is dropped, then succeeds.
        Blocks(mpsc::Receiver<()>),
    }

    /// The audio worker on a scripted microphone; opens past the script fail.
    struct FakeWorker {
        cmd: mpsc::Sender<AudioCommand>,
        replies: mpsc::Receiver<AudioReply>,
        /// One message per open call, sent on entry.
        opening: mpsc::Receiver<()>,
        /// Cloned into every open stream.
        device: Arc<()>,
        /// Audio received so far, streamed and final.
        audio: Vec<f32>,
    }

    impl FakeWorker {
        fn start(rolling: bool, timing: TakeTiming, script: Vec<Open>) -> Self {
            let (cmd, cmd_rx) = mpsc::channel();
            let (reply_tx, replies) = mpsc::channel();
            let (opening_tx, opening) = mpsc::channel();
            let device = Arc::new(());
            let script = std::sync::Mutex::new((script.into_iter(), opening_tx));
            let weak = Arc::downgrade(&device);
            let open: OpenMic = Arc::new(move || {
                let device = weak.upgrade();
                let step = {
                    let mut script = script.lock().unwrap();
                    let _ = script.1.send(());
                    script.0.next().unwrap_or(Open::Fails)
                };
                let (tx, events) = mpsc::channel();
                let (rate, channels, audio, lost) = match step {
                    Open::Plays(rate, channels, audio) => (rate, channels, audio, false),
                    Open::Loses(rate, channels, audio) => (rate, channels, audio, true),
                    Open::Hangs => (48_000, 1, Vec::new(), false),
                    Open::Fails => anyhow::bail!("no device"),
                    Open::Blocks(until) => {
                        let _ = until.recv();
                        (48_000, 1, Vec::new(), false)
                    }
                };
                for block in audio.chunks(rate as usize / 10 * channels) {
                    tx.send(MicEvent::Block(Instant::now(), block.to_vec())).unwrap();
                }
                if lost {
                    tx.send(MicEvent::Lost("Device sample rate changed".into())).unwrap();
                }
                Ok(MicStream { rate, channels, events, guard: Box::new((device, tx)) })
            });
            spawn_audio_worker_with(open, timing, cmd_rx, reply_tx);
            cmd.send(AudioCommand::Start { max_secs: 60, handsfree_silence_secs: None, rolling })
                .unwrap();
            Self { cmd, replies, opening, device, audio: Vec::new() }
        }

        /// The next reply that isn't streamed audio, which is collected.
        fn reply(&mut self) -> AudioReply {
            loop {
                match self.replies.recv_timeout(Duration::from_secs(10)).expect("no reply") {
                    AudioReply::RollingSamples { samples } => self.audio.extend(samples),
                    other => return other,
                }
            }
        }

        /// How the take ended, and its length.
        fn end(&mut self) -> (&'static str, Duration) {
            loop {
                return match self.reply() {
                    AudioReply::Started | AudioReply::Level(_) => continue,
                    AudioReply::Stopped { samples, duration, capped: false, .. } => {
                        self.audio.extend(samples);
                        ("stopped", duration)
                    }
                    AudioReply::Disconnected { samples, duration } => {
                        self.audio.extend(samples);
                        ("disconnected", duration)
                    }
                    AudioReply::Cancelled => ("cancelled", Duration::ZERO),
                    _ => ("unexpected", Duration::ZERO),
                };
            }
        }

        fn open_streams(&self) -> usize {
            Arc::strong_count(&self.device) - 1
        }
    }

    #[test]
    fn a_lost_mic_is_reopened_within_the_same_take() {
        for rolling in [false, true] {
            let timing = TakeTiming {
                // Over LEVEL_UPDATE_INTERVAL, so the reopened stream's first
                // block is sure to send a Level this test can wait for.
                retry: Duration::from_millis(70),
                give_up: Duration::from_secs(10),
            };
            let mut worker = FakeWorker::start(rolling, timing, vec![
                Open::Loses(48_000, 1, vec![0.25; 48_000]),
                Open::Fails,
                Open::Plays(16_000, 2, [0.6, 0.4].repeat(16_000)),
            ]);
            while !matches!(worker.reply(), AudioReply::Level(peak) if peak > 0.5) {}
            worker.cmd.send(AudioCommand::Stop).unwrap();

            assert_eq!(worker.end(), ("stopped", Duration::from_secs(2)), "rolling: {rolling}");
            assert_eq!(worker.open_streams(), 0);
            // One second at 16 kHz from each microphone, in order.
            assert_eq!(worker.audio.len(), 32_000, "rolling: {rolling}");
            let (before, after) = worker.audio.split_at(16_000);
            assert!(before.iter().all(|s| (s - 0.25).abs() < 1e-4));
            assert!(after.iter().all(|s| (s - 0.5).abs() < 1e-4));
        }
    }

    #[test]
    fn a_mic_that_does_not_come_back_ends_the_take_with_what_it_has() {
        let timing =
            TakeTiming { retry: Duration::from_millis(1), give_up: Duration::from_millis(40) };
        for rolling in [false, true] {
            // Never opens again, or opens but delivers nothing.
            for next in [Open::Fails, Open::Hangs] {
                let first = Open::Loses(48_000, 1, vec![0.25; 72_000]);
                let mut worker = FakeWorker::start(rolling, timing, vec![first, next]);
                assert_eq!(worker.end(), ("disconnected", Duration::from_millis(1_500)));
                assert_eq!(worker.audio.len(), 24_000, "rolling: {rolling}");
                assert_eq!(worker.open_streams(), 0);
            }
        }
        // Too short to be worth transcribing.
        let blip = Open::Loses(48_000, 1, vec![0.25; 24_000]);
        let mut worker = FakeWorker::start(false, timing, vec![blip]);
        assert_eq!(worker.end(), ("disconnected", Duration::from_millis(500)));
        assert!(worker.audio.is_empty());
    }

    #[test]
    fn stop_and_cancel_do_not_wait_for_a_reopen() {
        let timing = TakeTiming { retry: Duration::from_millis(1), give_up: Duration::from_secs(60) };
        for (command, end, kept) in [
            (AudioCommand::Cancel, ("cancelled", Duration::ZERO), 0),
            (AudioCommand::Stop, ("stopped", Duration::from_secs(1)), 16_000),
        ] {
            let (unblock, blocked) = mpsc::channel();
            let first = Open::Loses(48_000, 1, vec![0.25; 48_000]);
            let mut worker = FakeWorker::start(false, timing, vec![first, Open::Blocks(blocked)]);
            for _ in 0..2 {
                worker.opening.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            worker.cmd.send(command).unwrap();

            // Answered while the open is still stuck, so it didn't wait for it.
            assert_eq!(worker.end(), end);
            assert_eq!(worker.audio.len(), kept);
            assert_eq!(worker.open_streams(), 1, "the reopen is still in its open call");

            // The worker is idle again and says so.
            worker.cmd.send(AudioCommand::Cancel).unwrap();
            assert!(matches!(worker.reply(), AudioReply::NotRecording));

            // The device comes up after all, with nobody left to use it.
            drop(unblock);
            let deadline = Instant::now() + Duration::from_secs(10);
            while worker.open_streams() > 0 {
                assert!(Instant::now() < deadline, "the late stream was left open");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// A cancel that arrives when the worker is not capturing must still be
    /// answered. This is the regression guard for the latched-`Recording`
    /// brick: the coordinator sets `dictation_state` when it *sends* `Start`,
    /// so it can believe a recording is live while this worker is idle. When
    /// the outer loop swallowed `Stop`/`Cancel` silently, that disagreement was
    /// permanent — mic live, every later cancel a no-op, only an app restart
    /// recovering. Measured at 3 wedges in 8 `toggle`+`cancel` cycles against a
    /// real 0.3.3 build before the fix.
    ///
    /// Written against the pre-fix `AudioCommand::Stop | AudioCommand::Cancel
    /// => {}` arm, where it fails by timing out with no reply. Neither
    /// assertion touches a microphone, so it runs in CI.
    #[test]
    fn cancel_with_no_recording_is_acknowledged_not_swallowed() {
        let (cmd_tx, cmd_rx) = mpsc::channel::<AudioCommand>();
        let (reply_tx, reply_rx) = mpsc::channel::<AudioReply>();
        let worker = spawn_audio_worker(cmd_rx, reply_tx);

        // Nothing is recording: the worker is parked on the outer `recv`.
        cmd_tx.send(AudioCommand::Cancel).expect("worker alive");
        match reply_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(AudioReply::NotRecording) => {}
            Ok(_) => panic!("cancel while idle must answer NotRecording"),
            Err(e) => panic!("cancel while idle was swallowed ({e}) — the latch is back"),
        }

        // Stop takes the same path, and a second cancel must not go quiet
        // either: recovery has to work every time, not just the first.
        cmd_tx.send(AudioCommand::Stop).expect("worker alive");
        assert!(
            matches!(
                reply_rx.recv_timeout(Duration::from_secs(5)),
                Ok(AudioReply::NotRecording)
            ),
            "stop while idle must be acknowledged too"
        );

        drop(cmd_tx);
        worker.join().expect("worker exits when the command channel closes");
    }
}
