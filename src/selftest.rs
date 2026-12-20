//! Selbsttest ohne Fenster, z. B.:
//!   rustclip.exe --selftest 20 10 C:\Temp\clips --hotkey --record 6
//! nimmt 20 s auf und speichert einen 10-s-Clip; mit `--record 6` wird vorher zusätzlich eine
//! normale Aufnahme von 6 s gestartet und gestoppt. Mit `--hotkey` laufen Start/Stopp und Clip
//! über simulierte Tastendrücke (F23/F24, die gibt es auf keiner echten Tastatur, also stört
//! das kein anderes Programm). Exit-Code 0 = alles wurde gespeichert, 1 = etwas ist
//! fehlgeschlagen, 2 = falscher Aufruf (dann steht die Hilfe in der Ausgabe).
//!
//! Die Release-Version ist ein Windows-Programm ohne eigene Konsole. PowerShell wartet nicht auf
//! solche Programme, die Eingabeaufforderung (cmd) nur in .bat- und .cmd-Dateien: Sonst kehrt die
//! Eingabe sofort zurück, die Ausgabe des Tests erscheint mitten in den nächsten Befehlen, und
//! `$LASTEXITCODE` bzw. `%ERRORLEVEL%` enthalten nicht sein Ergebnis. In einem PowerShell-Skript
//! deshalb so starten (wartet und gibt den Exit-Code weiter; `exit` schließt eine offene
//! PowerShell, dort genügt `$p.ExitCode`):
//!   $p = Start-Process .\rustclip.exe -ArgumentList '--selftest','20','10','C:\Temp\clips','--hotkey','--record','6' -NoNewWindow -Wait -PassThru; exit $p.ExitCode
//! In cmd wartet `start "" /wait rustclip.exe --selftest …`, danach steht das Ergebnis in `%ERRORLEVEL%`.

use crate::config::{self, EncoderChoice, MAX_CLIP_SECS, MAX_FPS, MIN_CLIP_SECS, MIN_FPS, Quality, Resolution, Settings};
use crate::engine::{ClipInfo, Engine, RecState};
use crate::hotkey::{Action, Binding, Hotkeys};
use std::io::Write;
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const VK_F23: u16 = 0x86;
const VK_F24: u16 = 0x87;

const USAGE: &str = "Aufruf: rustclip --selftest <aufnahme_s> <clip_s> <zielordner> [--hotkey] [--record <s>] \
     [--no-audio] [--encoder auto|nvidia|amd|intel|cpu] [--res native|1080|720] [--fps 10-240] \
     [--quality low|medium|high|ultra]";

/// Höchstens einen Tag aufnehmen (gilt für die Gesamtdauer und für `--record`).
const MAX_TEST_SECS: u64 = 24 * 60 * 60;

/// Was der Selbsttest tun soll, aus der Befehlszeile gelesen.
#[derive(Debug)]
struct Options {
    /// So lange läuft die Aufnahme insgesamt, bevor der Clip gespeichert wird.
    record_secs: u64,
    /// Länge der normalen Aufnahme, die vorher gestartet und gestoppt wird (`--record`).
    manual_secs: Option<u64>,
    /// Start/Stopp und Clip über simulierte Tasten statt direkt (`--hotkey`).
    use_hotkey: bool,
    settings: Settings,
}

