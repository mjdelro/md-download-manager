use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rodio::{OutputStream, Sink, Source};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;
use symphonia::default::{get_codecs, get_probe};

#[derive(Debug, Clone)]
pub struct TrackEntry {
    pub title: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub struct PlayerSnapshot {
    pub active: bool,
    pub playing: bool,
    pub title: String,
    pub index: usize,
    pub total: usize,
    pub position_secs: f32,
    pub duration_secs: f32,
    pub can_seek: bool,
    pub volume: f32,
    pub current_path: Option<PathBuf>,
}

impl PlayerSnapshot {
    pub fn progress(&self) -> f32 {
        if self.duration_secs <= 0.0 {
            0.0
        } else {
            (self.position_secs / self.duration_secs).clamp(0.0, 1.0)
        }
    }

    pub fn track_label(&self) -> String {
        if self.total == 0 {
            String::new()
        } else {
            format!("{} / {}", self.index + 1, self.total)
        }
    }

    pub fn time_label(&self) -> String {
        let pos = format_time(self.position_secs);
        if self.duration_secs > 0.0 {
            format!("{pos} / {}", format_time(self.duration_secs))
        } else {
            pos
        }
    }
}

/// Panic-free Symphonia decoder wrapper implementing `rodio::Source`.
/// Avoids `rodio` 0.20's `unreachable!()` panic on `SeekError` during `.m4a` initialization.
struct SymphoniaSource {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    channels: u16,
    sample_rate: u32,
    total_duration: Option<Duration>,
    samples: Vec<f32>,
    sample_idx: usize,
}

impl SymphoniaSource {
    fn open(path: &Path) -> Option<Self> {
        let file = File::open(path).ok()?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());

        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }

        let probed = get_probe()
            .format(
                &hint,
                mss,
                &FormatOptions {
                    enable_gapless: true,
                    ..Default::default()
                },
                &MetadataOptions::default(),
            )
            .ok()?;

        let format = probed.format;
        let track = format
            .default_track()
            .filter(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .or_else(|| {
                format
                    .tracks()
                    .iter()
                    .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            })?;

        let track_id = track.id;
        let channels = track
            .codec_params
            .channels
            .map(|c| c.count() as u16)
            .unwrap_or(2);
        let sample_rate = track.codec_params.sample_rate.unwrap_or(44_100);
        let total_duration = track
            .codec_params
            .time_base
            .zip(track.codec_params.n_frames)
            .map(|(base, frames)| {
                let t = base.calc_time(frames);
                Duration::from_secs_f64((t.seconds as f64 + t.frac).max(0.0))
            });

        let decoder = get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .ok()?;

        let mut src = Self {
            format,
            decoder,
            track_id,
            channels,
            sample_rate,
            total_duration,
            samples: Vec::new(),
            sample_idx: 0,
        };
        // Decode the first packet eagerly so malformed tracks fail before entering the sink.
        if !src.fill_buffer() {
            return None;
        }
        Some(src)
    }

    fn fill_buffer(&mut self) -> bool {
        let mut decode_errors = 0u8;
        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(_) => return false,
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            match self.decoder.decode(&packet) {
                Ok(decoded) => {
                    let spec = *decoded.spec();
                    let frames = decoded.frames();
                    if frames == 0 {
                        continue;
                    }
                    self.channels = spec.channels.count() as u16;
                    self.sample_rate = spec.rate;
                    let mut buf = SampleBuffer::<f32>::new(frames as u64, spec);
                    buf.copy_interleaved_ref(decoded);
                    self.samples = buf.samples().to_vec();
                    self.sample_idx = 0;
                    return true;
                }
                Err(SymphoniaError::DecodeError(_)) if decode_errors < 3 => {
                    decode_errors += 1;
                    continue;
                }
                Err(_) => return false,
            }
        }
    }
}

impl Iterator for SymphoniaSource {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        if self.sample_idx >= self.samples.len() && !self.fill_buffer() {
            return None;
        }
        let sample = self.samples[self.sample_idx];
        self.sample_idx += 1;
        Some(sample)
    }
}

impl Source for SymphoniaSource {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        self.total_duration
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        let secs = pos.as_secs();
        let frac = pos.subsec_nanos() as f64 / 1_000_000_000.0;
        let target = Time::new(secs, frac);
        self.format
            .seek(
                SeekMode::Coarse,
                SeekTo::Time {
                    time: target,
                    track_id: Some(self.track_id),
                },
            )
            .map_err(|e| {
                rodio::source::SeekError::Other(Box::new(std::io::Error::other(e.to_string())))
            })?;
        self.decoder.reset();
        self.samples.clear();
        self.sample_idx = 0;
        Ok(())
    }
}

enum PlayerCmd {
    PlayQueue {
        tracks: Vec<TrackEntry>,
        start_index: usize,
    },
    TogglePause,
    Stop,
    Next,
    Prev,
    Seek(f32),
    SetVolume(f32),
}

#[derive(Clone)]
pub struct MusicPlayer {
    tx: Sender<PlayerCmd>,
    state: Arc<Mutex<PlayerSnapshot>>,
}

