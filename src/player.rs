//! Audio engine: one decoder thread (HTTP → symphonia → rubato → ring) and a
//! cpal output callback (ring → EQ → volume → device).

use crate::eq::{EqParams, Equalizer, Limiter};
use crate::ring::Ring;
use crate::stream::HttpStream;
use anyhow::{Context, Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Async, FixedAsync, Resampler, SincInterpolationParameters, SincInterpolationType, WindowFunction};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::Arc;
use std::time::Duration;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions, ReadOnlySource};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Time;

/// Commands from the UI.
pub enum Command {
    /// `append`: queue the new track right after what is still buffered
    /// (gapless auto-advance) instead of cutting the current audio.
    Load { url: String, start_paused: bool, append: bool },
    Play,
    Pause,
    Stop,
    Seek(f64),
}

/// Events to the UI.
#[derive(Debug)]
pub enum Event {
    Started { duration: f64 },
    Ended,
    Error(String),
}

/// State shared with the output callback and UI.
struct Shared {
    ring: Arc<Ring>,
    paused: AtomicBool,
    volume: AtomicU32,
    flush: AtomicBool,
    /// Frames the device has played since the last seek/load (negative while
    /// the previous track's tail is still playing after a gapless load).
    played: AtomicI64,
    /// Position (ms) at the last seek/load.
    base_ms: AtomicU64,
    out_rate: u32,
    out_channels: usize,
}

pub struct Player {
    tx: Sender<Command>,
    shared: Arc<Shared>,
    pub eq: Arc<EqParams>,
    _stream: cpal::Stream,
}

impl Player {
    pub fn new(agent: ureq::Agent, events: impl Fn(Event) + Send + 'static) -> Result<Self> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| anyhow!("no audio output device"))?;
        let supported = device.default_output_config()?;
        let fmt = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();
        let out_rate = config.sample_rate;
        let out_channels = config.channels as usize;

        let shared = Arc::new(Shared {
            ring: Ring::new(out_rate as usize * out_channels * 2), // ~2 s
            paused: AtomicBool::new(true),
            volume: AtomicU32::new(0.8f32.to_bits()),
            flush: AtomicBool::new(false),
            played: AtomicI64::new(0),
            base_ms: AtomicU64::new(0),
            out_rate,
            out_channels,
        });
        let eq = EqParams::new();
        let stream = build_output(&device, config, fmt, shared.clone(), eq.clone())?;
        stream.play()?;

        let (tx, rx) = channel();
        let s = shared.clone();
        std::thread::Builder::new()
            .name("decoder".into())
            .spawn(move || decoder_thread(agent, rx, s, events))?;
        Ok(Self {
            tx,
            shared,
            eq,
            _stream: stream,
        })
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.tx.send(cmd);
    }