/// Liest die Befehlszeile streng: Ein fehlender oder falscher Wert, eine unbekannte Option oder
/// eine falsche Zahl von Angaben ist ein Fehler. Sonst liefe still ein anderer Test als der
/// verlangte und meldete trotzdem Erfolg.
fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut settings = Settings::default();
    let mut use_hotkey = false;
    let mut manual_secs = None;
    let mut pos: Vec<&str> = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let flag = arg.as_str();
        match flag {
            "--no-audio" => settings.record_audio = false,
            "--hotkey" => use_hotkey = true,
            "--record" => manual_secs = Some(number(flag, value(&mut it, flag)?, 1..=MAX_TEST_SECS)?),
            "--fps" => settings.fps = number(flag, value(&mut it, flag)?, MIN_FPS as u64..=MAX_FPS as u64)? as u32,
            "--quality" => {
                settings.quality = match value(&mut it, flag)? {
                    "low" => Quality::Low,
                    "medium" => Quality::Medium,
                    "high" => Quality::High,
                    "ultra" => Quality::Ultra,
                    other => return Err(unknown_value(flag, other)),
                }
            }
            "--encoder" => {
                settings.encoder = match value(&mut it, flag)? {
                    "auto" => EncoderChoice::Auto,
                    "nvidia" => EncoderChoice::Nvidia,
                    "amd" => EncoderChoice::Amd,
                    "intel" => EncoderChoice::Intel,
                    "cpu" => EncoderChoice::Cpu,
                    other => return Err(unknown_value(flag, other)),
                }
            }
            "--res" => {
                settings.resolution = match value(&mut it, flag)? {
                    "native" => Resolution::Native,
                    "1080" => Resolution::P1080,
                    "720" => Resolution::P720,
                    other => return Err(unknown_value(flag, other)),
                }
            }
            _ if flag.starts_with("--") => return Err(format!("Unbekannte Option „{flag}“.")),
            _ => pos.push(flag),
        }
    }
    let [record, clip, dir] = pos[..] else {
        return Err(format!(
            "Erwartet werden genau drei Angaben (Aufnahmedauer, Clip-Länge, Zielordner), nicht {}.",
            pos.len()
        ));
    };
    let record_secs = number("<aufnahme_s>", record, 1..=MAX_TEST_SECS)?;
    settings.clip_seconds = number("<clip_s>", clip, MIN_CLIP_SECS as u64..=MAX_CLIP_SECS as u64)? as u32;
    // Leer würde `sanitize` still den Downloads-Ordner daraus machen.
    if dir.trim().is_empty() {
        return Err("<zielordner> ist leer.".to_string());
    }
    settings.output_dir = PathBuf::from(dir);
    Ok(Options { record_secs, manual_secs, use_hotkey, settings })
}

/// Der Wert hinter einer Option. Fehlt er oder folgt gleich die nächste Option, ist das ein Fehler.
fn value<'a>(it: &mut std::slice::Iter<'a, String>, flag: &str) -> Result<&'a str, String> {
    match it.next() {
        Some(v) if !v.starts_with("--") => Ok(v),
        _ => Err(format!("„{flag}“ braucht einen Wert.")),
    }
}

fn number(what: &str, text: &str, range: RangeInclusive<u64>) -> Result<u64, String> {
    match text.parse::<u64>() {
        Ok(n) if range.contains(&n) => Ok(n),
        _ => Err(format!("{what}: „{text}“ ist keine ganze Zahl von {} bis {}.", range.start(), range.end())),
    }
}

fn unknown_value(flag: &str, value: &str) -> String {
    format!("{flag}: „{value}“ gibt es nicht.")
}

fn say(msg: &str) {
    println!("{msg}");
    let _ = std::io::stdout().flush();
    crate::log::log(&format!("[selftest] {msg}"));
}

fn trigger(engine: &Engine, use_hotkey: bool, action: Action) {
    if use_hotkey {
        let vk = if action == Action::Clip { VK_F24 } else { VK_F23 };
        if !crate::winutil::press_virtual_key(vk) {
            say("SendInput fehlgeschlagen.");
        }
    } else if action == Action::Clip {
        engine.request_clip();
    } else {
        engine.toggle_recording();
    }
}

