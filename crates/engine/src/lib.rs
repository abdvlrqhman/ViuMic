//! ViuMic engine: microphone → neural denoiser → output device.
//!
//! The output is normally VB-CABLE's "CABLE Input"; other apps then pick the
//! "CABLE Output" microphone and hear the clean signal.
//!
//! Threads: the cpal capture and playback callbacks only move samples through lock-free
//! ring buffers. The model runs on its own thread in 10 ms hops.

mod denoise;
mod dpdfnet;
mod drift;
mod dynamics;
#[cfg(windows)]
mod exclusive;

pub use denoise::{Denoiser, FULL_STRENGTH, HOP, MAX_STRENGTH, Model, SAMPLE_RATE};

use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use rtrb::{Consumer, Producer, RingBuffer};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// VB-CABLE's playback endpoint. Audio written here comes out of the "CABLE Output" mic.
/// VB-CABLE's device description; stays the same when the endpoints are renamed.
pub const CABLE_DEVICE: &str = "VB-Audio Virtual Cable";
/// Names ViuMic gives the cable's two endpoints (see the app's installer).
pub const VIUMIC_MIC: &str = "ViuMic Microphone";
pub const VIUMIC_FEED: &str = "ViuMic Feed";
/// VB-CABLE's own name for its playback endpoint, before renaming.
pub const CABLE_INPUT: &str = "CABLE Input";
pub const CABLE_URL: &str = "https://vb-audio.com/Cable/";

const MS: usize = SAMPLE_RATE as usize / 1000;
/// Adaptive jitter buffer: the player waits for `prime` audio before (re)starting. It starts
/// small and grows a step after each underrun, so latency only rises on setups whose
/// callbacks are uneven (VB-CABLE: 4 underruns in 10 min at a fixed 20 ms).
const PRIME_START: usize = 20 * MS;
const PRIME_STEP: usize = 5 * MS;
const PRIME_MAX: usize = 50 * MS;
/// More than `prime` + this queued: drop a hop. Bounds latency after a stall; everyday clock
/// drift is handled without dropping anything (see `drift`).
const DRIFT_MARGIN: usize = 40 * MS;
/// No mic audio for this long: the mic is stuck. cpal waits for it forever without an error.
const MIC_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub struct Config {
    /// Microphone name (exact or substring). `None` = system default mic.
    pub input: Option<String>,
    /// Output device name (exact or substring). `None` = VB-CABLE.
    pub output: Option<String>,
    pub model: Model,
    /// Percent: up to 50 caps the reduction at that many dB, 50 is everything the model removes,
    /// above 50 removes more (see `denoise`).
    pub strength: f32,
    /// Noise removal on/off.
    pub enabled: bool,
    /// Mains hum to remove: 50 Hz (most of the world) or 60 Hz (the Americas), `None` = off.
    pub hum_hz: Option<f32>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            input: None,
            output: None,
            model: Model::default(),
            strength: FULL_STRENGTH,
            enabled: true,
            hum_hz: Some(50.0),
        }
    }
}

/// Offline helper: runs hop-based `f` over a whole buffer and removes its `delay`, so the
/// output lines up with the input and has the same length.
pub fn process_buffer(
    input: &[f32],
    delay: usize,
    mut f: impl FnMut(&[f32; HOP], &mut [f32; HOP]) -> Result<()>,
) -> Result<Vec<f32>> {
    let mut padded = input.to_vec();
    padded.resize((input.len() + delay).div_ceil(HOP) * HOP, 0.0);
    let mut out = vec![0.0; padded.len()];
    // Both lengths are whole hops, so there's no remainder.
    let (ins, outs) = (padded.as_chunks::<HOP>().0, out.as_chunks_mut::<HOP>().0);
    for (i, o) in ins.iter().zip(outs) {
        f(i, o)?;
    }
    out.drain(..delay);
    out.truncate(input.len());
    Ok(out)
}

#[derive(Clone, Debug, Default)]
pub struct Devices {
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub default_input: Option<String>,
    pub default_output: Option<String>,
}

