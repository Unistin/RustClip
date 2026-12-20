//! Einstellungen: was der Nutzer vor dem Clippen festlegt, plus Speicherorte.

use crate::hotkey::Binding;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Länge eines Puffer-Segments in Sekunden. Clips werden aus ganzen Segmenten zusammengesetzt.
pub const SEGMENT_SECS: u32 = 2;
pub const MIN_CLIP_SECS: u32 = 5;
pub const MAX_CLIP_SECS: u32 = 60 * 60;
pub const MIN_FPS: u32 = 10;
pub const MAX_FPS: u32 = 240;
pub const FPS_PRESETS: [u32; 6] = [30, 60, 120, 144, 165, 240];
pub const CLIP_PRESETS: [u32; 7] = [15, 30, 60, 120, 300, 600, 1200];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Quality {
    Low,
    Medium,
    High,
    Ultra,
}

impl Quality {
    pub const ALL: [Quality; 4] = [Quality::Low, Quality::Medium, Quality::High, Quality::Ultra];

    /// Video-Bitrate in kbit/s für 1080p mit 60 FPS. Für andere Bildraten und Auflösungen
    /// wird sie mit [`video_kbps`] angepasst.
    pub fn base_kbps(self) -> u32 {
        match self {
            Quality::Low => 6_000,
            Quality::Medium => 12_000,
            Quality::High => 20_000,
            Quality::Ultra => 35_000,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Quality::Low => "Niedrig",
            Quality::Medium => "Mittel",
            Quality::High => "Hoch",
            Quality::Ultra => "Sehr hoch",
        }
    }
}

/// Tatsächliche Video-Bitrate: mehr Bilder pro Sekunde oder mehr Pixel brauchen mehr Daten,
/// aber nicht linear (aufeinanderfolgende Bilder ähneln sich), daher die Wurzel bei den FPS.
pub fn video_kbps(quality: Quality, fps: u32, height: u32) -> u32 {
    let fps_factor = (fps as f64 / 60.0).sqrt().clamp(0.7, 2.0);
    let res_factor = (height as f64 / 1080.0).clamp(0.5, 2.0);
    ((quality.base_kbps() as f64 * fps_factor * res_factor).round() as u32).clamp(2_000, 150_000)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Resolution {
    Native,
    P1080,
    P720,
}

impl Resolution {
    pub const ALL: [Resolution; 3] = [Resolution::Native, Resolution::P1080, Resolution::P720];

    pub fn max_height(self) -> Option<u32> {
        match self {
            Resolution::Native => None,
            Resolution::P1080 => Some(1080),
            Resolution::P720 => Some(720),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Resolution::Native => "Bildschirm-Auflösung (empfohlen, alles auf der GPU)",
            Resolution::P1080 => "Höchstens 1080p (verkleinert per CPU)",
            Resolution::P720 => "Höchstens 720p (verkleinert per CPU)",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EncoderChoice {
    Auto,
    Nvidia,
    Amd,
    Intel,
    Cpu,
}

impl EncoderChoice {
    pub const ALL: [EncoderChoice; 5] = [
        EncoderChoice::Auto,
        EncoderChoice::Nvidia,
        EncoderChoice::Amd,
        EncoderChoice::Intel,
        EncoderChoice::Cpu,
    ];

    pub fn label(self) -> &'static str {
        match self {
            EncoderChoice::Auto => "Automatisch (beste verfügbare GPU)",
            EncoderChoice::Nvidia => "NVIDIA NVENC",
            EncoderChoice::Amd => "AMD AMF",
            EncoderChoice::Intel => "Intel Quick Sync",
            EncoderChoice::Cpu => "CPU (x264, braucht viel Leistung)",
        }
    }
}

/// Welcher Ton kommt, wenn ein Clip oder eine Aufnahme gespeichert ist.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipSound {
    /// RustClips eigener Ton (Standard).
    #[default]
    RustClip,
    /// Eine selbst gewählte Datei. Abgespielt wird ihre umgewandelte Kopie (`custom_sound_path`).
    Custom,
    /// Die Windows-Systemtöne.
    Windows,
}

impl ClipSound {
    pub const ALL: [ClipSound; 3] = [ClipSound::RustClip, ClipSound::Custom, ClipSound::Windows];

    pub fn label(self) -> &'static str {
        match self {
            ClipSound::RustClip => "RustClip-Sound",
            ClipSound::Custom => "Eigener Sound",
            ClipSound::Windows => "Windows-Ton",
        }
    }
}

/// Welcher Ton in Clips und Aufnahmen landet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioSource {
    /// Alles, was aus den Lautsprechern kommt (Standard).
    #[default]
    All,
    /// Nur das Spiel: das Programm im Vordergrund, ein Vollbild-Programm hat Vorrang
    /// (siehe `gametarget`). Discord, Musik und Sprachchats bleiben draußen.
    Game,
}