/// Wartet, bis eine neue Datei gespeichert wurde (oder ein Fehler gemeldet wird).
fn wait_saved(engine: &Engine, counter_before: u64, since: Instant) -> Result<ClipInfo, String> {
    loop {
        let st = engine.status();
        if st.saved_counter > counter_before {
            if let Some(c) = st.recent.first() {
                return Ok(c.clone());
            }
        }
        if let (Some((false, msg)), Some(at)) = (&st.message, st.message_at) {
            if at > since {
                return Err(msg.clone());
            }
        }
        if since.elapsed() > Duration::from_secs(90) {
            return Err("Kein Ergebnis nach 90 s.".into());
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn report(what: &str, started: Instant, result: &Result<ClipInfo, String>) -> bool {
    match result {
        Ok(c) => {
            say(&format!("{what} gespeichert nach {:.2} s: {}", started.elapsed().as_secs_f64(), c.path.display()));
            say(&format!("Länge: {:?} s, Größe: {} Bytes", c.seconds, c.bytes));
            true
        }
        Err(e) => {
            say(&format!("{what} FEHLGESCHLAGEN: {e}"));
            false
        }
    }
}

/// Zeigt vor dem Start, was wirklich getestet wird; so fällt auf, wenn ein Teil fehlt.
fn describe(s: &Settings, record_secs: u64, record: Option<u64>, use_hotkey: bool) {
    say(&format!(
        "Selbsttest: {record_secs} s aufnehmen, dann einen Clip von {} s speichern nach {}",
        s.clip_seconds,
        s.output_dir.display()
    ));
    say(&match record {
        Some(rec) => format!("Normale Aufnahme: {rec} s"),
        None => "Normale Aufnahme: keine (ohne --record)".to_string(),
    });
    say(if use_hotkey {
        "Auslöser: simulierte Tasten (F23 Aufnahme, F24 Clip)"
    } else {
        "Auslöser: direkt, ohne Tasten"
    });
    let screen = match crate::winutil::display_size(s.monitor) {
        Some((w, h)) => format!("{w}x{h}"),
        None => "Größe unbekannt".to_string(),
    };
    say(&format!(
        "Bildschirm {} ({screen}), Encoder {:?}, Auflösung {:?}, {} FPS, Qualität {:?}, PC-Sound {}",
        s.monitor,
        s.encoder,
        s.resolution,
        s.fps,
        s.quality,
        if s.record_audio { "an" } else { "aus" }
    ));
    if !crate::winutil::input_desktop_accessible() {
        say("Achtung: Der Desktop ist gerade gesperrt oder eine UAC-Abfrage ist offen, so lange geht keine Aufnahme.");
    }
}

pub fn run(args: &[String]) -> i32 {
    let opts = match parse_args(args) {
        Ok(opts) => opts,
        Err(e) => {
            say(&e);
            say(USAGE);
            return 2;
        }
    };
    let Options { record_secs, manual_secs: record, use_hotkey, settings: mut s } = opts;
    s.beep = false;
    s.sanitize();

    let buffer_root = config::buffer_root().with_file_name("RustClip-selftest");
    crate::log::init(buffer_root.join("selftest.log"));
    describe(&s, record_secs, record, use_hotkey);
    let engine = Engine::new(s.clone(), buffer_root);
    engine.cleanup_stale_buffers();
    engine.boot();

    // Warten, bis wirklich aufgenommen wird.
    let t0 = Instant::now();
    let mut last_state = None;
    loop {
        let st = engine.status();
        if last_state.as_ref() != Some(&st.state) {
            say(&format!("[{:>5.1}s] Zustand: {:?}", t0.elapsed().as_secs_f64(), st.state));
            last_state = Some(st.state.clone());
        }
        match st.state {
            RecState::Recording => break,
            RecState::Error(_) => {
                engine.shutdown();
                return 1;
            }
            _ => {}
        }
        if t0.elapsed() > Duration::from_secs(40) {
            say("Zeitüberschreitung beim Start.");
            engine.shutdown();
            return 1;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let st = engine.status();
    say(&format!(
        "Encoder: {:?} (verfügbar: {:?}), {} FPS, {} kbit/s",
        st.encoder, st.available, s.fps, st.video_kbps
    ));

    let _hotkeys = use_hotkey.then(|| {
        let e: Arc<Engine> = engine.clone();
        Hotkeys::start(
            Binding::parse("F24").ok().flatten(),
            Binding::parse("F23").ok().flatten(),
            move |action| match action {
                Action::Clip => e.request_clip(),
                Action::Record => e.toggle_recording(),
            },
        )
    });
    thread::sleep(Duration::from_millis(200));

    let mut all_ok = true;
    let mut waited = 0;
    if let Some(rec) = record {
        say(&format!("Starte normale Aufnahme ({}) …", if use_hotkey { "F23 simuliert" } else { "direkt" }));
        let t_start = Instant::now();
        trigger(&engine, use_hotkey, Action::Record);
        while engine.status().recording_since.is_none() && t_start.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(20));
        }
        if engine.status().recording_since.is_none() {
            say("Aufnahme wurde NICHT gestartet.");
            all_ok = false;
        } else {
            say(&format!("Aufnahme läuft (nach {:.2} s). Warte {rec} s …", t_start.elapsed().as_secs_f64()));
            thread::sleep(Duration::from_secs(rec));
            waited += rec;
            let before = engine.status().saved_counter;
            let t_stop = Instant::now();
            trigger(&engine, use_hotkey, Action::Record);
            all_ok &= report("Aufnahme", t_stop, &wait_saved(&engine, before, t_stop));
        }
    }

    let rest = record_secs.saturating_sub(waited);
    say(&format!("Nehme noch {rest} s auf …"));
    thread::sleep(Duration::from_secs(rest));
    let st = engine.status();
    say(&format!("Puffer: {} s, Ton-Hinweis: {:?}", st.buffered_secs, st.audio_note));

    say(&format!("Clip ({}) …", if use_hotkey { "F24 simuliert" } else { "direkt" }));
    let before = engine.status().saved_counter;
    let t1 = Instant::now();
    trigger(&engine, use_hotkey, Action::Clip);
    all_ok &= report("Clip", t1, &wait_saved(&engine, before, t1));

    engine.shutdown();
    if all_ok { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Nur das Lesen der Befehlszeile: run() selbst würde den echten Bildschirm aufnehmen.
    fn parse(list: &[&str]) -> Result<Options, String> {
        parse_args(&list.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn befehlszeile_wie_im_beispiel() {
        let o = parse(&["20", "10", r"C:\Temp\clips", "--hotkey", "--record", "6"]).unwrap();
        assert_eq!((o.record_secs, o.manual_secs, o.use_hotkey), (20, Some(6), true));
        assert_eq!(o.settings.clip_seconds, 10);
        assert_eq!(o.settings.output_dir, PathBuf::from(r"C:\Temp\clips"));
        assert!(o.settings.record_audio);
        assert_eq!(o.settings.encoder, EncoderChoice::Auto);

        // Optionen dürfen auch vor und zwischen den drei Angaben stehen.
        let list = ["--no-audio", "--encoder", "nvidia", "30", "--res", "720", "15", "out", "--fps", "144"];
        let o = parse(&[&list[..], &["--quality", "ultra"]].concat()).unwrap();
        assert_eq!((o.record_secs, o.manual_secs, o.use_hotkey), (30, None, false));
        let s = &o.settings;
        assert_eq!((s.clip_seconds, s.fps, s.record_audio), (15, 144, false));
        assert_eq!((s.encoder, s.resolution, s.quality), (EncoderChoice::Nvidia, Resolution::P720, Quality::Ultra));
        assert_eq!(s.output_dir, PathBuf::from("out"));
        let o = parse(&["5", "5", "x", "--encoder", "auto", "--res", "native", "--quality", "low", "--fps", "10"]);
        let s = o.unwrap().settings;
        assert_eq!((s.encoder, s.resolution), (EncoderChoice::Auto, Resolution::Native));
        assert_eq!((s.quality, s.fps), (Quality::Low, 10));
    }

    #[test]
    fn falsche_befehlszeile_ist_ein_fehler() {
        let bad: &[&[&str]] = &[
            &[],
            &["20", "10"],
            &["20", "10", "out", "noch_einer"],
            &["20", "10", "out", "--record"],
            &["20", "10", "out", "--record", "6s"],
            &["20", "10", "out", "--record", "--no-audio"],
            &["20", "10", "out", "--record", "0"],
            &["20", "10", "out", "--encoder", "nvdia"],
            &["20", "10", "out", "--res", "1440"],
            &["20", "10", "out", "--quality", "best"],
            &["20", "10", "out", "--fps"],
            &["20", "10", "out", "--fps", "5"],
            &["20", "10", "out", "--fps", "300"],
            &["20", "10", "out", "--verbose"],
            &["--hotkeys", "20", "10", "out"],
            &["zwanzig", "10", "out"],
            &["0", "10", "out"],
            &["20", "2", "out"],
            &["20", "-10", "out"],
            &["20", "10", ""],
            &["20", "10", "  "],
        ];
        for list in bad {
            assert!(parse(list).is_err(), "{list:?}");
        }
    }
}