impl Devices {
    pub fn has_cable(&self) -> bool {
        self.outputs.iter().any(|n| n.contains(CABLE_DEVICE))
    }
}

pub fn list_devices() -> Result<Devices> {
    let host = cpal::default_host();
    let names = |it: Box<dyn Iterator<Item = cpal::Device>>| it.filter_map(|d| name(&d)).collect();
    Ok(Devices {
        inputs: names(Box::new(host.input_devices()?)),
        outputs: names(Box::new(host.output_devices()?)),
        default_input: host.default_input_device().and_then(|d| name(&d)),
        default_output: host.default_output_device().and_then(|d| name(&d)),
    })
}

/// Snapshot of engine health. Peaks are linear (0..1) and reset on every read.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub in_peak: f32,
    pub out_peak: f32,
    /// Mic-to-output latency added by ViuMic: device buffers + ring buffers + effects.
    pub latency_ms: f32,
    /// Part of `latency_ms` spent in Windows/device buffers (Bluetooth makes this large).
    pub device_ms: f32,
    /// Samples dropped to keep latency bounded (clock drift or a stalled model).
    pub dropped: u32,
    /// Times the output ran dry and had to re-prime.
    pub underruns: u32,
    /// Glitches reported by the audio devices themselves.
    pub xruns: u32,
    /// Worst DSP time per 10 ms hop since the last read, as a fraction of the 10 ms budget.
    /// Above 1.0 the model can't keep up and audio will drop.
    pub load: f32,
}

#[derive(Default)]
struct Shared {
    running: AtomicBool,
    enabled: AtomicBool,
    strength: AtomicF32,
    in_peak: AtomicF32,
    out_peak: AtomicF32,
    capture_us: AtomicU32,
    playback_us: AtomicU32,
    /// Samples waiting in both ring buffers, as seen by the DSP thread.
    buffered: AtomicU32,
    dropped: AtomicU32,
    underruns: AtomicU32,
    /// Current jitter-buffer target, in samples (see `PRIME_START`).
    prime: AtomicU32,
    /// When the output last took audio, see `now_us`.
    pulled_us: AtomicU64,
    xruns: AtomicU32,
    load: AtomicF32,
    /// The user muted their mic or ViuMic's (mute key, taskbar): send silence.
    muted: AtomicBool,
    error: Mutex<Option<String>>,
}

impl Shared {
    fn fail(&self, msg: impl ToString) {
        if let Ok(mut e) = self.error.lock() {
            *e = Some(msg.to_string());
        }
    }
}

pub struct Engine {
    shared: Arc<Shared>,
    /// Model delay, in samples.
    delay: usize,
    pub input_name: String,
    pub output_name: String,
    /// Output is hidden from screen sharing (exclusive mode into the cable).
    pub private_output: bool,
    /// Why the output isn't private, when ViuMic tried and Windows said no.
    pub private_note: Option<String>,
    dsp: Option<JoinHandle<()>>,
    // Dropped after `dsp` is joined (see Drop).
    _streams: (cpal::Stream, Output),
}

enum Output {
    Shared(cpal::Stream),
    /// Held only so that dropping the engine stops and joins the render thread.
    #[cfg(windows)]
    Exclusive {
        _renderer: exclusive::Renderer,
    },
}

/// Output side of the jitter buffer, shared by the cpal and the exclusive-mode outputs.
struct Player {
    rx: Consumer<f32>,
    priming: bool,
}

impl Player {
    /// Calls `write(frame, sample)` for `frames` frames: silence while (re)priming, and an
    /// underrun grows the jitter buffer a step (see `PRIME_START`).
    fn fill(&mut self, sh: &Shared, frames: usize, mut write: impl FnMut(usize, f32)) {
        sh.pulled_us.store(now_us(), Relaxed);
        if self.priming && self.rx.slots() < sh.prime.load(Relaxed) as usize {
            (0..frames).for_each(|i| write(i, 0.0));
            return;
        }
        self.priming = false;
        for i in 0..frames {
            let s = self.rx.pop().unwrap_or_else(|_| {
                self.priming = true;
                0.0
            });
            write(i, s);
        }
        if self.priming {
            sh.underruns.fetch_add(1, Relaxed);
            let grown = (sh.prime.load(Relaxed) as usize + PRIME_STEP).min(PRIME_MAX);
            sh.prime.store(grown as u32, Relaxed);
        }
    }
}

