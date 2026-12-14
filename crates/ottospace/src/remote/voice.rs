//! A device's spoken clip turned into words on the Mac (`POST voice`): the recogniser dictation
//! uses (`dictate_live`), Whisper's only when its model is already here. The sound is fed once and dropped; nothing
//! keeps or logs it, nor the words. In a test run, a fixture stands for the recogniser.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use ottospace_mac::speech::Heard;
use ottospace_remote::server::Transcribe;
use ottospace_remote::wav;

use crate::ear::{Ear, Recogniser};

/// The longest a clip's words may take once it is fed.
const WAIT: Duration = Duration::from_secs(30);
/// Fed as a microphone would feed it: a tenth of a second at a time.
const CHUNK: usize = wav::RATE as usize / 10;

/// One clip at a time: the system reserves a language for so many recognisers an app.
static ONE: Mutex<()> = Mutex::new(());

/// The listener's recogniser. In a test run (`OTTOSPACE_E2E`), every clip says what the file
/// `OTTOSPACE_VOICE_FIXTURE` holds; with none named, it fails — unless `OTTOSPACE_VOICE_REAL`
/// asks for the real recogniser (a private instance a person talks to from a headset).
pub(crate) fn transcriber() -> Transcribe {
    if std::env::var_os("OTTOSPACE_E2E").is_some() && std::env::var_os("OTTOSPACE_VOICE_REAL").is_none() {
        let fixture = std::env::var_os("OTTOSPACE_VOICE_FIXTURE");
        return Arc::new(move |_, _| match &fixture {
            Some(path) => std::fs::read_to_string(path).map_err(|e| format!("the voice fixture: {e}")),
            None => Err("no recogniser in a test run".into()),
        });
    }
    Arc::new(heard)
}

/// `samples` (16 kHz mono) as words: the recogniser's final lines, joined. Waits on the system:
/// call it off the main thread. `stop`: the listener stopped; no model is fetched, nothing heard.
pub(crate) fn heard(samples: &[i16], stop: &AtomicBool) -> Result<String, String> {
    const STOPPED: &str = "the listener stopped";
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    if stop.load(Ordering::SeqCst) {
        return Err(STOPPED.into());
    }
    let ear = clip_ear(Ear::chosen(&crate::features::live()), |model| crate::whisper::files(model).present());
    if ear == Ear::Apple {
        crate::dictate_live::model_in(stop, ear)?;
    }
    if stop.load(Ordering::SeqCst) {
        return Err(STOPPED.into());
    }
    let (said, lines) = mpsc::channel();
    let recogniser = Recogniser::new(ear, f64::from(wav::RATE), move |heard| drop(said.send(heard)), |_| {})?;
    for chunk in samples.chunks(CHUNK) {
        let floats: Vec<f32> = chunk.iter().map(|s| f32::from(*s) / 32768.0).collect();
        recogniser.feed(&floats);
    }
    // Its input ends: the last lines come, then `Finished`.
    drop(recogniser);
    let until = Instant::now() + WAIT;
    let mut words = Vec::new();
    loop {
        match lines.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(Heard::Line { text, is_final: true, .. }) => words.push(text.trim().to_string()),
            Ok(Heard::Line { .. }) => {}
            Ok(Heard::Failed(why)) => return Err(format!("the recogniser: {why}")),
            Ok(Heard::Finished) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => return Err("the recogniser took too long".into()),
        }
    }
    words.retain(|line| !line.is_empty());
    Ok(words.join(" "))
}

/// The recogniser for a clip: Whisper's when the settings choose it and its model is here, else
/// Apple's. A device's clip never downloads a Whisper model.
fn clip_ear(chosen: Result<Ear, String>, present: impl Fn(ottospace_core::speech::Model) -> bool) -> Ear {
    match chosen {
        Ok(Ear::Whisper(model)) if present(model) => Ear::Whisper(model),
        _ => Ear::Apple,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ottospace_core::features::{Feature, Features};
    use ottospace_core::speech::{Engine, Speech};

    fn chosen(speech: Option<Speech>, whisper_on: bool) -> Result<Ear, String> {
        Ear::of(ottospace_core::speech::engine(speech.as_ref(), &Features::all().with(Feature::Whisper, whisper_on)))
    }

    fn whisper() -> Option<Speech> {
        Some(Speech { engine: Some(Engine::Whisper), whisper_model: None })
    }

    #[test]
    fn a_clip_is_whispers_when_chosen_and_its_model_is_here() {
        assert!(matches!(clip_ear(chosen(whisper(), true), |_| true), Ear::Whisper(_)));
    }

    #[test]
    fn a_clip_is_apples_when_whispers_model_is_absent() {
        assert_eq!(clip_ear(chosen(whisper(), true), |_| false), Ear::Apple);
    }

    #[test]
    fn a_clip_is_apples_by_default_and_with_the_flag_off() {
        assert_eq!(clip_ear(chosen(None, true), |_| true), Ear::Apple);
        assert_eq!(clip_ear(chosen(whisper(), false), |_| true), Ear::Apple);
        assert_eq!(clip_ear(Err("not a model".into()), |_| true), Ear::Apple);
    }

    /// A real spoken clip through the chosen recogniser, and how long it took: by hand, on a Mac with
    /// the model in. `say -o /tmp/s.wav --data-format=LEI16@16000 "rebase it on main"`, then
    /// `OTTOSPACE_VOICE_CLIP=/tmp/s.wav cargo test -p ottospace --bin ottospace voice::tests::a_real -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs Apple's speech model and a clip: by hand"]
    fn a_real_clip_is_heard() {
        let path = std::env::var("OTTOSPACE_VOICE_CLIP").expect("OTTOSPACE_VOICE_CLIP names a WAV");
        let samples = ottospace_remote::wav::samples(&std::fs::read(path).unwrap()).expect("16 kHz mono 16-bit");
        let started = std::time::Instant::now();
        let words = super::heard(&samples, &std::sync::atomic::AtomicBool::new(false)).expect("heard");
        let seconds = samples.len() as f64 / 16_000.0;
        println!("{seconds:.1} s of sound heard in {} ms: {words:?}", started.elapsed().as_millis());
        assert!(!words.is_empty());
    }
}