impl AudioSource {
    pub const ALL: [AudioSource; 2] = [AudioSource::All, AudioSource::Game];

    pub fn label(self) -> &'static str {
        match self {
            AudioSource::All => "Alles, was du hörst",
            AudioSource::Game => "Nur das Spiel (ohne Discord, Musik und Sprachchats)",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Wie viele Sekunden vor dem Tastendruck im Clip landen.
    pub clip_seconds: u32,
    pub quality: Quality,
    pub resolution: Resolution,
    pub fps: u32,
    pub encoder: EncoderChoice,
    /// PC-Sound (alles, was aus den Lautsprechern kommt) mit aufnehmen.
    pub record_audio: bool,
    /// Welcher PC-Sound: alles oder nur das Spiel.
    pub audio_source: AudioSource,
    pub output_dir: PathBuf,
    /// Taste oder Maustaste zum Clippen, z. B. "F8", "Alt+F10", "Mouse4". Leer = keine.
    #[serde(alias = "hotkey")]
    pub clip_hotkey: String,
    /// Taste zum Starten/Stoppen einer normalen Aufnahme. Leer = keine.
    pub record_hotkey: String,
    /// Bildschirm-Nummer für die Aufnahme (0 = erster Bildschirm).
    pub monitor: u32,
    /// Töne beim Speichern, beim Start einer Aufnahme und bei Fehlern.
    pub beep: bool,
    /// Welcher Ton beim Speichern kommt: RustClips eigener, ein eigener Sound oder der von Windows.
    pub clip_sound: ClipSound,
    /// Dateiname des eigenen Sounds, nur zur Anzeige. Abgespielt wird seine umgewandelte Kopie
    /// (`custom_sound_path`), damit es auch klappt, wenn das Original verschoben wird.
    pub custom_sound_name: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            clip_seconds: 120,
            quality: Quality::High,
            resolution: Resolution::Native,
            fps: 60,
            encoder: EncoderChoice::Auto,
            record_audio: true,
            audio_source: AudioSource::All,
            output_dir: default_output_dir(),
            clip_hotkey: "F8".to_string(),
            record_hotkey: "F9".to_string(),
            monitor: 0,
            beep: true,
            clip_sound: ClipSound::RustClip,
            custom_sound_name: String::new(),
        }
    }
}

impl Settings {
    /// Diese Einstellungen gehen an FFmpeg; ändern sie sich, muss die Aufnahme neu starten.
    pub fn needs_restart(&self, other: &Settings) -> bool {
        self.quality != other.quality
            || self.resolution != other.resolution
            || self.fps != other.fps
            || self.encoder != other.encoder
            || self.record_audio != other.record_audio
            || (self.record_audio && self.audio_source != other.audio_source)
            || self.monitor != other.monitor
    }

    pub fn sanitize(&mut self) {
        self.clip_seconds = self.clip_seconds.clamp(MIN_CLIP_SECS, MAX_CLIP_SECS);
        self.fps = self.fps.clamp(MIN_FPS, MAX_FPS);
        if self.output_dir.as_os_str().is_empty() {
            self.output_dir = default_output_dir();
        }
        // Relative Pfade (von Hand eingetragen) fest machen: FFmpeg läuft in einem anderen Ordner.
        if self.output_dir.is_relative() {
            if let Ok(abs) = std::path::absolute(&self.output_dir) {
                self.output_dir = abs;
            }
        }
        // Unlesbare Hotkeys (z. B. von Hand falsch eingetragen) auf den Standard zurücksetzen.
        let clip_bad = Binding::parse(&self.clip_hotkey).is_err();
        if clip_bad {
            self.clip_hotkey = "F8".to_string();
        }
        let record_bad = Binding::parse(&self.record_hotkey).is_err();
        if record_bad {
            self.record_hotkey = "F9".to_string();
        }
        // Zweimal dieselbe Taste: Dann löst nur „Clip speichern“ aus, die Aufnahme nie. Deshalb
        // bleibt die gerade zurückgesetzte Taste leer (sonst die Aufnahme-Taste). Im Fenster steht
        // dort dann „kein Hotkey“, man sieht also, dass sie neu festgelegt werden muss.
        let clip = Binding::parse(&self.clip_hotkey).ok().flatten();
        if clip.is_some() && clip == Binding::parse(&self.record_hotkey).ok().flatten() {
            if clip_bad && !record_bad {
                self.clip_hotkey.clear();
            } else {
                self.record_hotkey.clear();
            }
        }
    }
}

