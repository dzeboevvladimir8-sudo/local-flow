//! Mic and speaker capture at 16 kHz mono, start/stop tones, wav files.
use crate::log;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::{path::Path, sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex}, time::{Duration, Instant}};
use windows::{core::PCWSTR, Win32::Media::Audio::*};

pub const RATE: usize = 16000;

/// Downmix to mono and box-average down to 16 kHz; keeps state across chunks.
struct Resampler { ratio: f64, pos: f64, acc: f32, n: u32, ch: usize }

impl Resampler {
    fn new(rate: u32, ch: u16) -> Self { Self { ratio: rate as f64 / RATE as f64, pos: 0.0, acc: 0.0, n: 0, ch: ch as usize } }
    fn push(&mut self, data: &[f32], out: &mut Vec<f32>) {
        for frame in data.chunks(self.ch) {
            self.acc += frame.iter().sum::<f32>() / self.ch as f32;
            self.n += 1;
            self.pos += 1.0;
            if self.pos >= self.ratio {
                out.push(self.acc / self.n as f32);
                self.pos -= self.ratio;
                self.acc = 0.0;
                self.n = 0;
            }
        }
    }
}

/// Opens an input stream on `dev` (an output device gives WASAPI loopback) and feeds 16 kHz chunks to `on`.
fn open(dev: &cpal::Device, loopback: bool, mut on: impl FnMut(&[f32]) + Send + 'static) -> Result<cpal::Stream, String> {
    let cfg = if loopback { dev.default_output_config() } else { dev.default_input_config() }.map_err(|e| e.to_string())?;
    if cfg.sample_format() != cpal::SampleFormat::F32 {
        // shortcut: WASAPI shared mode is always f32; convert other formats if a device ever reports one
        return Err(format!("unsupported sample format {:?}", cfg.sample_format()));
    }
    let mut rs = Resampler::new(cfg.sample_rate().0, cfg.channels());
    let mut buf = Vec::new();
    let s = dev.build_input_stream(&cfg.into(), move |d: &[f32], _: &_| {
        buf.clear();
        rs.push(d, &mut buf);
        on(&buf);
    }, |e| log(&format!("Audio stream error ({e})")), None).map_err(|e| e.to_string())?;
    s.play().map_err(|e| e.to_string())?;
    Ok(s)
}

/// The default mic, open for the app's lifetime (like the Python version), on its own thread.
pub fn start_mic(on: impl FnMut(&[f32]) + Send + 'static) {
    std::thread::spawn(move || {
        let r = cpal::default_host().default_input_device().ok_or("no microphone".to_string())
            .and_then(|d| open(&d, false, on));
        match r {
            Ok(_stream) => loop { std::thread::park(); }, // the stream lives as long as this thread
            Err(e) => log(&format!("Microphone failed ({e}); dictation won't hear you.")),
        }
    });
}

/// Records what the computer plays until `stop` is set. WASAPI loopback sends nothing during silence,
/// so gaps are filled with zeros to keep "Computer" lines on the same timeline as the mic.
pub fn record_speaker(stop: Arc<AtomicBool>, out: Arc<Mutex<Vec<f32>>>, t0: Instant) {
    let sink = out.clone();
    let r = cpal::default_host().default_output_device().ok_or("no speaker".to_string())
        .and_then(|d| open(&d, true, move |chunk| {
            let mut v = sink.lock().unwrap();
            let due = (t0.elapsed().as_secs_f64() * RATE as f64) as usize;
            if due > v.len() + chunk.len() { let n = due - chunk.len(); v.resize(n, 0.0); }
            v.extend_from_slice(chunk);
        }));
    match r {
        Ok(_stream) => while !stop.load(Ordering::Relaxed) { std::thread::sleep(Duration::from_millis(50)); },
        Err(e) => log(&format!("Speaker capture failed ({e}); notes will only have your mic.")),
    }
}

fn wav_bytes(audio: &[f32]) -> Vec<u8> {
    let data = (audio.len() * 2) as u32;
    let mut b = Vec::with_capacity(44 + data as usize);
    for (tag, v) in [(b"RIFF", 36 + data), (b"WAVE", 0), (b"fmt ", 16)] {
        b.extend_from_slice(tag);
        if tag != b"WAVE" { b.extend_from_slice(&v.to_le_bytes()); }
    }
    b.extend_from_slice(&[1, 0, 1, 0]); // PCM, mono
    b.extend_from_slice(&(RATE as u32).to_le_bytes());
    b.extend_from_slice(&(RATE as u32 * 2).to_le_bytes());
    b.extend_from_slice(&[2, 0, 16, 0]); // block align, bits
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data.to_le_bytes());
    for s in audio { b.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes()); }
    b
}

pub fn write_wav(path: &Path, audio: &[f32]) -> std::io::Result<()> { std::fs::write(path, wav_bytes(audio)) }

/// Short hann-windowed beeps, 60 ms per frequency.
pub fn tone(freqs: &[f32]) {
    let n = RATE * 6 / 100;
    let w: Vec<f32> = freqs.iter().flat_map(|f| (0..n).map(move |i| {
        let t = i as f32 / RATE as f32;
        let hann = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / (n - 1) as f32).cos();
        (2.0 * std::f32::consts::PI * f * t).sin() * hann * 0.12
    })).collect();
    // PlaySound reads the buffer asynchronously, so it must outlive the call: keep one per distinct tone
    static CACHE: Mutex<Vec<(String, &'static [u8])>> = Mutex::new(Vec::new());
    let id = format!("{freqs:?}");
    let mut cache = CACHE.lock().unwrap();
    let wav = match cache.iter().find(|(k, _)| *k == id) {
        Some((_, w)) => *w,
        None => { let b: &'static [u8] = Box::leak(wav_bytes(&w).into_boxed_slice()); cache.push((id, b)); b }
    };
    unsafe { let _ = PlaySoundW(PCWSTR(wav.as_ptr() as _), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT); }
}