    pub fn set_volume(&self, v: f32) {
        self.shared
            .volume
            .store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn is_paused(&self) -> bool {
        self.shared.paused.load(Ordering::Relaxed)
    }

    /// Current playback position in seconds.
    pub fn position(&self) -> f64 {
        let base = self.shared.base_ms.load(Ordering::Relaxed) as f64 / 1000.0;
        let played = self.shared.played.load(Ordering::Relaxed).max(0) as f64;
        base + played / self.shared.out_rate as f64
    }
}

fn build_output(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    fmt: cpal::SampleFormat,
    shared: Arc<Shared>,
    eq: Arc<EqParams>,
) -> Result<cpal::Stream> {
    use cpal::SampleFormat as F;
    match fmt {
        F::F32 => make_stream::<f32>(device, config, shared, eq),
        F::I16 => make_stream::<i16>(device, config, shared, eq),
        F::U16 => make_stream::<u16>(device, config, shared, eq),
        F::I32 => make_stream::<i32>(device, config, shared, eq),
        F::F64 => make_stream::<f64>(device, config, shared, eq),
        other => Err(anyhow!("unsupported output sample format {other}")),
    }
}

fn make_stream<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    shared: Arc<Shared>,
    eq: Arc<EqParams>,
) -> Result<cpal::Stream>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    let channels = config.channels as usize;
    let mut eq = Equalizer::new(eq, config.sample_rate, channels);
    let mut limiter = Limiter::new(config.sample_rate, channels);
    let mut scratch: Vec<f32> = Vec::with_capacity(16384);
    let stream = device.build_output_stream(
        config,
        move |out: &mut [T], _: &cpal::OutputCallbackInfo| {
            if shared.flush.swap(false, Ordering::AcqRel) {
                shared.ring.clear();
                shared.played.store(0, Ordering::Relaxed);
                eq.reset();
            }
            scratch.clear();
            scratch.resize(out.len(), 0.0);
            if !shared.paused.load(Ordering::Relaxed) {
                let got = shared.ring.pop(&mut scratch);
                shared
                    .played
                    .fetch_add((got / channels) as i64, Ordering::Relaxed);
                eq.process(&mut scratch[..got]);
                let vol = f32::from_bits(shared.volume.load(Ordering::Relaxed));
                let vol = vol * vol; // perceptual curve
                for s in &mut scratch[..got] {
                    *s *= vol;
                }
                limiter.process(&mut scratch[..got]);
            }
            for (o, s) in out.iter_mut().zip(&scratch) {
                *o = T::from_sample(*s);
            }
        },
        |e| eprintln!("audio output: {e}"),
        None,
    )?;
    Ok(stream)
}

struct Track {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    resampler: Option<Async<f32>>,
    in_rate: u32,
    in_channels: usize,
    /// Decoded, not yet resampled, interleaved at the source rate.
    pending: Vec<f32>,
    /// Ready for the ring, interleaved at the device rate/channel count.
    ready: Vec<f32>,
    ready_pos: usize,
}

fn open_track(agent: &ureq::Agent, url: String, out_rate: u32) -> Result<(Track, f64)> {
    let src = HttpStream::open(agent.clone(), url);
    let len = src.total_len();
    let source: Box<dyn symphonia::core::io::MediaSource> = match len {
        Some(_) => Box::new(SeekableHttp { inner: src, len }),
        None => Box::new(ReadOnlySource::new(src)),
    };
    let mss = MediaSourceStream::new(source, MediaSourceStreamOptions::default());
    let mut hint = Hint::new();
    hint.with_extension("m4a");
    let format = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        .context("unrecognised audio format")?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| anyhow!("no audio track"))?;
    let track_id = track.id;
    let duration = match (track.time_base, track.num_frames) {
        (Some(tb), Some(n)) => tb
            .calc_time(symphonia::core::units::Timestamp::from(n as i64))
            .map(|t| t.as_secs_f64())
            .unwrap_or(0.0),
        _ => 0.0,
    };
    let params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or_else(|| anyhow!("not an audio codec"))?
        .clone();
    let decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .context("unsupported codec")?;
    let in_rate = params.sample_rate.unwrap_or(44_100);
    let in_channels = params.channels.as_ref().map(|c| c.count()).unwrap_or(2);
    let resampler = if in_rate != out_rate {
        let p = SincInterpolationParameters {
            sinc_len: 128,
            f_cutoff: Some(0.95),
            oversampling_factor: 128,
            interpolation: SincInterpolationType::Cubic,
            window: WindowFunction::BlackmanHarris2,
        };
        Some(Async::<f32>::new_sinc(
            out_rate as f64 / in_rate as f64,
            1.0,
            &p,
            1024,
            in_channels,
            FixedAsync::Input,
        )?)
    } else {
        None
    };
    Ok((
        Track {
            format,
            decoder,
            track_id,
            resampler,
            in_rate,
            in_channels,
            pending: Vec::with_capacity(8192),
            ready: Vec::with_capacity(16384),
            ready_pos: 0,
        },
        duration,
    ))
}

/// symphonia needs a `MediaSource` with a known length to seek.
struct SeekableHttp {
    inner: HttpStream,
    len: Option<u64>,
}