pub fn default_output_dir() -> PathBuf {
    dirs::download_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join("Downloads")))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Entwickler-/Testmodus: Ist RUSTCLIP_HOME gesetzt, liegen Einstellungen, Puffer und
/// Vorschaubilder dort, und es darf eine zweite Instanz laufen.
pub fn dev_home() -> Option<PathBuf> {
    std::env::var_os("RUSTCLIP_HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
}

pub fn config_dir() -> PathBuf {
    if let Some(home) = dev_home() {
        return home;
    }
    dirs::config_dir().unwrap_or_else(std::env::temp_dir).join("RustClip")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

/// Die umgewandelte Kopie des eigenen Clip-Sounds (kurze WAV-Datei).
pub fn custom_sound_path() -> PathBuf {
    config_dir().join("sounds").join("eigener-sound.wav")
}

/// Hier liegt der Ringpuffer (kurze .ts-Segmente). Wird beim Beenden aufgeräumt.
pub fn buffer_root() -> PathBuf {
    if let Some(home) = dev_home() {
        return home.join("buffer");
    }
    std::env::temp_dir().join("RustClip")
}

/// Zwischenspeicher für die Vorschaubilder der Clip-Galerie.
pub fn thumbs_dir() -> PathBuf {
    if let Some(home) = dev_home() {
        return home.join("thumbs");
    }
    dirs::cache_dir().unwrap_or_else(std::env::temp_dir).join("RustClip").join("thumbs")
}

/// Hierhin kommt eine config.toml, die sich nicht lesen ließ, bevor sie überschrieben wird.
fn broken_path() -> PathBuf {
    config_dir().join("config.broken.toml")
}

/// Ließ sich eine vorhandene config.toml beim Start weder lesen noch sichern (z. B. weil ein
/// anderes Programm sie gesperrt hatte), holt [`save`] die Sicherung vor dem Überschreiben nach.
static BACKUP_PENDING: AtomicBool = AtomicBool::new(false);

pub fn load() -> Settings {
    let (mut settings, backup_pending) = load_from(&config_path(), &broken_path());
    BACKUP_PENDING.store(backup_pending, Ordering::SeqCst);
    let (clip, record) = (settings.clip_hotkey.clone(), settings.record_hotkey.clone());
    settings.sanitize();
    log_hotkey_change("clip_hotkey", &clip, &settings.clip_hotkey);
    log_hotkey_change("record_hotkey", &record, &settings.record_hotkey);
    settings
}

/// Hat `sanitize` einen Hotkey aus der config.toml ersetzt oder geleert, steht das im Logfile.
fn log_hotkey_change(name: &str, old: &str, new: &str) {
    if old != new {
        let now = if new.is_empty() { "jetzt kein Hotkey".to_string() } else { format!("jetzt „{new}“") };
        crate::log::log(&format!("config.toml: {name} „{old}“ ist ungültig oder doppelt belegt, {now}"));
    }
}

/// Liest die Einstellungen aus `path`. Fehlt die Datei, gelten still die Standardwerte. Lässt sie
/// sich nicht lesen oder nicht verstehen, gelten auch die Standardwerte, die Datei wird dann aber
/// nach `backup` kopiert und das Logfile sagt, warum: Sonst würde das nächste Speichern die
/// Einstellungen ohne jede Spur überschreiben. Der zweite Wert ist `true`, wenn diese Kopie
/// nicht geklappt hat und vor dem Überschreiben nachgeholt werden muss.
fn load_from(path: &Path, backup: &Path) -> (Settings, bool) {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return (Settings::default(), false),
        Err(e) => {
            // Z. B. gesperrt. Dann klappt meist auch das Kopieren nicht; `save` versucht es erneut.
            let saved = fs::copy(path, backup).is_ok();
            let note = if saved {
                format!("Kopie: {}", backup.display())
            } else {
                "Kopie folgt vor dem nächsten Speichern".to_string()
            };
            crate::log::log(&format!("{} nicht lesbar ({e}), nutze Standardwerte ({note})", path.display()));
            return (Settings::default(), !saved);
        }
    };
    match parse_settings(&bytes) {
        Ok(settings) => (settings, false),
        Err(why) => {
            // Kaputte Datei sichern, bevor sie beim nächsten Speichern überschrieben wird.
            let saved = fs::write(backup, &bytes);
            let note = match &saved {
                Ok(()) => format!("Kopie: {}", backup.display()),
                Err(e) => format!("Kopie nach {} fehlgeschlagen: {e}", backup.display()),
            };
            crate::log::log(&format!("{} unlesbar, nutze Standardwerte ({note}): {why}", path.display()));
            (Settings::default(), saved.is_err())
        }
    }
}

fn parse_settings(bytes: &[u8]) -> Result<Settings, String> {
    toml::from_str(&decode_text(bytes)?).map_err(|e| e.to_string())
}

/// Text der config.toml: UTF-8 (mit oder ohne BOM) oder UTF-16 mit BOM. UTF-16LE entsteht z. B.,
/// wenn man die Datei in Windows PowerShell 5.1 mit `Out-File` oder `>` schreibt.
fn decode_text(bytes: &[u8]) -> Result<String, String> {
    fn utf16(rest: &[u8], unit: fn([u8; 2]) -> u16) -> Result<String, String> {
        if rest.len() % 2 != 0 {
            return Err("UTF-16 mit ungerader Byte-Zahl".to_string());
        }
        let units: Vec<u16> = rest.chunks_exact(2).map(|c| unit([c[0], c[1]])).collect();
        String::from_utf16(&units).map_err(|e| format!("kein gültiges UTF-16 ({e})"))
    }
    if let Some(rest) = bytes.strip_prefix(b"\xFF\xFE") {
        return utf16(rest, u16::from_le_bytes);
    }
    if let Some(rest) = bytes.strip_prefix(b"\xFE\xFF") {
        return utf16(rest, u16::from_be_bytes);
    }
    let rest = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    String::from_utf8(rest.to_vec())
        .map_err(|e| format!("kein gültiges UTF-8, z. B. Umlaute als ANSI gespeichert ({e})"))
}

pub fn save(settings: &Settings) -> Result<(), String> {
    fs::create_dir_all(config_dir()).map_err(|e| e.to_string())?;
    if BACKUP_PENDING.load(Ordering::SeqCst) {
        backup_before_overwrite(&config_path(), &broken_path())?;
        BACKUP_PENDING.store(false, Ordering::SeqCst);
    }
    write_settings(&config_path(), settings)
}

/// Sichert eine beim Start unlesbare config.toml, bevor [`save`] sie ersetzt. Ist sie noch
/// immer nicht lesbar, wird sie auch nicht überschrieben.
fn backup_before_overwrite(path: &Path, backup: &Path) -> Result<(), String> {
    match fs::copy(path, backup) {
        Ok(_) => {
            crate::log::log(&format!("{} gesichert als {}", path.display(), backup.display()));
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{} ist nicht lesbar ({e}) und wird deshalb nicht überschrieben", path.display())),
    }
}

/// Erst vollständig in eine Temp-Datei schreiben und auf die Platte bringen (sync_all), dann
/// ersetzen. Das Umbenennen hält NTFS sofort fest, den Inhalt aber erst später: Ohne sync_all
/// könnte config.toml nach einem Absturz oder Stromausfall kurz nach dem Speichern nur Nullen
/// enthalten. So steht darin immer entweder die alte oder die neue Fassung.
fn write_settings(path: &Path, settings: &Settings) -> Result<(), String> {
    let text = toml::to_string_pretty(settings).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("toml.tmp");
    let mut file = fs::File::create(&tmp).map_err(|e| e.to_string())?;
    file.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    drop(file);
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_sound_alt_und_neu() {
        // Ältere Einstellungen kennen das Feld nicht: Dann gilt RustClips eigener Ton.
        let old: Settings = toml::from_str("beep = true\nhotkey = \"7\"\n").unwrap();
        assert_eq!((old.clip_sound, old.custom_sound_name.as_str()), (ClipSound::RustClip, ""));
        let mut s = Settings::default();
        s.clip_sound = ClipSound::Custom;
        s.custom_sound_name = "Airhorn (laut).mp3".into();
        let back: Settings = toml::from_str(&toml::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
        // Der Ton geht nicht an FFmpeg: Ein Wechsel startet die Aufnahme nicht neu.
        assert!(!s.needs_restart(&Settings { clip_sound: ClipSound::Windows, ..s.clone() }));
    }

    #[test]
    fn nur_spielton_alt_und_neu() {
        // Alte config.toml ohne die Einstellung: wie bisher der ganze PC-Sound.
        let old: Settings = toml::from_str("record_audio = true\n").unwrap();
        assert_eq!(old.audio_source, AudioSource::All);
        let game = Settings { audio_source: AudioSource::Game, ..old.clone() };
        let back: Settings = toml::from_str(&toml::to_string(&game).unwrap()).unwrap();
        assert_eq!(back.audio_source, AudioSource::Game);
        // Der Ton-Thread läuft mit der Aufnahme: Ein Wechsel startet sie neu, aber nur mit Ton.
        assert!(old.needs_restart(&game));
        let silent = Settings { record_audio: false, ..old.clone() };
        assert!(!silent.needs_restart(&Settings { audio_source: AudioSource::Game, ..silent.clone() }));
    }

    #[test]
    fn old_config_with_hotkey_field_still_loads() {
        let s: Settings = toml::from_str("clip_seconds = 600\nhotkey = \"M\"\nfps = 60\n").unwrap();
        assert_eq!(s.clip_hotkey, "M");
        assert_eq!(s.record_hotkey, "F9");
        assert_eq!(s.clip_seconds, 600);
    }

    #[test]
    fn bitrate_scales_with_fps_and_height() {
        assert_eq!(video_kbps(Quality::High, 60, 1080), 20_000);
        assert_eq!(video_kbps(Quality::High, 240, 1080), 40_000);
        assert_eq!(video_kbps(Quality::High, 30, 1080), 14_142);
        assert_eq!(video_kbps(Quality::High, 60, 2160), 40_000);
    }

    /// Frischer, leerer Ordner im Temp-Verzeichnis.
    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rustclip_test_{}_{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn utf16(text: &str, bom: [u8; 2], unit: fn(u16) -> [u8; 2]) -> Vec<u8> {
        let mut bytes = bom.to_vec();
        bytes.extend(text.encode_utf16().flat_map(unit));
        bytes
    }

    #[test]
    fn config_in_utf8_mit_bom_und_utf16_wird_gelesen() {
        let text = "clip_seconds = 30\nclip_hotkey = \"F7\"\noutput_dir = 'D:\\Spiele für YouTube'\n";
        let variants = [
            ("UTF-8", text.as_bytes().to_vec()),
            ("UTF-8 mit BOM", [b"\xEF\xBB\xBF".as_slice(), text.as_bytes()].concat()),
            ("UTF-16LE (PowerShell 5.1)", utf16(text, [0xFF, 0xFE], u16::to_le_bytes)),
            ("UTF-16BE", utf16(text, [0xFE, 0xFF], u16::to_be_bytes)),
        ];
        for (what, bytes) in variants {
            let s = parse_settings(&bytes).unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(s.clip_seconds, 30, "{what}");
            assert_eq!(s.clip_hotkey, "F7", "{what}");
            assert_eq!(s.output_dir, PathBuf::from("D:\\Spiele für YouTube"), "{what}");
        }
    }

    #[test]
    fn kaputte_config_wird_erkannt() {
        let broken: [&[u8]; 6] = [
            b"output_dir = 'D:\\Spiele f\xFCr YouTube'\n", // ANSI-Umlaut, kein UTF-8
            &[0; 64],                                      // nur Nullen (Absturz direkt nach dem Speichern)
            &[0xFF, 0xFE, 0x6D, 0x00, 0x6F],               // UTF-16 mit halbem Zeichen am Ende
            &[0xFF, 0xFE, 0x00, 0xD8],                     // UTF-16 mit ungepaartem Surrogat
            b"clip_seconds = = 3\n",                       // kein TOML
            &[0x93, 0x17, 0xC3, 0x28, 0xA0, 0xA1],         // Datenmüll
        ];
        for bytes in broken {
            assert!(parse_settings(bytes).is_err(), "{bytes:?}");
        }
    }

    #[test]
    fn unlesbare_config_wird_gesichert() {
        let dir = test_dir("config_load");
        let path = dir.join("config.toml");
        let backup = dir.join("config.broken.toml");

        // Fehlt die Datei: still die Standardwerte, keine Kopie.
        assert_eq!(load_from(&path, &backup), (Settings::default(), false));
        assert!(!backup.exists());

        // UTF-16LE wird gelesen, keine Kopie nötig.
        fs::write(&path, utf16("monitor = 1\n", [0xFF, 0xFE], u16::to_le_bytes)).unwrap();
        assert_eq!(load_from(&path, &backup).0.monitor, 1);
        assert!(!backup.exists());

        // Nicht zu entziffern: Standardwerte, Kopie mit genau denselben Bytes.
        let junk = b"monitor = 1\noutput_dir = 'D:\\f\xFCr'\n";
        fs::write(&path, junk).unwrap();
        assert_eq!(load_from(&path, &backup), (Settings::default(), false));
        assert_eq!(fs::read(&backup).unwrap(), junk);

        // Nicht lesbar (hier ein Ordner namens config.toml): Die Kopie steht noch aus, und solange
        // sie nicht klappt, darf die Datei nicht überschrieben werden.
        fs::remove_file(&path).unwrap();
        fs::remove_file(&backup).unwrap();
        fs::create_dir(&path).unwrap();
        assert_eq!(load_from(&path, &backup), (Settings::default(), true));
        assert!(backup_before_overwrite(&path, &backup).is_err());
        fs::remove_dir(&path).unwrap();
        fs::write(&path, b"fps = 30\n").unwrap();
        assert!(backup_before_overwrite(&path, &backup).is_ok());
        assert_eq!(fs::read(&backup).unwrap(), b"fps = 30\n");
        fs::remove_file(&path).unwrap();
        assert!(backup_before_overwrite(&path, &backup).is_ok(), "nichts zu sichern");

        // Speichern und wieder lesen ergibt dieselben Einstellungen, ohne Temp-Datei.
        let s = Settings { clip_seconds: 90, monitor: 2, clip_hotkey: "Mouse4".into(), ..Settings::default() };
        write_settings(&path, &s).unwrap();
        assert_eq!(load_from(&path, &backup), (s, false));
        assert!(!path.with_extension("toml.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_verhindert_doppelte_hotkeys() {
        let fixed = |clip: &str, record: &str| {
            let mut s = Settings { clip_hotkey: clip.into(), record_hotkey: record.into(), ..Settings::default() };
            s.sanitize();
            (s.clip_hotkey, s.record_hotkey)
        };
        let pair = |clip: &str, record: &str| (clip.to_string(), record.to_string());
        // Aufnahme-Taste unlesbar, ihr Standard F9 ist aber schon die Clip-Taste: bleibt leer.
        assert_eq!(fixed("F9", "Mouse6"), pair("F9", ""));
        // Clip-Taste unlesbar, ihr Standard F8 ist schon die Aufnahme-Taste: bleibt leer.
        assert_eq!(fixed("Mouse6", "F8"), pair("", "F8"));
        assert_eq!(fixed("x+y", "Mouse6"), pair("F8", "F9"));
        // Zweimal dieselbe Taste (auch anders geschrieben): Die Aufnahme-Taste wird frei.
        assert_eq!(fixed("Ctrl+F8", "strg + f8"), pair("Ctrl+F8", ""));
        assert_eq!(fixed("F8", "F8"), pair("F8", ""));
        // Gleiche Haupttaste mit anderen Zusatztasten ist erlaubt, ebenso zweimal „keiner“.
        assert_eq!(fixed("F8", "Ctrl+F8"), pair("F8", "Ctrl+F8"));
        assert_eq!(fixed("", ""), pair("", ""));
        assert_eq!(fixed("F8", "F9"), pair("F8", "F9"));
    }
}
