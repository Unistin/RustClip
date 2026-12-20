//! Töne beim Speichern eines Clips oder einer Aufnahme, beim Start einer Aufnahme und bei
//! Fehlern. RustClips eigene Töne stecken fertig im Programm (`assets/sounds`, selbst erzeugt).
//! Ein eigener Clip-Sound wird beim Auswählen mit FFmpeg in eine kurze WAV-Kopie umgewandelt
//! (`config::custom_sound_path`). Abgespielt wird alles über PlaySound aus winmm: im
//! Hintergrund, ohne eigenen Thread und ohne zusätzliche Bibliothek.

use crate::config::{self, ClipSound, Settings};
use std::os::windows::ffi::OsStrExt;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_FILENAME, SND_MEMORY, SND_NODEFAULT};
use windows_sys::Win32::System::Diagnostics::Debug::MessageBeep;
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONASTERISK, MB_ICONHAND, MB_OK};

/// Ein eigener Sound wird auf so viele Sekunden gekürzt: ein Signal, kein Lied.
pub const MAX_CUSTOM_SECS: u32 = 5;

/// Bei welchem Ereignis ein Ton kommt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cue {
    /// Clip oder Aufnahme gespeichert.
    Saved,
    /// Normale Aufnahme gestartet.
    Started,
    /// Etwas ging schief.
    Failed,
}

impl Cue {
    /// Gespeichert oder Fehler.
    pub fn result(ok: bool) -> Cue {
        if ok { Cue::Saved } else { Cue::Failed }
    }
}

/// Hält die eingebetteten WAV-Dateien auf 4 Byte ausgerichtet: PlaySound liest sie direkt aus
/// dem Speicher des Programms.
#[repr(C, align(4))]
struct Aligned<T: ?Sized>(T);

static SAVED: &Aligned<[u8]> = &Aligned(*include_bytes!("../assets/sounds/gespeichert.wav"));
static STARTED: &Aligned<[u8]> = &Aligned(*include_bytes!("../assets/sounds/aufnahme.wav"));
static FAILED: &Aligned<[u8]> = &Aligned(*include_bytes!("../assets/sounds/fehler.wav"));

/// Spielt den Ton für `cue`, wenn Töne eingeschaltet sind.
pub fn play(cue: Cue, s: &Settings) {
    if s.beep {
        play_choice(cue, effective(s));
    }
}

/// Welcher Ton beim Speichern wirklich kommt: „Eigener Sound“ ohne gewählte Datei heißt
/// RustClip-Sound, auch wenn noch eine alte Kopie herumliegt (z. B. nach zurückgesetzten
/// Einstellungen).
pub fn effective(s: &Settings) -> ClipSound {
    if s.clip_sound == ClipSound::Custom && s.custom_sound_name.is_empty() { ClipSound::RustClip } else { s.clip_sound }
}

/// Bis wann der zuletzt gestartete Ton noch läuft.
static PLAYING_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);

fn mark_playing(secs: f64) {
    let until = Instant::now() + Duration::from_secs_f64(secs.clamp(0.0, MAX_CUSTOM_SECS as f64));
    *PLAYING_UNTIL.lock().unwrap_or_else(|e| e.into_inner()) = Some(until);
}

/// Lässt einen gerade laufenden Ton ausklingen, höchstens `max` lang. PlaySound spielt im
/// RustClip-Prozess: Endet der, bricht auch der Ton ab (etwa der „Gespeichert“-Ton direkt vor
/// dem Ende bei „Speichern und beenden“).
pub fn wait_until_quiet(max: Duration) {
    let until = *PLAYING_UNTIL.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(until) = until {
        std::thread::sleep(until.saturating_duration_since(Instant::now()).min(max));
    }
}

