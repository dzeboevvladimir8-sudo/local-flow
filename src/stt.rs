//! Speech to text: whisper.cpp large-v3-turbo on the GPU via Vulkan, Silero VAD to skip silence.
use crate::audio::RATE;
use std::path::PathBuf;
use whisper_rs::*;

const LANGS: [&str; 2] = ["en", "ru"]; // languages you dictate in; Whisper only chooses between these

// shortcut: models live in the source checkout; move them next to the exe if it's ever shipped alone
fn models() -> PathBuf { PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("models") }
static VAD: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| models().join("ggml-silero-v5.1.2.bin").to_string_lossy().into_owned());

/// Loads the model and runs it once, so the first dictation doesn't pay for GPU shader setup.
/// whisper.cpp falls back to the CPU by itself when there is no Vulkan GPU.
pub fn load() -> Result<WhisperContext, String> {
    let path = models().join("ggml-large-v3-turbo-q8_0.bin");
    let ctx = WhisperContext::new_with_params(path.to_str().unwrap(), WhisperContextParameters::default())
        .map_err(|e| format!("{e} ({})", path.display()))?;
    let mut st = ctx.create_state().map_err(|e| e.to_string())?;
    let mut p = params(Some("en"), "");
    p.enable_vad(false);
    st.full(p, &vec![0.0; RATE * 2]).map_err(|e| e.to_string())?;
    Ok(ctx)
}

fn params<'a>(lang: Option<&'a str>, prompt: &str) -> FullParams<'a, 'a> {
    let mut p = FullParams::new(SamplingStrategy::BeamSearch { beam_size: 5, patience: -1.0 });
    p.set_language(lang);
    if !prompt.is_empty() { p.set_initial_prompt(prompt); }
    p.set_print_progress(false);
    p.set_print_realtime(false);
    p.set_print_special(false);
    p.set_print_timestamps(false);
    p.set_vad_model_path(Some(&VAD)); // must come before enable_vad
    p.enable_vad(true);
    p
}

/// Best of LANGS, judged without the primer: an English primer tips Whisper's own guess to English.
fn detect_language(st: &mut WhisperState, audio: &[f32]) -> Option<&'static str> {
    st.pcm_to_mel(audio, 4).ok()?;
    let (_, probs) = st.lang_detect(0, 4).ok()?;
    LANGS.into_iter().max_by(|a, b| {
        let p = |l: &str| get_lang_id(l).map_or(0.0, |i| probs[i as usize]);
        p(a).total_cmp(&p(b))
    })
}

/// [(start_seconds, text), ...]; VAD skips silence but timestamps stay on the original timeline.
pub fn transcribe_segments(ctx: &WhisperContext, audio: &[f32], prompt: &str) -> Result<Vec<(f32, String)>, String> {
    let mut audio = audio.to_vec();
    if audio.len() < RATE * 11 / 10 { audio.resize(RATE * 11 / 10, 0.0); } // whisper.cpp skips input under 1 s
    let mut st = ctx.create_state().map_err(|e| e.to_string())?;
    let lang = detect_language(&mut st, &audio);
    st.full(params(lang, prompt), &audio).map_err(|e| e.to_string())?;
    Ok(st.as_iter().filter_map(|s| {
        let t = s.to_str_lossy().ok()?.trim().to_string();
        (!t.is_empty()).then(|| (s.start_timestamp() as f32 / 100.0, t))
    }).collect())
}

#[cfg(test)]
mod tests {
    // cargo test --release -- --ignored --nocapture   (needs the models and data/last.wav)
    #[test]
    #[ignore]
    fn transcribes_last_wav() {
        let t = std::time::Instant::now();
        let ctx = super::load().unwrap();
        println!("model load + warm-up: {:.1}s", t.elapsed().as_secs_f32());
        let b = std::fs::read(crate::data_dir().join("last.wav")).unwrap();
        let audio: Vec<f32> = b[44..].chunks(2).map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0).collect();
        let t = std::time::Instant::now();
        let segs = super::transcribe_segments(&ctx, &audio, "").unwrap();
        println!("{:.1}s of audio in {:.2}s: {segs:?}", audio.len() as f32 / 16000.0, t.elapsed().as_secs_f32());
        assert!(!segs.is_empty());
    }
}