impl std::io::Read for SeekableHttp {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(b)
    }
}
impl std::io::Seek for SeekableHttp {
    fn seek(&mut self, p: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(p)
    }
}
impl symphonia::core::io::MediaSource for SeekableHttp {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        self.len
    }
}

impl Track {
    /// Decodes one packet into `ready`. Returns false at end of stream.
    fn decode_next(&mut self, out_channels: usize) -> Result<bool> {
        let packet = match self.format.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => {
                self.flush_resampler(out_channels)?;
                return Ok(false);
            }
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                self.flush_resampler(out_channels)?;
                return Ok(false);
            }
            Err(e) => return Err(e.into()),
        };
        if packet.track_id != self.track_id {
            return Ok(true);
        }
        match self.decoder.decode(&packet) {
            Ok(buf) => {
                let start = self.pending.len();
                self.pending.resize(start + buf.samples_interleaved(), 0.0);
                buf.copy_to_slice_interleaved(&mut self.pending[start..]);
            }
            Err(SymError::DecodeError(e)) => {
                eprintln!("decode error (skipped): {e}");
                return Ok(true);
            }
            Err(e) => return Err(e.into()),
        }
        self.run_resampler(out_channels, false)?;
        Ok(true)
    }

    fn flush_resampler(&mut self, out_channels: usize) -> Result<()> {
        self.run_resampler(out_channels, true)
    }

    fn run_resampler(&mut self, out_channels: usize, last: bool) -> Result<()> {
        let ch = self.in_channels;
        let Some(rs) = self.resampler.as_mut() else {
            let pending = std::mem::take(&mut self.pending);
            push_mapped(&pending, ch, out_channels, &mut self.ready);
            self.pending = pending;
            self.pending.clear();
            return Ok(());
        };
        let mut consumed = 0;
        let mut out = vec![0f32; rs.output_frames_max() * ch];
        loop {
            let need = rs.input_frames_next();
            let avail = (self.pending.len() - consumed) / ch;
            if avail < need && !(last && avail > 0) {
                break;
            }
            let input = &self.pending[consumed * ch..];
            let in_adapter = InterleavedSlice::new(input, ch, avail)
                .map_err(|e| anyhow!("resampler input: {e:?}"))?;
            let mut out_adapter = InterleavedSlice::new_mut(&mut out, ch, rs.output_frames_max())
                .map_err(|e| anyhow!("resampler output: {e:?}"))?;
            let indexing = rubato::Indexing {
                input_offset: 0,
                output_offset: 0,
                partial_len: if avail < need { Some(avail) } else { None },
                active_channels_mask: None,
            };
            let (n_in, n_out) = rs.process_into_buffer(&in_adapter, &mut out_adapter, Some(&indexing))?;
            push_mapped(&out[..n_out * ch], ch, out_channels, &mut self.ready);
            consumed += n_in.min(avail);
            if avail < need {
                break;
            }
        }
        self.pending.drain(..consumed * ch);
        Ok(())
    }

    fn seek(&mut self, secs: f64) -> Result<f64> {
        let time = Time::try_from_secs_f64(secs.max(0.0)).unwrap_or_default();
        let seeked = self.format.seek(
            SeekMode::Coarse,
            SeekTo::Time {
                time,
                track_id: Some(self.track_id),
            },
        )?;
        self.decoder.reset();
        if let Some(rs) = self.resampler.as_mut() {
            rs.reset();
        }
        self.pending.clear();
        self.ready.clear();
        self.ready_pos = 0;
        let tb = self
            .format
            .tracks()
            .iter()
            .find(|t| t.id == self.track_id)
            .and_then(|t| t.time_base);
        Ok(tb
            .and_then(|tb| tb.calc_time(seeked.actual_ts))
            .map(|t| t.as_secs_f64())
            .unwrap_or(secs))
    }
}

