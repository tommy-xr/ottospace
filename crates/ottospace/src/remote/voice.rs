//! A device's spoken clip turned into words on the Mac (`POST voice`): Apple's on-device
//! recogniser, or Whisper's or Parakeet's when chosen and its model is already here. The sound is fed once and dropped; nothing
//! keeps or logs it, nor the words. In a test run, a fixture stands for the recogniser.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use ottospace_core::speech;
use ottospace_mac::speech::{self as apple, Heard};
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
    // The settings as last read: a flag just turned may not count until the file is read again.
    let settings = crate::config::live();
    let features = crate::features::of(&settings);
    let whisper_in = |model| crate::whisper::files(model).present();
    // A build without Parakeet (before Swift 6.2) has a stub: Apple's then.
    // Asked only when Parakeet is chosen: `parakeet::files` also clears an old encoder.
    let parakeet_in = || ottospace_mac::parakeet::available() && crate::parakeet::files().present();
    let ear = match speech::clip_ear(settings.speech.as_ref(), &features, whisper_in, parakeet_in) {
        speech::ClipEar::Apple => Ear::Apple,
        speech::ClipEar::Whisper(model) => Ear::Whisper(model),
        speech::ClipEar::Parakeet => Ear::Parakeet,
    };
    if ear == Ear::Apple {
        crate::dictate_live::model_in(stop, ear)?;
    }
    if stop.load(Ordering::SeqCst) {
        return Err(STOPPED.into());
    }
    let (said, lines) = mpsc::channel();
    // Parakeet's errors may name a path: the device gets none (as its log, `Recogniser::new`).
    let private = |why: String| if ear == Ear::Parakeet { "Parakeet failed".to_string() } else { why };
    let on = move |heard| drop(said.send(heard));
    let feed_all = |feed: &dyn Fn(&[f32])| {
        for chunk in samples.chunks(CHUNK) {
            feed(&chunk.iter().map(|s| f32::from(*s) / 32768.0).collect::<Vec<f32>>());
        }
    };
    // Each recogniser drops once fed, its input's end: the last lines come, then `Finished`.
    if ear == Ear::Apple {
        // In this process: a clip fed at once would overrun `speech_helper`'s queue.
        let recogniser = apple::Recogniser::new(None, f64::from(wav::RATE), on)
            .map_err(|why| format!("the recogniser did not start: {why}"))?;
        feed_all(&|samples| recogniser.feed(samples));
    } else {
        let recogniser = Recogniser::new(ear, f64::from(wav::RATE), true, on, |_| {}).map_err(private)?;
        feed_all(&|samples| recogniser.feed(samples));
    }
    let until = Instant::now() + WAIT;
    let mut words = Vec::new();
    loop {
        match lines.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(Heard::Line { text, is_final: true, .. }) => words.push(text.trim().to_string()),
            Ok(Heard::Line { .. }) => {}
            Ok(Heard::Failed(why)) => return Err(format!("the recogniser: {}", private(why))),
            Ok(Heard::Finished) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => return Err("the recogniser took too long".into()),
        }
    }
    words.retain(|line| !line.is_empty());
    Ok(words.join(" "))
}

#[cfg(test)]
mod tests {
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