/// Spielt den Ton für `cue` mit dieser Auswahl, auch wenn Töne aus sind (zum Anhören in den
/// Einstellungen). Der eigene Sound gilt fürs Speichern; fehlt seine Datei, kommt der von
/// RustClip. Ein neuer Ton beendet einen noch laufenden.
pub fn play_choice(cue: Cue, choice: ClipSound) {
    match choice {
        ClipSound::Windows => windows_beep(cue),
        ClipSound::Custom if cue == Cue::Saved && play_custom() => {}
        _ => play_builtin(cue),
    }
}

/// Hält einen laufenden Ton an, z. B. bevor die Datei des eigenen Sounds ersetzt wird.
pub fn stop() {
    unsafe {
        PlaySoundW(std::ptr::null(), std::ptr::null_mut(), 0);
    }
    *PLAYING_UNTIL.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn builtin(cue: Cue) -> &'static [u8] {
    match cue {
        Cue::Saved => &SAVED.0,
        Cue::Started => &STARTED.0,
        Cue::Failed => &FAILED.0,
    }
}

fn play_builtin(cue: Cue) {
    let wav = builtin(cue);
    // SND_MEMORY: Der Zeiger zeigt auf die ganze WAV-Datei. Sie steckt im Programm und bleibt
    // gültig, auch solange der Ton im Hintergrund (SND_ASYNC) läuft.
    let ok = unsafe { PlaySoundW(wav.as_ptr().cast(), std::ptr::null_mut(), SND_MEMORY | SND_ASYNC | SND_NODEFAULT) != 0 };
    if ok {
        // 44 Byte Kopf, dann 48 kHz Mono mit 16 Bit (96 000 Byte pro Sekunde).
        mark_playing(wav.len().saturating_sub(44) as f64 / 96_000.0);
    }
}

/// true, wenn der eigene Sound angefangen hat zu spielen.
fn play_custom() -> bool {
    // Der Pfad ändert sich während des Laufs nicht. Einmal umgewandelt und nie freigegeben,
    // bleibt er gültig, auch wenn PlaySound ihn erst im Hintergrund liest.
    static PATH: OnceLock<Vec<u16>> = OnceLock::new();
    let file = config::custom_sound_path();
    if !file.is_file() {
        return false;
    }
    let wide = PATH.get_or_init(|| file.as_os_str().encode_wide().chain(Some(0)).collect());
    let ok = unsafe { PlaySoundW(wide.as_ptr(), std::ptr::null_mut(), SND_FILENAME | SND_ASYNC | SND_NODEFAULT) != 0 };
    if ok {
        // Die Kopie hat 44 Byte Kopf, dann 48 kHz Stereo mit 16 Bit (192 000 Byte pro Sekunde).
        let bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        mark_playing(bytes.saturating_sub(44) as f64 / 192_000.0);
    }
    ok
}