/// Appends `src` (interleaved, `inc` channels) to `dst` as `outc` channels.
fn push_mapped(src: &[f32], inc: usize, outc: usize, dst: &mut Vec<f32>) {
    if inc == outc {
        dst.extend_from_slice(src);
        return;
    }
    for frame in src.chunks(inc) {
        for c in 0..outc {
            let s = match (inc, outc) {
                (1, _) => frame[0],
                (_, 1) => frame.iter().sum::<f32>() / inc as f32,
                _ => frame[c.min(inc - 1)],
            };
            dst.push(s);
        }
    }
}

fn decoder_thread(
    agent: ureq::Agent,
    rx: Receiver<Command>,
    shared: Arc<Shared>,
    events: impl Fn(Event),
) {
    let mut track: Option<Track> = None;
    let mut ended = false;
    loop {
        // Handle commands; block when idle so we use no CPU.
        let cmd = if track.is_none() || ended {
            match rx.recv() {
                Ok(c) => Some(c),
                Err(_) => return,
            }
        } else {
            match rx.try_recv() {
                Ok(c) => Some(c),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => return,
            }
        };
        if let Some(cmd) = cmd {
            match cmd {
                Command::Load { url, start_paused, append } => {
                    track = None;
                    let gapless = append && shared.ring.len() > 0;
                    if !gapless {
                        shared.paused.store(true, Ordering::Relaxed);
                        flush(&shared);
                    }
                    match open_track(&agent, url, shared.out_rate) {
                        Ok((t, duration)) => {
                            let _ = t.in_rate;
                            track = Some(t);
                            ended = false;
                            shared.base_ms.store(0, Ordering::Relaxed);
                            // Position starts counting once the old tail has played.
                            let tail = (shared.ring.len() / shared.out_channels) as i64;
                            shared.played.store(-tail, Ordering::Relaxed);
                            shared.paused.store(start_paused, Ordering::Relaxed);
                            events(Event::Started { duration });
                        }
                        Err(e) => events(Event::Error(format!("{e:#}"))),
                    }
                }
                Command::Play => shared.paused.store(false, Ordering::Relaxed),
                Command::Pause => shared.paused.store(true, Ordering::Relaxed),
                Command::Stop => {
                    track = None;
                    shared.paused.store(true, Ordering::Relaxed);
                    flush(&shared);
                    shared.base_ms.store(0, Ordering::Relaxed);
                }
                Command::Seek(secs) => {
                    if let Some(t) = track.as_mut() {
                        match t.seek(secs) {
                            Ok(actual) => {
                                flush(&shared);
                                shared
                                    .base_ms
                                    .store((actual * 1000.0) as u64, Ordering::Relaxed);
                                ended = false;
                            }
                            Err(e) => eprintln!("seek failed: {e:#}"),
                        }
                    }
                }
            }
            continue;
        }

        let Some(t) = track.as_mut() else { continue };
        // Move ready samples into the ring.
        if t.ready_pos < t.ready.len() {
            let n = shared.ring.push(&t.ready[t.ready_pos..]);
            t.ready_pos += n;
            if t.ready_pos < t.ready.len() {
                std::thread::sleep(Duration::from_millis(15));
                continue;
            }
            t.ready.clear();
            t.ready_pos = 0;
        }
        match t.decode_next(shared.out_channels) {
            Ok(true) => {}
            Ok(false) => {
                // Push the tail and report the end right away: the ring still
                // holds ~2 s of audio, enough to open the next track gaplessly.
                let tail = &t.ready[t.ready_pos..];
                let mut off = 0;
                while off < tail.len() {
                    off += shared.ring.push(&tail[off..]);
                    if off < tail.len() {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                ended = true;
                events(Event::Ended);
            }
            Err(e) => {
                ended = true;
                events(Event::Error(format!("{e:#}")));
            }
        }
    }
}

fn flush(shared: &Shared) {
    shared.flush.store(true, Ordering::Release);
    // Wait (briefly) for the callback to acknowledge; if the device is
    // stalled, clear it ourselves.
    for _ in 0..50 {
        if !shared.flush.load(Ordering::Acquire) {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    shared.flush.store(false, Ordering::Release);
    shared.ring.clear();
    shared.played.store(0, Ordering::Relaxed);
}