impl Engine {
    pub fn start(cfg: &Config) -> Result<Self> {
        let host = cpal::default_host();
        let input = input_device(&host, cfg.input.as_deref())?;
        let output = match &cfg.output {
            Some(q) => find(host.output_devices()?, q)
                .with_context(|| format!("output \"{q}\" not found"))?,
            // "ViuMic Feed (": the bracket keeps "ViuMic Spare 16ch" and the like out.
            None => find(host.output_devices()?, &format!("{VIUMIC_FEED} ("))
                .or_else(|| find(host.output_devices().ok()?, CABLE_INPUT))
                .with_context(|| format!("VB-CABLE not found. Install it from {CABLE_URL}"))?,
        };
        let input_name = name(&input).unwrap_or_default();
        let output_name = name(&output).unwrap_or_default();
        if input_name.contains(CABLE_DEVICE) && output_name.contains(CABLE_DEVICE) {
            bail!("\"{input_name}\" is ViuMic's own output; pick your real microphone");
        }

        let in_cfg = input.default_input_config()?;
        if in_cfg.sample_format() != cpal::SampleFormat::F32 {
            bail!(
                "\"{input_name}\" uses {:?} samples; only f32 is supported",
                in_cfg.sample_format()
            );
        }
        let in_rate = in_cfg.sample_rate();
        let resampler = MicResampler::new(in_rate)?;
        let in_ch = in_cfg.channels() as usize;
        let out_ch = output.default_output_config()?.channels();
        // WASAPI converts the rate on output streams, so 48 kHz always works here.
        let out_cfg = cpal::StreamConfig {
            channels: out_ch,
            sample_rate: SAMPLE_RATE,
            buffer_size: cpal::BufferSize::Default,
        };
        let out_ch = out_ch as usize;

        let shared = Arc::new(Shared::default());
        shared.running.store(true, Relaxed);
        shared.enabled.store(cfg.enabled, Relaxed);
        shared.strength.set(cfg.strength);
        shared.prime.store(PRIME_START as u32, Relaxed);

        let (mut mic_tx, mic_rx) = RingBuffer::<f32>::new(in_rate as usize);
        let (out_tx, out_rx) = RingBuffer::<f32>::new(SAMPLE_RATE as usize);

        let sh = shared.clone();
        let mut boosted = false;
        let input_stream = input.build_input_stream(
            in_cfg.config(),
            move |data: &[f32], info: &cpal::InputCallbackInfo| {
                // cpal leaves its thread at normal priority: a busy CPU then loses mic audio.
                if !boosted {
                    boost_thread_priority();
                    boosted = true;
                }
                let t = info.timestamp();
                sh.capture_us.store(
                    t.callback.saturating_duration_since(t.capture).as_micros() as u32,
                    Relaxed,
                );
                for frame in data.chunks_exact(in_ch) {
                    if mic_tx
                        .push(frame.iter().sum::<f32>() / in_ch as f32)
                        .is_err()
                    {
                        sh.dropped.fetch_add(1, Relaxed);
                    }
                }
            },
            stream_error(&shared),
            None,
        )?;

        let player = Player {
            rx: out_rx,
            priming: true,
        };
        let (output_stream, private_note) =
            open_output(&output, &output_name, out_cfg, out_ch, player, &shared)?;
        let private_output = !matches!(output_stream, Output::Shared(_));

        // The model loads on the DSP thread (it isn't Send); wait for it before playing.
        let (ready_tx, ready_rx) = mpsc::channel();
        let (sh, model, strength, hum) = (shared.clone(), cfg.model, cfg.strength, cfg.hum_hz);
        let resample_delay = resampler.as_ref().map_or(0, |r| r.fft.output_delay());
        let dsp = thread::Builder::new()
            .name("viumic-dsp".into())
            .spawn(move || match Denoiser::new(model, strength, hum) {
                Ok(mut den) => {
                    let _ = ready_tx.send(Ok(den.delay() + resample_delay));
                    dsp_loop(&sh, &mut den, mic_rx, out_tx, resampler, in_rate);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            })?;
        let delay = ready_rx.recv().context("DSP thread died")??;

        input_stream.play()?;
        if let Output::Shared(stream) = &output_stream {
            stream.play()?;
        }
        Ok(Self {
            shared,
            delay,
            input_name,
            output_name,
            dsp: Some(dsp),
            private_output,
            private_note,
            _streams: (input_stream, output_stream),
        })
    }

    pub fn set_enabled(&self, on: bool) {
        self.shared.enabled.store(on, Relaxed);
    }

    /// Percent; see [`Config::strength`].
    pub fn set_strength(&self, strength: f32) {
        self.shared.strength.set(strength);
    }

    /// Mirrors the user's mute (mute key, taskbar): ViuMic sends silence while muted.
    pub fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Relaxed);
    }

    pub fn stats(&self) -> Stats {
        let s = &self.shared;
        let model = if s.enabled.load(Relaxed) {
            self.delay
        } else {
            0
        };
        let samples = s.buffered.load(Relaxed) as usize + model;
        let device_ms = (s.capture_us.load(Relaxed) + s.playback_us.load(Relaxed)) as f32 / 1000.0;
        Stats {
            in_peak: s.in_peak.take(),
            out_peak: s.out_peak.take(),
            latency_ms: device_ms + samples as f32 / MS as f32,
            device_ms,
            dropped: s.dropped.load(Relaxed),
            underruns: s.underruns.load(Relaxed),
            xruns: s.xruns.load(Relaxed),
            load: s.load.take(),
        }
    }

    /// Last error from a stream or the model, if any. Clears it.
    pub fn take_error(&self) -> Option<String> {
        self.shared.error.lock().ok()?.take()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shared.running.store(false, Relaxed);
        if let Some(dsp) = self.dsp.take() {
            let _ = dsp.join();
        }
    }
}