/// Die Windows-Systemtöne, wie in früheren Versionen.
fn windows_beep(cue: Cue) {
    let kind = match cue {
        Cue::Saved => MB_OK,
        Cue::Started => MB_ICONASTERISK,
        Cue::Failed => MB_ICONHAND,
    };
    unsafe {
        MessageBeep(kind);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kanäle, Abtastrate, Bits pro Wert und die Werte (als -1..1) einer PCM-WAV-Datei.
    fn read_wav(wav: &[u8]) -> (u16, u32, u16, Vec<f64>) {
        assert_eq!((&wav[0..4], &wav[8..12]), (&b"RIFF"[..], &b"WAVE"[..]));
        // PlaySound(SND_MEMORY) bekommt keine Länge und glaubt dem Kopf: Der muss genau stimmen.
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()) as usize + 8, wav.len(), "RIFF-Größe");
        let (mut fmt, mut data) = (None, None);
        let mut pos = 12;
        while pos + 8 <= wav.len() {
            let len = u32::from_le_bytes(wav[pos + 4..pos + 8].try_into().unwrap()) as usize;
            assert!(pos + 8 + len <= wav.len(), "Block länger als die Datei");
            let body = &wav[pos + 8..pos + 8 + len];
            match &wav[pos..pos + 4] {
                b"fmt " => fmt = Some(body),
                b"data" => data = Some(body),
                _ => {}
            }
            pos += 8 + len + (len & 1);
        }
        let (fmt, data) = (fmt.expect("fmt-Block fehlt"), data.expect("data-Block fehlt"));
        assert_eq!(u16::from_le_bytes([fmt[0], fmt[1]]), 1, "kein PCM");
        let channels = u16::from_le_bytes([fmt[2], fmt[3]]);
        let rate = u32::from_le_bytes(fmt[4..8].try_into().unwrap());
        let bits = u16::from_le_bytes([fmt[14], fmt[15]]);
        assert_eq!(u16::from_le_bytes([fmt[12], fmt[13]]), channels * bits / 8, "nBlockAlign");
        assert_eq!(u32::from_le_bytes(fmt[8..12].try_into().unwrap()), rate * u32::from(channels * bits / 8), "Bytes/s");
        let samples = data.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f64 / 32768.0).collect();
        (channels, rate, bits, samples)
    }

    #[test]
    fn eigene_toene_sind_kurz_und_sauber() {
        for cue in [Cue::Saved, Cue::Started, Cue::Failed] {
            let wav = builtin(cue);
            assert_eq!(wav.as_ptr() as usize % 4, 0, "{cue:?}: nicht ausgerichtet");
            let (channels, rate, bits, samples) = read_wav(wav);
            assert_eq!((channels, rate, bits), (1, 48_000, 16), "{cue:?}");
            let secs = samples.len() as f64 / rate as f64;
            assert!((0.1..=1.0).contains(&secs), "{cue:?}: {secs} s");
            // Gut hörbar, aber nicht übersteuert.
            let peak = samples.iter().fold(0.0_f64, |m, s| m.max(s.abs()));
            assert!((0.3..0.9).contains(&peak), "{cue:?}: Spitze {peak}");
            // Beginnt und endet in Stille, sonst knackt es.
            assert!(samples[0].abs() < 0.01 && samples[samples.len() - 1].abs() < 0.01, "{cue:?}");
        }
    }

    #[test]
    fn eigener_sound_ohne_datei_ist_der_rustclip_sound() {
        let mut s = Settings::default();
        s.clip_sound = ClipSound::Custom;
        assert_eq!(effective(&s), ClipSound::RustClip);
        s.custom_sound_name = "Airhorn.mp3".into();
        assert_eq!(effective(&s), ClipSound::Custom);
        s.clip_sound = ClipSound::Windows;
        assert_eq!(effective(&s), ClipSound::Windows);
    }

    #[test]
    fn eigene_toene_klingen_verschieden() {
        assert_ne!(builtin(Cue::Saved), builtin(Cue::Started));
        assert_ne!(builtin(Cue::Saved), builtin(Cue::Failed));
        assert_ne!(Cue::result(true), Cue::result(false));
    }

    /// Spielt Stille ab: prüft, dass PlaySound Format und Aufruf annimmt, ohne dass man etwas
    /// hört. Braucht ein Ausgabegerät, darum nur auf Wunsch: cargo test -- --ignored
    #[test]
    #[ignore = "braucht ein Ausgabegerät (spielt Stille): cargo test -- --ignored"]
    fn playsound_nimmt_die_toene_an() {
        for cue in [Cue::Saved, Cue::Started, Cue::Failed] {
            let mut silent = builtin(cue).to_vec();
            let data = silent.windows(4).position(|w| w == b"data").unwrap() + 8;
            silent[data..].fill(0);
            // Ohne SND_ASYNC kehrt PlaySound erst nach dem Abspielen zurück: `silent` lebt so lange.
            let ok = unsafe { PlaySoundW(silent.as_ptr().cast(), std::ptr::null_mut(), SND_MEMORY | SND_NODEFAULT) };
            assert_ne!(ok, 0, "{cue:?}");
        }
    }
}