impl MusicPlayer {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(PlayerSnapshot::default()));
        let state_bg = Arc::clone(&state);
        let _ = std::thread::Builder::new()
            .name("md-music-player".to_string())
            .spawn(move || audio_loop(rx, state_bg));
        Self { tx, state }
    }

    pub fn play_queue(&self, tracks: Vec<TrackEntry>, start_index: usize) {
        if tracks.is_empty() {
            return;
        }
        let start_index = start_index.min(tracks.len() - 1);
        let _ = self.tx.send(PlayerCmd::PlayQueue {
            tracks,
            start_index,
        });
    }

    pub fn toggle_pause(&self) {
        let _ = self.tx.send(PlayerCmd::TogglePause);
    }

    pub fn stop(&self) {
        let _ = self.tx.send(PlayerCmd::Stop);
    }

    pub fn stop_if_playing(&self, path: &Path) {
        let matches = self
            .state
            .lock()
            .ok()
            .and_then(|s| s.current_path.as_deref().map(|p| p == path))
            .unwrap_or(false);
        if matches {
            self.stop();
        }
    }

    pub fn next(&self) {
        let _ = self.tx.send(PlayerCmd::Next);
    }

    pub fn prev(&self) {
        let _ = self.tx.send(PlayerCmd::Prev);
    }

    pub fn seek_fraction(&self, frac: f32) {
        let _ = self.tx.send(PlayerCmd::Seek(frac.clamp(0.0, 1.0)));
    }

    pub fn set_volume(&self, vol: f32) {
        let _ = self.tx.send(PlayerCmd::SetVolume(vol.clamp(0.0, 1.0)));
    }

    pub fn snapshot(&self) -> PlayerSnapshot {
        self.state.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

fn audio_loop(rx: Receiver<PlayerCmd>, state: Arc<Mutex<PlayerSnapshot>>) {
    let mut output: Option<(OutputStream, Sink)> = None;
    let mut queue: Vec<TrackEntry> = Vec::new();
    let mut index: usize = 0;
    let mut active = false;
    let mut paused = false;
    let mut duration_secs: f32 = 0.0;
    let mut base_pos_secs: f32 = 0.0;
    let mut volume: f32 = 1.0;
    let mut play_started_at: Option<Instant> = None;

    let current_pos = |paused: bool, base: f32, started: Option<Instant>, dur: f32| -> f32 {
        let raw = if paused {
            base
        } else {
            base + started.map(|t| t.elapsed().as_secs_f32()).unwrap_or(0.0)
        };
        if dur > 0.0 { raw.min(dur) } else { raw }
    };

    let clear_state = |state: &Arc<Mutex<PlayerSnapshot>>| {
        if let Ok(mut s) = state.lock() {
            *s = PlayerSnapshot::default();
        }
    };

    let load_from = |start_idx: usize,
                     queue: &[TrackEntry],
                     volume: f32,
                     output: &mut Option<(OutputStream, Sink)>,
                     state: &Arc<Mutex<PlayerSnapshot>>|
     -> Option<(usize, f32)> {
        if output.is_none() {
            let (stream, handle) = OutputStream::try_default().ok()?;
            let sink = Sink::try_new(&handle).ok()?;
            *output = Some((stream, sink));
        }
        let (_, sink) = output.as_mut()?;

        for idx in start_idx..queue.len() {
            let entry = &queue[idx];
            if !entry.path.exists() {
                continue;
            }
            let Some(source) = SymphoniaSource::open(&entry.path) else {
                continue;
            };
            let dur = source
                .total_duration()
                .map(|d| d.as_secs_f32())
                .unwrap_or(0.0);
            sink.clear();
            sink.set_volume(volume);
            sink.append(source);
            sink.play();
            if let Ok(mut s) = state.lock() {
                *s = PlayerSnapshot {
                    active: true,
                    playing: true,
                    title: entry.title.clone(),
                    index: idx,
                    total: queue.len(),
                    position_secs: 0.0,
                    duration_secs: dur,
                    can_seek: dur > 0.0,
                    volume,
                    current_path: Some(entry.path.clone()),
                };
            }
            return Some((idx, dur));
        }
        sink.stop();
        sink.clear();
        None
    };

    loop {
        match rx.recv_timeout(Duration::from_millis(120)) {
            Ok(cmd) => match cmd {
                PlayerCmd::PlayQueue {
                    tracks,
                    start_index,
                } => {
                    queue = tracks;
                    if let Some((loaded_idx, dur)) =
                        load_from(start_index, &queue, volume, &mut output, &state)
                    {
                        index = loaded_idx;
                        duration_secs = dur;
                        base_pos_secs = 0.0;
                        play_started_at = Some(Instant::now());
                        paused = false;
                        active = true;
                    } else {
                        active = false;
                        paused = false;
                        play_started_at = None;
                        output = None;
                        clear_state(&state);
                    }
                }
                PlayerCmd::TogglePause => {
                    if !active {
                        continue;
                    }
                    if let Some((_, sink)) = output.as_ref() {
                        if paused {
                            sink.play();
                            paused = false;
                            play_started_at = Some(Instant::now());
                        } else {
                            base_pos_secs =
                                current_pos(false, base_pos_secs, play_started_at, duration_secs);
                            play_started_at = None;
                            sink.pause();
                            paused = true;
                        }
                        if let Ok(mut s) = state.lock() {
                            s.playing = !paused;
                            s.position_secs = base_pos_secs;
                        }
                    }
                }
                PlayerCmd::Stop => {
                    if let Some((_, sink)) = output.as_ref() {
                        sink.stop();
                        sink.clear();
                    }
                    // Release the audio device when stopped so we hold zero idle streams.
                    output = None;
                    queue.clear();
                    active = false;
                    paused = false;
                    duration_secs = 0.0;
                    base_pos_secs = 0.0;
                    play_started_at = None;
                    clear_state(&state);
                }
                PlayerCmd::Next => {
                    if !active || queue.is_empty() {
                        continue;
                    }
                    let next_idx = next_track_index(index, queue.len());
                    if let Some((loaded_idx, dur)) =
                        load_from(next_idx, &queue, volume, &mut output, &state)
                    {
                        index = loaded_idx;
                        duration_secs = dur;
                        base_pos_secs = 0.0;
                        play_started_at = Some(Instant::now());
                        paused = false;
                    } else {
                        active = false;
                        paused = false;
                        play_started_at = None;
                        output = None;
                        clear_state(&state);
                    }
                }
                PlayerCmd::Prev => {
                    if !active || queue.is_empty() {
                        continue;
                    }
                    let pos = current_pos(paused, base_pos_secs, play_started_at, duration_secs);
                    let target = if pos > 3.0 {
                        index
                    } else {
                        prev_track_index(index, queue.len())
                    };
                    if let Some((loaded_idx, dur)) =
                        load_from(target, &queue, volume, &mut output, &state)
                    {
                        index = loaded_idx;
                        duration_secs = dur;
                        base_pos_secs = 0.0;
                        play_started_at = Some(Instant::now());
                        paused = false;
                    }
                }
                PlayerCmd::Seek(frac) => {
                    if !active || duration_secs <= 0.0 {
                        continue;
                    }
                    let target_secs = (frac.clamp(0.0, 1.0) * duration_secs).min(duration_secs);
                    if let Some((_, sink)) = output.as_ref()
                        && sink.try_seek(Duration::from_secs_f32(target_secs)).is_ok()
                    {
                        base_pos_secs = target_secs;
                        if !paused {
                            play_started_at = Some(Instant::now());
                        }
                        if let Ok(mut s) = state.lock() {
                            s.position_secs = base_pos_secs;
                        }
                    }
                }
                PlayerCmd::SetVolume(vol) => {
                    volume = vol.clamp(0.0, 1.0);
                    if let Some((_, sink)) = output.as_ref() {
                        sink.set_volume(volume);
                    }
                    if let Ok(mut s) = state.lock() {
                        s.volume = volume;
                    }
                }
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !active {
                    continue;
                }
                let finished = output.as_ref().is_some_and(|(_, sink)| sink.empty());
                if finished && !paused {
                    if index + 1 < queue.len()
                        && let Some((loaded_idx, dur)) =
                            load_from(index + 1, &queue, volume, &mut output, &state)
                    {
                        index = loaded_idx;
                        duration_secs = dur;
                        base_pos_secs = 0.0;
                        play_started_at = Some(Instant::now());
                        paused = false;
                        continue;
                    }
                    active = false;
                    paused = false;
                    play_started_at = None;
                    output = None;
                    clear_state(&state);
                    continue;
                }
                let pos = current_pos(paused, base_pos_secs, play_started_at, duration_secs);
                if let Ok(mut s) = state.lock() {
                    s.position_secs = pos;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

pub fn format_time(secs: f32) -> String {
    let total = secs.max(0.0).floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn next_track_index(current: usize, total: usize) -> usize {
    if total == 0 {
        0
    } else {
        (current + 1) % total
    }
}

fn prev_track_index(current: usize, total: usize) -> usize {
    if total == 0 {
        0
    } else if current == 0 {
        total - 1
    } else {
        current - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_time_handles_minutes_and_hours() {
        assert_eq!(format_time(0.0), "0:00");
        assert_eq!(format_time(65.9), "1:05");
        assert_eq!(format_time(3661.0), "1:01:01");
    }

    #[test]
    fn queue_index_wraps() {
        assert_eq!(next_track_index(0, 3), 1);
        assert_eq!(next_track_index(2, 3), 0);
        assert_eq!(prev_track_index(0, 3), 2);
        assert_eq!(prev_track_index(2, 3), 1);
    }

    #[test]
    fn invalid_m4a_returns_none_without_panicking() {
        let path = std::env::temp_dir().join("md_dm_bad_test.m4a");
        std::fs::write(&path, b"not a valid m4a file").unwrap();
        let res = SymphoniaSource::open(&path);
        let _ = std::fs::remove_file(&path);
        assert!(res.is_none());
    }
}