fn dsp_loop(
    sh: &Shared,
    den: &mut Denoiser,
    mut mic: Consumer<f32>,
    mut out: Producer<f32>,
    mut resampler: Option<MicResampler>,
    in_rate: u32,
) {
    boost_thread_priority();
    let (mut input, mut output) = ([0.0; HOP], [0.0; HOP]);
    let mut limiter = dynamics::Limiter::default();
    let mut drift = match drift::DriftCorrector::new() {
        Ok(d) => d,
        Err(e) => return sh.fail(format!("drift correction: {e}")),
    };
    let mut heard = Instant::now();
    while sh.running.load(Relaxed) {
        let need = resampler.as_ref().map_or(HOP, MicResampler::needs);
        let Ok(chunk) = mic.read_chunk(need) else {
            if heard.elapsed() > MIC_TIMEOUT {
                sh.fail("audio device: the microphone stopped sending audio");
                heard = Instant::now();
            }
            thread::sleep(Duration::from_millis(1));
            continue;
        };
        heard = Instant::now();
        let (a, b) = chunk.as_slices();
        match &mut resampler {
            None => {
                input[..a.len()].copy_from_slice(a);
                input[a.len()..].copy_from_slice(b);
            }
            Some(r) => {
                if let Err(e) = r.run(a, b, &mut input) {
                    sh.fail(format!("resampling the mic: {e}"));
                }
            }
        }
        chunk.commit_all();

        let started = Instant::now();
        // ponytail: bypass skips the model's delay, so toggling causes one tiny jump.
        if sh.enabled.load(Relaxed) {
            den.set_strength(sh.strength.get());
            if let Err(e) = den.process(&input, &mut output) {
                sh.fail(format!("model: {e}"));
                output = input;
            }
        } else {
            output = input;
        }
        limiter.apply(&mut output);
        // Keep the model running while muted so unmuting has no warm-up artefact.
        if sh.muted.load(Relaxed) {
            output = [0.0; HOP];
        }
        sh.load
            .max(started.elapsed().as_secs_f32() / (HOP as f32 / SAMPLE_RATE as f32));
        sh.in_peak.max(peak(&input));
        sh.out_peak.max(peak(&output));

        let queued = out.buffer().capacity() - out.slots();
        let mic_queued = mic.slots() * SAMPLE_RATE as usize / in_rate as usize;
        sh.buffered.store((mic_queued + queued) as u32, Relaxed);
        if queued > sh.prime.load(Relaxed) as usize + DRIFT_MARGIN {
            sh.dropped.fetch_add(HOP as u32, Relaxed);
            continue;
        }
        let since_pull = now_us().saturating_sub(sh.pulled_us.load(Relaxed)) as f32 / 1e6;
        let missing = target_headroom(sh) - headroom(queued, since_pull);
        let steady = match drift.run(&output, missing) {
            Ok(s) => s,
            Err(e) => {
                sh.fail(format!("drift correction: {e}"));
                &output
            }
        };
        if let Ok(chunk) = out.write_chunk_uninit(steady.len()) {
            chunk.fill_from_iter(steady.iter().copied());
        }
    }
}

/// Samples to spare in the output buffer: what's queued minus what the output has used since it
/// last took a block. Unlike the raw count this doesn't jump a block when the clocks cross.
/// Below zero, the voice cuts out.
fn headroom(queued: usize, since_pull_s: f32) -> f32 {
    queued as f32 - since_pull_s.min(0.1) * SAMPLE_RATE as f32
}

/// `headroom` just before a hop is added, once a buffer of `prime` is playing.
fn target_headroom(sh: &Shared) -> f32 {
    sh.prime.load(Relaxed) as f32 - HOP as f32
}

/// Microseconds on a clock shared by the audio threads.
fn now_us() -> u64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_micros() as u64
}

/// Into the cable: exclusive mode, so screen shares can't record the user's voice from
/// ViuMic's playback (see `exclusive`). Anywhere else (headphones, for testing), or when Windows
/// refuses exclusive access: a normal shared stream, plus the reason it isn't private.
fn open_output(
    device: &cpal::Device,
    name: &str,
    cfg: cpal::StreamConfig,
    channels: usize,
    player: Player,
    sh: &Arc<Shared>,
) -> Result<(Output, Option<String>)> {
    let mut note = None;
    #[cfg(windows)]
    let player = if name.contains(CABLE_DEVICE) {
        match exclusive::Renderer::start(name, channels, player, sh.clone()) {
            Ok(r) => return Ok((Output::Exclusive { _renderer: r }, None)),
            Err((e, Some(p))) => {
                note = Some(format!("{e:#}"));
                p
            }
            Err((e, None)) => return Err(e),
        }
    } else {
        player
    };
    #[cfg(not(windows))]
    let _ = name;
    let mut player = player;
    let shm = sh.clone();
    let mut boosted = false;
    let stream = device
        .build_output_stream(
            cfg,
            move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
                if !boosted {
                    boost_thread_priority();
                    boosted = true;
                }
                let t = info.timestamp();
                shm.playback_us.store(
                    t.playback.saturating_duration_since(t.callback).as_micros() as u32,
                    Relaxed,
                );
                player.fill(&shm, data.len() / channels, |frame, s| {
                    data[frame * channels..(frame + 1) * channels].fill(s);
                });
            },
            stream_error(sh),
            None,
        )
        // When exclusive failed because the cable is busy, the shared stream fails too: say why.
        .map_err(|e| match &note {
            Some(why) => anyhow::anyhow!("{why}"),
            None => e.into(),
        })?;
    Ok((Output::Shared(stream), note))
}

/// MMCSS "Pro Audio" keeps the model on schedule while games load the CPU.
#[cfg(windows)]
pub(crate) fn boost_thread_priority() {
    use windows::{Win32::System::Threading::AvSetMmThreadCharacteristicsW, core::w};
    let mut task = 0;
    // Best effort: without it we run at normal priority.
    let _ = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task) };
}

#[cfg(not(windows))]
fn boost_thread_priority() {}

fn stream_error(sh: &Arc<Shared>) -> impl FnMut(cpal::Error) + Send + 'static {
    let sh = sh.clone();
    move |e| match e.kind() {
        cpal::ErrorKind::Xrun => {
            sh.xruns.fetch_add(1, Relaxed);
        }
        _ => sh.fail(format!("audio device: {e}")),
    }
}

/// Brings a mic that isn't 48 kHz (44.1 kHz USB mics, 16 kHz headsets) to 48 kHz, a hop at a
/// time. cpal opens capture streams at the device's own rate only.
struct MicResampler {
    fft: Fft<f32>,
    /// One chunk of mic samples, contiguous; allocated once.
    raw: Vec<f32>,
}

impl MicResampler {
    /// `None` for 48 kHz mics: they skip resampling entirely.
    fn new(rate: u32) -> Result<Option<Self>> {
        if rate == SAMPLE_RATE {
            return Ok(None);
        }
        let fft = Fft::new(
            rate as usize,
            SAMPLE_RATE as usize,
            HOP,
            1,
            FixedSync::Output,
        )
        .with_context(|| format!("can't convert a {rate} Hz mic to {SAMPLE_RATE} Hz"))?;
        let raw = Vec::with_capacity(fft.input_frames_max());
        Ok(Some(Self { fft, raw }))
    }

    /// Mic samples the next hop needs.
    fn needs(&self) -> usize {
        self.fft.input_frames_next()
    }

    /// `a` then `b` (a ring buffer's two halves, `needs()` samples in all) → one 48 kHz hop.
    fn run(&mut self, a: &[f32], b: &[f32], out: &mut [f32; HOP]) -> Result<()> {
        self.raw.clear();
        self.raw.extend_from_slice(a);
        self.raw.extend_from_slice(b);
        let input = InterleavedSlice::new(&self.raw, 1, self.raw.len())?;
        let mut output = InterleavedSlice::new_mut(out, 1, HOP)?;
        let (_, written) = self.fft.process_into_buffer(&input, &mut output, None)?;
        anyhow::ensure!(written == HOP, "got {written} samples instead of {HOP}");
        Ok(())
    }
}

/// Records `secs` of raw, unprocessed mic audio (interleaved) for diagnosing a mic.
/// Returns the samples, channel count and sample rate.
pub fn record(input: Option<&str>, secs: f32) -> Result<(Vec<f32>, u16, u32)> {
    let dev = input_device(&cpal::default_host(), input)?;
    let cfg = dev.default_input_config()?;
    if cfg.sample_format() != cpal::SampleFormat::F32 {
        bail!(
            "mic uses {:?} samples; only f32 is supported",
            cfg.sample_format()
        );
    }
    let (ch, rate) = (cfg.channels(), cfg.sample_rate());
    let n = (secs * rate as f32) as usize * ch as usize;
    let (mut tx, mut rx) = RingBuffer::new(n);
    let stream = dev.build_input_stream(
        cfg.config(),
        move |data: &[f32], _: &cpal::InputCallbackInfo| {
            for s in data {
                let _ = tx.push(*s);
            }
        },
        |e| eprintln!("audio device: {e}"),
        None,
    )?;
    stream.play()?;
    thread::sleep(Duration::from_secs_f32(secs));
    drop(stream);
    Ok((std::iter::from_fn(|| rx.pop().ok()).collect(), ch, rate))
}

fn input_device(host: &cpal::Host, query: Option<&str>) -> Result<cpal::Device> {
    match query {
        Some(q) => find(host.input_devices()?, q).with_context(|| format!("mic \"{q}\" not found")),
        None => host.default_input_device().context("no default microphone"),
    }
}

fn name(d: &cpal::Device) -> Option<String> {
    Some(d.description().ok()?.name().to_string())
}

/// Exact name match first, then case-insensitive substring.
fn find(devices: impl Iterator<Item = cpal::Device>, query: &str) -> Option<cpal::Device> {
    let mut named: Vec<_> = devices.filter_map(|d| Some((name(&d)?, d))).collect();
    let q = query.to_lowercase();
    let i = named.iter().position(|(n, _)| n == query).or_else(|| {
        named
            .iter()
            .position(|(n, _)| n.to_lowercase().contains(&q))
    })?;
    Some(named.swap_remove(i).1)
}

fn peak(x: &[f32]) -> f32 {
    x.iter().fold(0.0, |m, s| m.max(s.abs()))
}

/// f32 stored as bits. For non-negative floats, bit order equals numeric order,
/// so `fetch_max` on the bits is a lock-free float max.
#[derive(Default)]
struct AtomicF32(AtomicU32);

impl AtomicF32 {
    fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Relaxed))
    }
    fn set(&self, v: f32) {
        self.0.store(v.to_bits(), Relaxed);
    }
    fn max(&self, v: f32) {
        self.0.fetch_max(v.to_bits(), Relaxed);
    }
    fn take(&self) -> f32 {
        f32::from_bits(self.0.swap(0, Relaxed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stuck_mic_is_reported() {
        let sh = Shared::default();
        sh.running.store(true, Relaxed);
        let (_mic_tx, mic_rx) = RingBuffer::new(HOP);
        let (out_tx, _out_rx) = RingBuffer::new(HOP);
        thread::scope(|s| {
            s.spawn(|| {
                let mut den = Denoiser::new(Model::RNNoise, FULL_STRENGTH, None).unwrap();
                dsp_loop(&sh, &mut den, mic_rx, out_tx, None, SAMPLE_RATE);
            });
            thread::sleep(MIC_TIMEOUT + Duration::from_secs(1));
            sh.running.store(false, Relaxed);
        });
        // The app restarts the engine on errors that start like this.
        let error = sh.error.lock().unwrap().take().unwrap_or_default();
        assert!(error.starts_with("audio device"), "{error:?}");
    }

    #[test]
    fn mics_at_any_common_rate_become_48k_hops() {
        assert!(MicResampler::new(SAMPLE_RATE).unwrap().is_none());
        for rate in [
            8000, 11025, 16000, 22050, 32000, 44100, 88200, 96000, 192000,
        ] {
            let mut r = MicResampler::new(rate).unwrap().unwrap();
            let sine =
                |i: usize| 0.5 * (std::f32::consts::TAU * 1000.0 * i as f32 / rate as f32).sin();
            let (mut fed, mut out) = (0, Vec::new());
            let mut hop = [0.0; HOP];
            for _ in 0..200 {
                let n = r.needs();
                let chunk: Vec<f32> = (fed..fed + n).map(sine).collect();
                // Split like a ring buffer that wrapped.
                let (a, b) = chunk.split_at(n / 3);
                r.run(a, b, &mut hop).unwrap();
                fed += n;
                out.extend_from_slice(&hop);
            }
            // 2 s out at 48 kHz took 2 s of mic audio.
            let ideal = out.len() as f64 * rate as f64 / SAMPLE_RATE as f64;
            assert!(
                (fed as f64 - ideal).abs() <= r.fft.input_frames_max() as f64,
                "{rate}: fed {fed}"
            );
            // Past the resampler's delay: still a 1 kHz sine at the same level.
            let tail = &out[out.len() / 2..];
            let crossings = tail
                .windows(2)
                .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
                .count();
            let hz = crossings as f32 / 2.0 / (tail.len() as f32 / SAMPLE_RATE as f32);
            let rms = (tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32).sqrt();
            assert!((hz - 1000.0).abs() < 5.0, "{rate}: {hz} Hz");
            assert!(
                (rms / (0.5 / 2f32.sqrt()) - 1.0).abs() < 0.03,
                "{rate}: rms {rms}"
            );
        }
    }
}
