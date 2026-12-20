//! Clips kürzen: Anfang und Ende wählen, der Ausschnitt wird eine neue Datei neben dem Original.
//!
//! Zwei Arten zu schneiden:
//! - Schnell: Video- und Tondaten werden nur kopiert. Das dauert Sekundenbruchteile und kostet
//!   keine Qualität. Anfangen kann der Ausschnitt dabei nur an einem Schlüsselbild (bei
//!   RustClip-Videos alle 2 Sekunden), das Ende ist bildgenau (außer bei Videos mit B-Bildern aus
//!   anderen Programmen: Kopiert endet der Ausschnitt dort in Dateireihenfolge).
//! - Genau: Der Ausschnitt wird neu kodiert (mit dem Encoder der Aufnahme, ersatzweise x264) und
//!   beginnt genau beim gewählten Bild. Liegt der Start am Anfang oder auf einem Schlüsselbild,
//!   wird trotzdem nur kopiert (bei Videos mit B-Bildern nur, wenn er bis zum Ende reicht).
//!
//! Dazu kommen die Vorschaubilder für den Editor (ein Einzelbild, ein Filmstreifen). Alles läuft
//! über FFmpeg und ffprobe als eigene, ans Programm gebundene Prozesse.
//!
//! Zeiten sind Sekunden ab Dateianfang (`start_time` des Containers), so wie `-ss` sie versteht.

use crate::ffmpeg::{self, Encoder};
use crate::log::log;
use crate::winutil::{self, ProcessTree};
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::{GetProcessIoCounters, IO_COUNTERS};

/// Kürzer als das darf ein gekürzter Clip nicht werden (Sekunden).
pub const MIN_LEN: f64 = 0.5;
/// Anhang an den Namen des gekürzten Clips: `Clip_…_gekürzt.mp4`, `Clip_…_gekürzt_2.mp4` …
const SUFFIX: &str = "_gekürzt";
/// Endung der Zwischendatei, solange FFmpeg schreibt. Die Galerie und das Aufräumen beim Start
/// (das nur `.part.mp4` kennt) lassen sie in Ruhe.
const TMP_EXT: &str = "mp4.tmp";
/// Kommt FFmpeg so lange nicht weiter, wird abgebrochen. Als Fortschritt zählt eine neue Zeit im
/// Ausschnitt und auch, dass FFmpeg weiter liest: Sind alle Bilder geschrieben, schreibt es die
/// Datei für schnelles Abspielen noch einmal um (+faststart). Dabei meldet es keine Zeiten mehr,
/// liest aber die ganze Datei, bei großen Dateien auf langsamen Platten minutenlang. Auch ein
/// FFmpeg, das nur ausgebremst wird (ein Spiel lastet alle Kerne aus), liest alle paar Sekunden
/// ein Stück weiter (gemessen: Pausen bis gut 20 s).
const STALL: Duration = Duration::from_secs(60);
/// Kommt so lange keine Fortschrittsmeldung mehr (sonst alle halbe Sekunde) und liest FFmpeg
/// seitdem mindestens [`FINISHING_READ`] Bytes, ist es mit allen Bildern durch und schreibt die
/// Datei fertig (siehe [`is_finishing`]).
const FINISHING_AFTER: Duration = Duration::from_secs(2);
const FINISHING_READ: u64 = 16 << 20;
/// Fehlertexte von [`capture`]: zu lange gebraucht, abgebrochen.
const TOO_SLOW: &str = "dauert zu lange";
const STOPPED: &str = "abgebrochen";
/// Ton beim genauen Schnitt: wie bei der Aufnahme.
const AUDIO_BITRATE: &str = "192k";
/// Fehlertext, wenn der Nutzer abbricht.
pub const CANCELLED: &str = "Abgebrochen.";

/// Was der Editor über ein Video wissen muss.
#[derive(Clone, Debug, PartialEq)]
pub struct Media {
    /// Gesamtlänge in Sekunden.
    pub duration: f64,
    /// Startzeiten aller Videobilder, aufsteigend (nie leer).
    pub frames: Vec<f64>,
    /// Davon die Schlüsselbilder: Nur dort kann ohne Neukodieren angefangen werden (nie leer).
    pub keyframes: Vec<f64>,
    pub fps: f64,
    pub width: u32,
    pub height: u32,
    pub has_audio: bool,
    /// Video-Bitrate in kbit/s, für das Neukodieren.
    pub video_kbps: u32,
    /// Die Bilder liegen in der Datei nicht in Anzeigereihenfolge (B-Bilder; RustClip selbst macht
    /// keine). Kopiert endet ein Ausschnitt dann nicht genau beim gewählten Bild.
    pub b_frames: bool,
}

/// Schnell (nur kopieren) oder genau (neu kodieren).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Fast,
    Exact,
}

/// Wie ein Ausschnitt geschnitten wird (siehe [`Media::plan`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    /// `-ss` vor der Eingabe; `None`: ab Dateianfang.
    pub seek: Option<f64>,
    /// `-t`; `None`: bis zum Dateiende.
    pub length: Option<f64>,
    /// Neu kodieren (genauer Start) statt nur kopieren.
    pub encode: bool,
    /// Wo der Ausschnitt anfängt und aufhört.
    pub from: f64,
    pub to: f64,
}

impl Media {
    /// Halbe Bilddauer: So nah müssen zwei Zeiten beieinander liegen, um als gleich zu gelten.
    fn tol(&self) -> f64 {
        0.5 / self.fps
    }

    /// Typischer Abstand der Schlüsselbilder (für „alle 2 s“).
    pub fn keyframe_interval(&self) -> Option<f64> {
        let mut gaps: Vec<f64> = self.keyframes.windows(2).map(|w| w[1] - w[0]).collect();
        gaps.sort_by(f64::total_cmp);
        gaps.get(gaps.len() / 2).copied()
    }

    /// Wo ein Ausschnitt, der bei `start` beginnen soll, wirklich anfängt (Zeit seines ersten
    /// Bilds): schnell am Schlüsselbild davor, genau beim ersten Bild ab `start`.
    pub fn cut_start(&self, start: f64, mode: Mode) -> f64 {
        let first = self.frames[0];
        if start <= first + self.tol() {
            return first;
        }
        match mode {
            Mode::Fast => {
                let i = self.keyframes.partition_point(|&k| k <= start + self.tol());
                if i == 0 { first } else { self.keyframes[i - 1].max(first) }
            }
            Mode::Exact => {
                let i = self.frames.partition_point(|&f| f < start - self.tol());
                self.frames.get(i).copied().unwrap_or(self.frames[self.frames.len() - 1])
            }
        }
    }

    /// Das letzte Bild, das vor `end` anfängt: das letzte Bild des Ausschnitts.
    pub fn last_frame_before(&self, end: f64) -> f64 {
        let i = self.frames.partition_point(|&f| f < end - self.tol());
        self.frames[i.saturating_sub(1)]
    }

    /// Wohin `-ss` zeigen muss, damit genau das Bild bei `frame` das erste ist.
    pub fn seek_for(&self, frame: f64) -> f64 {
        (frame - 0.25 / self.fps).max(0.0)
    }

    /// Nächstes Bild bzw. Schlüsselbild zu `t` (beim Ziehen eines Griffs).
    pub fn snap_start(&self, t: f64, mode: Mode) -> f64 {
        let s = match mode {
            Mode::Fast => nearest(&self.keyframes, t),
            Mode::Exact => nearest(&self.frames, t),
        };
        if s <= self.frames[0] + self.tol() { 0.0 } else { s }
    }

    /// Ende auf eine Bildgrenze legen: den Anfang eines Bilds (es gehört nicht mehr dazu) oder
    /// das Dateiende.
    pub fn snap_end(&self, t: f64) -> f64 {
        let f = nearest(&self.frames, t);
        if (self.duration - t).abs() <= (f - t).abs() || f <= self.frames[0] { self.duration } else { f }
    }

    /// Start ein Schlüsselbild (schnell) bzw. ein Bild (genau) weiter oder zurück.
    pub fn step_start(&self, t: f64, mode: Mode, forward: bool) -> f64 {
        let list = match mode {
            Mode::Fast => &self.keyframes,
            Mode::Exact => &self.frames,
        };
        let tol = self.tol();
        let s = if forward {
            // „Vom Anfang“ (0) heißt ab dem ersten Bild. Das liegt bei Clips mit Ton oft knapp
            // hinter 0 (21 ms); ohne das fände der Schritt nur dieses erste Bild wieder.
            let t = t.max(self.frames[0]);
            let i = list.partition_point(|&x| x <= t + tol);
            list.get(i).copied().unwrap_or(t)
        } else {
            let i = list.partition_point(|&x| x < t - tol);
            if i == 0 { 0.0 } else { list[i - 1] }
        };
        if s <= self.frames[0] + tol { 0.0 } else { s }
    }

    /// Für den großen Schritt (mit Umschalt) im schnellen Modus: das Schlüsselbild, das `t` am
    /// nächsten liegt, bei Gleichstand das in Schrittrichtung. So heben sich ein Schritt vor und
    /// einer zurück wieder auf.
    pub fn key_near(&self, t: f64, forward: bool) -> f64 {
        let tol = self.tol();
        let i = self.keyframes.partition_point(|&k| k < t);
        let k = match (i.checked_sub(1).map(|j| self.keyframes[j]), self.keyframes.get(i).copied()) {
            (Some(a), Some(b)) if ((t - a) - (b - t)).abs() <= tol => {
                if forward {
                    b
                } else {
                    a
                }
            }
            (Some(a), Some(b)) => {
                if t - a < b - t {
                    a
                } else {
                    b
                }
            }
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => t,
        };
        if k <= self.frames[0] + tol { 0.0 } else { k }
    }

    /// Ende ein Bild weiter oder zurück.
    pub fn step_end(&self, t: f64, forward: bool) -> f64 {
        let tol = self.tol();
        if forward {
            let i = self.frames.partition_point(|&x| x <= t + tol);
            self.frames.get(i).copied().unwrap_or(self.duration)
        } else {
            let i = self.frames.partition_point(|&x| x < t - tol);
            if i <= 1 { t } else { self.frames[i - 1] }
        }
    }

    /// Wie geschnitten wird. `None`, wenn nichts abgeschnitten würde oder weniger als
    /// [`MIN_LEN`] übrig bliebe.
    pub fn plan(&self, start: f64, end: f64, mode: Mode) -> Option<Plan> {
        let tol = self.tol();
        let end = end.min(self.duration);
        let from = self.cut_start(start, mode);
        let from_begin = from <= self.frames[0] + tol;
        let to_end = end >= self.duration - tol;
        let from_shown = if from_begin { 0.0 } else { from };
        if (from_begin && to_end) || end - from_shown < MIN_LEN - tol {
            return None;
        }
        let on_key = self.keyframes.iter().any(|&k| (k - from).abs() <= tol);
        // Kopieren geht ab dem Anfang oder einem Schlüsselbild. Mit B-Bildern endet ein kopierter
        // Ausschnitt aber in Dateireihenfolge, nicht genau beim gewählten Bild (außer am
        // Dateiende): Bildgenau heißt dann neu kodieren.
        let encode = !(from_begin || on_key) || (mode == Mode::Exact && self.b_frames && !to_end);
        let seek = if from_begin {
            None
        } else if encode {
            Some(self.seek_for(from))
        } else {
            // Knapp hinter dem Schlüsselbild suchen: FFmpeg springt dann sicher genau auf dieses
            // (bei exakt seiner Zeit könnte eine Rundung auf das Schlüsselbild davor führen).
            Some(from + tol)
        };
        // Mit -ss gehören die Bilder vor `seek + t` dazu, also alle vor `end`. Eine Viertel-Bilddauer
        // Abstand: -t wird auf Mikrosekunden gerundet, genau auf der Grenze käme beim Neu-Kodieren
        // sonst das Bild bei `end` noch mit.
        let length = (!to_end).then(|| end - seek.unwrap_or(0.0) - tol / 2.0);
        Some(Plan { seek, length, encode, from: from_shown, to: if to_end { self.duration } else { end } })
    }
}

/// Der nächstgelegene Wert in einer aufsteigenden Liste.
fn nearest(list: &[f64], t: f64) -> f64 {
    let i = list.partition_point(|&x| x < t);
    match (i.checked_sub(1).map(|j| list[j]), list.get(i).copied()) {
        (Some(a), Some(b)) => {
            if t - a <= b - t {
                a
            } else {
                b
            }
        }
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => t,
    }
}

// ---------- Video lesen ----------

/// Liest Länge, Bildrate und alle Bildzeiten (samt Schlüsselbildern) eines Videos. `cancel`
/// beendet ffprobe vorzeitig (der Editor ging zu).
pub fn probe(ffprobe: &Path, file: &Path, cancel: &AtomicBool) -> Result<Media, String> {
    let entries = "format=duration,start_time,bit_rate:stream=codec_type,width,height,avg_frame_rate,r_frame_rate,bit_rate";
    let info = capture(
        ffmpeg::command(ffprobe).args(["-v", "error", "-show_entries", entries]).arg(file),
        Duration::from_secs(30),
        cancel,
    )
    .map_err(|e| format!("Das Video lässt sich nicht lesen ({e})."))?;
    let info = String::from_utf8_lossy(&info).into_owned();
    let bytes = std::fs::metadata(file).map(|m| m.len()).unwrap_or(0);
    let packets = match quick_packets(ffprobe, file, &info, cancel) {
        Ok(packets) => packets,
        Err(_) if cancel.load(Ordering::Relaxed) => return Err(STOPPED.into()),
        Err(why) => {
            log(&format!("Kürzen: Bildzeiten über ffprobe ({why})"));
            // ffprobe liest dafür die ganze Datei, auf langsamen Platten bei langen Aufnahmen
            // Minuten: 3 Minuten plus 20 Sekunden je Gigabyte.
            let text = capture(
                ffmpeg::command(ffprobe)
                    .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "packet=pts_time,flags", "-of", "csv=p=0"])
                    .arg(file),
                Duration::from_secs(180 + bytes / 50_000_000),
                cancel,
            )
            .map_err(|e| format!("Die Bilder des Videos lassen sich nicht lesen ({e})."))?;
            parse_packets(&String::from_utf8_lossy(&text))
        }
    };
    build_media(&info, packets, bytes)
}

/// Bildzeiten (pts_time) und Schlüsselbild-Merkmal, in der Reihenfolge der Datei.
type Packets = Vec<(f64, bool)>;

/// Die Bildzeiten aus dem Inhaltsverzeichnis der MP4-Datei (siehe [`crate::mp4`]): Millisekunden
/// statt Minuten bei langen Aufnahmen. Geprüft an Stichproben von ffprobe am Anfang, in der Mitte
/// und am Ende (dafür liest ffprobe nur ein paar Bilder); bei der kleinsten Abweichung `Err`.
fn quick_packets(ffprobe: &Path, file: &Path, info: &str, cancel: &AtomicBool) -> Result<Packets, String> {
    let samples = crate::mp4::video_samples(file)?;
    let duration = info
        .lines()
        .filter_map(|l| l.trim().strip_prefix("duration="))
        .filter_map(|d| d.parse::<f64>().ok())
        .find(|d| d.is_finite() && *d > 0.0)
        // Ohne Längenangabe: die Zeit des letzten Bilds (sonst läse die Stichprobe „Ende“ alles).
        .unwrap_or_else(|| samples.iter().map(|s| s.time).fold(0.0, f64::max));
    let intervals = format!("%+#40,{:.3}%+#40,{:.3}%", duration / 2.0, (duration - 3.0).max(0.0));
    let text = capture(
        ffmpeg::command(ffprobe)
            .args(["-v", "error", "-select_streams", "v:0", "-read_intervals", &intervals])
            .args(["-show_entries", "packet=pts_time,flags", "-of", "csv=p=0"])
            .arg(file),
        Duration::from_secs(30),
        cancel,
    )
    .map_err(|e| format!("Stichproben: {e}"))?;
    let packets: Vec<(f64, String)> = String::from_utf8_lossy(&text)
        .lines()
        .filter_map(|l| l.trim().split_once(','))
        .map(|(t, flags)| (t.parse::<f64>().unwrap_or(f64::NAN), flags.to_string()))
        .collect();
    let samples: Packets = samples.into_iter().map(|s| (s.time, s.key)).collect();
    check_samples(&samples, &packets)?;
    Ok(samples)
}

/// Passen die Stichproben von ffprobe (Zeit, Merkmale) genau zu den gelesenen Bildzeiten? Die
/// erste muss das erste Bild sein, die letzte das letzte, und dazwischen folgen sie Bild für
/// Bild aufeinander, bis auf die zwei Sprünge zur Mitte und zum Ende (auf ein Schlüsselbild,
/// bei kurzen Videos auch zurück).
fn check_samples(samples: &Packets, packets: &[(f64, String)]) -> Result<(), String> {
    if packets.len() < samples.len().min(40) {
        return Err(format!("nur {} Stichproben", packets.len()));
    }
    let mut by_time: Vec<(f64, usize)> = samples.iter().enumerate().map(|(i, s)| (s.0, i)).collect();
    by_time.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut previous: Option<usize> = None;
    let mut jumps = 0;
    for (t, flags) in packets {
        if !t.is_finite() || flags.contains('D') {
            return Err(format!("Stichprobe {t} {flags}"));
        }
        let at = by_time.partition_point(|s| s.0 < t - 2e-6);
        let Some(&(time, index)) = by_time.get(at).filter(|s| (s.0 - t).abs() <= 2e-6) else {
            return Err(format!("Bild bei {t} fehlt"));
        };
        if samples[index].1 != flags.contains('K') {
            return Err(format!("Schlüsselbild bei {time} weicht ab"));
        }
        match previous {
            None if index != 0 => return Err("erstes Bild weicht ab".into()),
            Some(p) if index != p + 1 => {
                jumps += 1;
                if jumps > 2 || !samples[index].1 {
                    return Err(format!("Reihenfolge weicht ab bei {t}"));
                }
            }
            _ => {}
        }
        previous = Some(index);
    }
    if previous != Some(samples.len() - 1) {
        return Err("letztes Bild weicht ab".into());
    }
    Ok(())
}

/// Liest die CSV-Ausgabe von ffprobe (`pts_time,flags` je Zeile).
fn parse_packets(text: &str) -> Packets {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.trim().split(',');
            let t = parts.next()?.parse::<f64>().ok().filter(|t| t.is_finite())?;
            Some((t, parts.next().is_some_and(|flags| flags.contains('K'))))
        })
        .collect()
}

/// Wertet die Ausgaben von [`probe`] aus.
#[cfg(test)]
fn parse_media(info: &str, packets: &str, bytes: u64) -> Result<Media, String> {
    build_media(info, parse_packets(packets), bytes)
}

fn build_media(info: &str, packets: Packets, bytes: u64) -> Result<Media, String> {
    let mut sections: Vec<(String, HashMap<String, String>)> = Vec::new();
    for line in info.lines().map(str::trim) {
        if line.starts_with("[/") {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            sections.push((name.to_string(), HashMap::new()));
        } else if let (Some((k, v)), Some((_, map))) = (line.split_once('='), sections.last_mut()) {
            map.insert(k.to_string(), v.to_string());
        }
    }
    let num = |m: &HashMap<String, String>, k: &str| m.get(k).and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite());
    let stream = |kind: &str| {
        sections
            .iter()
            .find(|(name, m)| name == "STREAM" && m.get("codec_type").map(String::as_str) == Some(kind))
            .map(|(_, m)| m)
    };
    let video = stream("video").ok_or("Das Video hat keine Bildspur.")?;
    let audio = stream("audio");
    let format = sections.iter().find(|(name, _)| name == "FORMAT").map(|(_, m)| m);
    let origin = format.and_then(|f| num(f, "start_time")).unwrap_or(0.0);

    // In Dateireihenfolge rückwärts laufende Zeiten: B-Bilder.
    let b_frames = packets.windows(2).any(|w| w[1].0 < w[0].0 - 1e-6);
    let (mut frames, mut keyframes) = (Vec::with_capacity(packets.len()), Vec::new());
    for (t, key) in packets {
        frames.push(t - origin);
        if key {
            keyframes.push(t - origin);
        }
    }
    if frames.is_empty() {
        return Err("Im Video wurden keine Bilder gefunden.".into());
    }
    for list in [&mut frames, &mut keyframes] {
        list.sort_by(f64::total_cmp);
        list.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    }
    if keyframes.is_empty() {
        keyframes.push(frames[0]);
    }
    let gap = {
        let mut gaps: Vec<f64> = frames.windows(2).map(|w| w[1] - w[0]).filter(|g| *g > 0.0).collect();
        gaps.sort_by(f64::total_cmp);
        gaps.get(gaps.len() / 2).copied()
    };
    let fps = rate(video.get("avg_frame_rate"))
        .or_else(|| rate(video.get("r_frame_rate")))
        .or_else(|| gap.map(|g| 1.0 / g))
        .unwrap_or(60.0)
        .clamp(1.0, 1000.0);
    let last = frames[frames.len() - 1];
    let duration = format.and_then(|f| num(f, "duration")).filter(|d| *d > 0.0).unwrap_or(0.0).max(last + 1.0 / fps);
    let audio_bps = audio.and_then(|a| num(a, "bit_rate")).unwrap_or(0.0);
    let kbps = num(video, "bit_rate")
        .or_else(|| format.and_then(|f| num(f, "bit_rate")).map(|b| b - audio_bps))
        .or_else(|| (bytes > 0).then(|| bytes as f64 * 8.0 / duration - audio_bps))
        .map(|bps| bps / 1000.0)
        .unwrap_or(8000.0)
        .clamp(500.0, 200_000.0);
    Ok(Media {
        duration,
        frames,
        keyframes,
        fps,
        width: num(video, "width").unwrap_or(0.0) as u32,
        height: num(video, "height").unwrap_or(0.0) as u32,
        has_audio: audio.is_some(),
        video_kbps: kbps.round() as u32,
        b_frames,
    })
}

/// "60/1" -> 60.0; Unsinn, 0/0 und Werte außerhalb 1..1000 -> None.
fn rate(text: Option<&String>) -> Option<f64> {
    let (n, d) = text?.split_once('/')?;
    let (n, d) = (n.trim().parse::<f64>().ok()?, d.trim().parse::<f64>().ok()?);
    (d > 0.0).then(|| n / d).filter(|r| (1.0..=1000.0).contains(r))
}

// ---------- Vorschaubilder ----------

/// Das Bild, das bei `at` beginnt (siehe [`Media::seek_for`]), als PNG, `width` Pixel breit.
pub fn frame_png(ffmpeg_exe: &Path, file: &Path, at: f64, width: u32, cancel: &AtomicBool) -> Option<Vec<u8>> {
    let png = capture(
        ffmpeg::command(ffmpeg_exe)
            .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-ss", &secs(at), "-i"])
            .arg(file)
            .args(["-map", "0:v:0", "-an", "-sn", "-dn", "-frames:v", "1"])
            .args(["-vf", &format!("scale={width}:-2:flags=bicubic"), "-f", "image2pipe", "-c:v", "png", "pipe:1"]),
        Duration::from_secs(20),
        cancel,
    )
    .ok()?;
    png.starts_with(b"\x89PNG").then_some(png)
}

/// Filmstreifen für die Zeitleiste: `count` Bilder (je `tile_w` x `tile_h`, zugeschnitten)
/// gleichmäßig über das Video verteilt, nebeneinander in einem PNG. Dekodiert werden nur die
/// Schlüsselbilder, das geht auch bei langen Aufnahmen schnell.
pub fn filmstrip_png(
    ffmpeg_exe: &Path,
    file: &Path,
    duration: f64,
    count: u32,
    tile_w: u32,
    tile_h: u32,
    cancel: &AtomicBool,
) -> Option<Vec<u8>> {
    let duration = duration.max(0.1);
    // Das letzte Schlüsselbild liegt meist vor der letzten Stelle des Streifens: Ohne Auffüllen
    // (das letzte Bild wiederholen) blieben die letzten Felder schwarz.
    let pad = (duration / f64::from(count.max(1)) + 10.0).min(duration);
    let rest = format!(
        "fps={count}/{duration:.3},scale={tile_w}:{tile_h}:force_original_aspect_ratio=increase,crop={tile_w}:{tile_h},tile={count}x1"
    );
    match filmstrip(ffmpeg_exe, file, &format!("tpad=stop_mode=clone:stop_duration={pad:.3},{rest}"), cancel) {
        Ok(png) => Some(png),
        // Zu lange gebraucht oder abgebrochen: Ein zweiter Versuch ginge genauso aus.
        Err(e) if e == TOO_SLOW || e == STOPPED => None,
        // Ohne bekannte Bildrate kann tpad nicht auffüllen: dann eben ohne.
        Err(_) => filmstrip(ffmpeg_exe, file, &rest, cancel).ok(),
    }
}

fn filmstrip(ffmpeg_exe: &Path, file: &Path, filter: &str, cancel: &AtomicBool) -> Result<Vec<u8>, String> {
    let mut cmd = ffmpeg::command(ffmpeg_exe);
    // -discard: Der MP4-Leser überspringt alle anderen Bilder, statt sie von der Platte zu
    // lesen (bei langen Aufnahmen Gigabytes); -skip_frame für andere Formate.
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-skip_frame", "nokey", "-discard:v", "nokey", "-i"])
        .arg(file)
        .args(["-map", "0:v:0", "-an", "-sn", "-dn", "-vf", filter, "-frames:v", "1"])
        .args(["-f", "image2pipe", "-c:v", "png", "pipe:1"]);
    // Gelesen werden nur die Schlüsselbilder, auf einer Festplatte heißt das aber einmal Suchen je
    // Schlüsselbild: 2 Minuten plus 10 Sekunden je Gigabyte.
    let bytes = std::fs::metadata(file).map(|m| m.len()).unwrap_or(0);
    // Mit niedriger Priorität: Läuft nebenbei ein Spiel, bleibt es flüssig.
    let png = capture_as(&mut cmd, true, Duration::from_secs(120 + bytes / 100_000_000), cancel)?;
    if png.starts_with(b"\x89PNG") { Ok(png) } else { Err("kein Bild".into()) }
}

// ---------- Schneiden ----------

/// Fortschritt eines laufenden Schnitts und der Wunsch, ihn abzubrechen.
#[derive(Default)]
pub struct Progress {
    /// 0 bis 1000 (Promille).
    pub permille: AtomicU32,
    pub cancel: AtomicBool,
    /// Alle Bilder sind durch, FFmpeg schreibt die Datei nur noch fertig (meldet dabei keinen
    /// Fortschritt mehr): Der Editor zeigt dann „Wird fertig geschrieben …“.
    pub finishing: AtomicBool,
    /// Wie weit FFmpeg im Ausschnitt ist, in Mikrosekunden. Daran erkennt [`wait_cut`], ob es
    /// weitergeht: Ein Promille sind bei langen Ausschnitten viele Sekunden.
    out_us: AtomicU64,
    /// Wie viele Fortschrittsmeldungen bisher kamen (FFmpeg schickt alle halbe Sekunde eine,
    /// solange es Bilder verarbeitet).
    reports: AtomicU64,
}

impl Progress {
    /// Vor jedem Versuch (auch dem zweiten mit x264) wieder bei null anfangen.
    fn restart(&self) {
        self.permille.store(0, Ordering::Relaxed);
        self.finishing.store(false, Ordering::Relaxed);
        self.out_us.store(0, Ordering::Relaxed);
        self.reports.store(0, Ordering::Relaxed);
    }
}

/// Alles, was ein Schnitt braucht. Er läuft in einem eigenen Thread.
#[derive(Clone, Debug)]
pub struct CutJob {
    pub ffmpeg: PathBuf,
    pub ffprobe: Option<PathBuf>,
    pub source: PathBuf,
    pub plan: Plan,
    pub fps: f64,
    pub video_kbps: u32,
    /// Encoder für den genauen Schnitt: der der Aufnahme. Klappt er nicht, kommt x264.
    pub encoder: Encoder,
}

/// Schneidet den Ausschnitt in eine neue Datei neben dem Original und gibt deren Pfad zurück.
/// Geschrieben wird erst in eine Zwischendatei, umbenannt erst, wenn das Ergebnis geprüft ist.
pub fn cut(job: &CutJob, progress: &Progress) -> Result<PathBuf, String> {
    let dir = job.source.parent().ok_or("Kein Ordner zum Speichern.")?;
    remove_stale_tmp(dir);
    let target = trimmed_path(&job.source);
    let tmp = tmp_path(&target);
    let mut encoders = vec![job.encoder];
    if job.plan.encode && job.encoder != Encoder::X264 {
        encoders.push(Encoder::X264);
    }
    let mut result = Err(String::new());
    for encoder in encoders {
        progress.restart();
        match run_cut(job, encoder, &tmp, progress) {
            Ok(()) => {
                result = Ok(());
                break;
            }
            Err(failure) => {
                let _ = std::fs::remove_file(&tmp);
                // Mit x264 nur dann noch einmal, wenn es am Encoder liegen kann: nicht nach einem
                // Abbruch, nicht beim Kopieren und nicht, wenn nur das Fertigschreiben hing.
                let again = failure.retry && job.plan.encode;
                if again {
                    log(&format!("Kürzen mit {} ging nicht ({})", encoder.label(), failure.text));
                }
                result = Err(failure.text);
                if !again {
                    break;
                }
            }
        }
    }
    result?;
    // Prüfen: Lässt sich das Ergebnis lesen und ist es ungefähr so lang wie gewollt?
    if let Some(ffprobe) = &job.ffprobe {
        let want = job.plan.to - job.plan.from;
        match duration_of(ffprobe, &tmp, &progress.cancel) {
            Some(got) if (got - want).abs() <= 0.5 + want * 0.03 => {}
            _ if progress.cancel.load(Ordering::Relaxed) => {}
            got => {
                let _ = std::fs::remove_file(&tmp);
                let got = got.map_or("unlesbar".to_string(), |g| format!("{g:.1} s statt {want:.1} s"));
                return Err(format!("Das Ergebnis ist fehlerhaft ({got}) und wurde verworfen."));
            }
        }
    }
    // Während der Prüfung abgebrochen: nicht mehr speichern.
    if progress.cancel.load(Ordering::Relaxed) {
        let _ = std::fs::remove_file(&tmp);
        return Err(CANCELLED.into());
    }
    // Ist der Name inzwischen vergeben (z. B. zweiter Schnitt gleichzeitig), den nächsten nehmen.
    let target = if target.exists() { trimmed_path(&job.source) } else { target };
    if let Err(e) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("Die Datei ließ sich nicht speichern: {e}"));
    }
    progress.permille.store(1000, Ordering::Relaxed);
    Ok(target)
}

/// Länge einer Datei laut ffprobe, für die Prüfung nach dem Schnitt: höchstens 30 Sekunden lang,
/// an das Programm gebunden und abbrechbar.
fn duration_of(ffprobe: &Path, file: &Path, cancel: &AtomicBool) -> Option<f64> {
    let out = capture(
        ffmpeg::command(ffprobe).args(["-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1"]).arg(file),
        Duration::from_secs(30),
        cancel,
    )
    .ok()?;
    String::from_utf8_lossy(&out).trim().parse().ok()
}

/// Warum ein FFmpeg-Lauf nicht klappte.
struct Failure {
    text: String,
    /// Lohnt ein zweiter Versuch mit x264?
    retry: bool,
}

/// Ein FFmpeg-Lauf für den Schnitt, mit Fortschritt, Abbruch und Hänger-Erkennung.
fn run_cut(job: &CutJob, encoder: Encoder, tmp: &Path, progress: &Progress) -> Result<(), Failure> {
    let total = (job.plan.to - job.plan.from).max(0.001);
    let mut cmd = ffmpeg::command(&job.ffmpeg);
    cmd.args(cut_args(job, encoder, tmp)).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // Niedrige Priorität: Läuft nebenbei ein Spiel, bleibt es flüssig.
    let (mut child, tree) =
        winutil::spawn_tree(&mut cmd, true).map_err(|e| Failure { text: format!("FFmpeg startet nicht: {e}"), retry: false })?;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    thread::scope(|s| {
        s.spawn(move || {
            let Some(out) = stdout else { return };
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if line.trim_start().starts_with("progress=") {
                    progress.reports.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(us) = out_time_us(&line) {
                    progress.out_us.fetch_max(us, Ordering::Relaxed);
                }
                if let Some(p) = progress_permille(&line, total) {
                    progress.permille.fetch_max(p, Ordering::Relaxed);
                }
            }
        });
        let errors = s.spawn(move || {
            let mut text = String::new();
            if let Some(mut pipe) = stderr {
                let _ = pipe.read_to_string(&mut text);
            }
            text
        });
        let waited = wait_cut(&mut child, tree.as_ref(), progress, STALL);
        let errors = errors.join().unwrap_or_default();
        let fail = |text: String, retry: bool| -> Result<(), Failure> { Err(Failure { text, retry }) };
        match waited {
            Waited::Exit(status) if status.success() => Ok(()),
            Waited::Exit(_) => fail(
                match last_line(&errors) {
                    Some(line) => format!("FFmpeg: {line}"),
                    None => "FFmpeg konnte den Ausschnitt nicht speichern.".into(),
                },
                true,
            ),
            Waited::Cancelled => fail(CANCELLED.into(), false),
            // Hing es erst beim Fertigschreiben, liegt es nicht am Encoder (eher an der Platte).
            Waited::Stalled if progress.finishing.load(Ordering::Relaxed) => {
                fail("FFmpeg wurde mit dem Speichern nicht fertig (eine Minute lang nichts gelesen).".into(), false)
            }
            Waited::Stalled => fail("FFmpeg kam eine Minute lang nicht weiter.".into(), true),
            Waited::Failed(e) => fail(e, true),
        }
    })
}

enum Waited {
    Exit(ExitStatus),
    Cancelled,
    /// [`STALL`] lang kam nichts voran.
    Stalled,
    Failed(String),
}

/// Wartet auf FFmpeg. Kommt es `stall` lang nicht voran, wird es beendet. `tree`: sein Job (siehe
/// [`winutil::spawn_tree`]): Damit zählt auch, was ein echtes FFmpeg hinter einem Starter liest,
/// und beendet wird auch das.
fn wait_cut(child: &mut Child, tree: Option<&ProcessTree>, progress: &Progress, stall: Duration) -> Waited {
    let stop = |child: &mut Child| {
        if let Some(tree) = tree {
            tree.kill();
        }
        let _ = child.kill();
        let _ = child.wait();
    };
    let reads = |child: &Child| tree.and_then(ProcessTree::read_bytes).or_else(|| read_bytes(child));
    // Fortschritt: eine neue Zeit, ein neues Promille oder weiter gelesene Bytes.
    let state = |child: &Child| (progress.out_us.load(Ordering::Relaxed), progress.permille.load(Ordering::Relaxed), reads(child));
    let mut last = state(child);
    let mut since = Instant::now();
    // Die letzte Fortschrittsmeldung: die wievielte, wann, und wie viel bis dahin gelesen war.
    let mut reports = (0, Instant::now(), last.2.unwrap_or(0));
    loop {
        if progress.cancel.load(Ordering::Relaxed) {
            stop(child);
            return Waited::Cancelled;
        }
        match child.try_wait() {
            Ok(Some(status)) => return Waited::Exit(status),
            Ok(None) => {}
            Err(e) => {
                stop(child);
                return Waited::Failed(format!("FFmpeg: {e}"));
            }
        }
        let now = state(child);
        if now != last {
            (last, since) = (now, Instant::now());
        } else if since.elapsed() > stall {
            stop(child);
            return Waited::Stalled;
        }
        let read = now.2.unwrap_or(0);
        let count = progress.reports.load(Ordering::Relaxed);
        if count != reports.0 {
            reports = (count, Instant::now(), read);
        }
        let finishing = is_finishing(count, reports.1.elapsed(), read.saturating_sub(reports.2));
        progress.finishing.store(finishing, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(40));
    }
}

/// Schreibt FFmpeg nur noch fertig? Ja, wenn nach mindestens einer Fortschrittsmeldung (`reports`)
/// seit `quiet` keine mehr kam (sonst alle halbe Sekunde), FFmpeg seitdem aber kräftig weiter
/// gelesen hat (`read`, in Bytes): Beim Fertigschreiben liest es seine eigene Ausgabe. Ein FFmpeg,
/// das nur ausgebremst wird (ein Spiel lastet alle Kerne aus) oder hängt, liest kaum etwas.
fn is_finishing(reports: u64, quiet: Duration, read: u64) -> bool {
    reports > 0 && quiet > FINISHING_AFTER && read >= FINISHING_READ
}

/// Wie viele Bytes der Prozess bisher gelesen hat: die Eingabe und, beim Fertigschreiben, seine
/// eigene Ausgabe. Schreiben zählt nicht mit, denn dazu gehören auch die Fortschrittsmeldungen,
/// die FFmpeg selbst dann schickt, wenn es hängt.
fn read_bytes(child: &Child) -> Option<u64> {
    use std::os::windows::io::AsRawHandle;
    let mut io = IO_COUNTERS::default();
    let ok = unsafe { GetProcessIoCounters(child.as_raw_handle() as _, &mut io) } != 0;
    ok.then_some(io.ReadTransferCount)
}

/// "out_time_us=2500000" (oder das gleichbedeutende, falsch benannte "out_time_ms=") -> 2 500 000.
fn out_time_us(line: &str) -> Option<u64> {
    let line = line.trim();
    let us = line.strip_prefix("out_time_us=").or_else(|| line.strip_prefix("out_time_ms="))?;
    us.parse::<i64>().ok().and_then(|v| u64::try_from(v).ok())
}

/// Liest eine Zeile von `-progress`: Fortschritt in Promille.
fn progress_permille(line: &str, total: f64) -> Option<u32> {
    if line.trim() == "progress=end" {
        return Some(1000);
    }
    let us = out_time_us(line)? as f64;
    Some(((us / 1e6 / total) * 1000.0).clamp(0.0, 999.0) as u32)
}

/// Die FFmpeg-Argumente für einen Schnitt.
fn cut_args(job: &CutJob, encoder: Encoder, out: &Path) -> Vec<OsString> {
    let strs = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();
    let mut a = strs(&["-hide_banner", "-nostdin", "-loglevel", "error", "-y"]);
    if let Some(seek) = job.plan.seek {
        a.extend(strs(&["-ss", &secs(seek)]));
    }
    a.push("-i".into());
    a.push(job.source.as_os_str().to_owned());
    if let Some(length) = job.plan.length {
        a.extend(strs(&["-t", &secs(length)]));
    }
    a.extend(strs(&["-map", "0:v:0", "-map", "0:a?", "-sn", "-dn"]));
    if job.plan.encode {
        a.extend(video_args(encoder, job.video_kbps, job.fps).iter().map(OsString::from));
        a.extend(strs(&["-c:a", "aac", "-b:a", AUDIO_BITRATE]));
    } else {
        a.extend(strs(&["-c", "copy", "-avoid_negative_ts", "make_zero"]));
    }
    a.extend(strs(&["-map_metadata", "0", "-movflags", "+faststart", "-progress", "pipe:1", "-nostats", "-f", "mp4"]));
    a.push(out.as_os_str().to_owned());
    a
}

/// Videoeinstellungen für den genauen Schnitt: dieselbe Bitrate wie das Original, alle
/// 2 Sekunden ein Schlüsselbild (dann lässt sich auch das Ergebnis wieder schnell kürzen).
fn video_args(encoder: Encoder, kbps: u32, fps: f64) -> Vec<String> {
    let codec: &[&str] = match encoder {
        Encoder::Nvenc => &["-c:v", "h264_nvenc", "-preset", "p5", "-rc", "vbr", "-bf", "0"],
        Encoder::Amf => &["-c:v", "h264_amf", "-quality", "quality", "-rc", "vbr_peak", "-bf", "0"],
        Encoder::Qsv => &["-c:v", "h264_qsv", "-preset", "medium", "-bf", "0"],
        // Ohne B-Bilder wie bei der Aufnahme: So lässt sich auch das Ergebnis bildgenau kopieren.
        Encoder::X264 => &["-c:v", "libx264", "-preset", "veryfast", "-bf", "0", "-pix_fmt", "yuv420p"],
    };
    let gop = ((fps * 2.0).round() as u32).max(1);
    let mut a: Vec<String> = codec.iter().map(|s| s.to_string()).collect();
    a.extend([
        "-b:v".to_string(),
        format!("{kbps}k"),
        "-maxrate".to_string(),
        format!("{}k", kbps.saturating_mul(3) / 2),
        "-bufsize".to_string(),
        format!("{}k", kbps.saturating_mul(2)),
        "-g".to_string(),
        gop.to_string(),
    ]);
    a
}

/// Name für den gekürzten Clip: `<Name>_gekürzt.mp4`, sonst `_gekürzt_2.mp4` … Ein schon
/// gekürzter Clip bekommt keinen zweiten Anhang, sondern die nächste Nummer.
pub fn trimmed_path(source: &Path) -> PathBuf {
    let dir = source.parent().unwrap_or(Path::new("."));
    let stem = source.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let base = strip_suffix(&stem);
    (1..)
        .map(|n| {
            let name = if n == 1 { format!("{base}{SUFFIX}.mp4") } else { format!("{base}{SUFFIX}_{n}.mp4") };
            dir.join(name)
        })
        .find(|p| !p.exists() && !tmp_path(p).exists())
        .expect("unendlich viele Namen")
}

/// Ist das ein mit RustClip gekürzter Clip („…_gekürzt.mp4“, „…_gekürzt_2.mp4“)?
pub fn is_trimmed(path: &Path) -> bool {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    strip_suffix(&stem).len() != stem.len()
}

/// "X_gekürzt" und "X_gekürzt_3" -> "X".
fn strip_suffix(stem: &str) -> &str {
    if let Some(i) = stem.rfind(SUFFIX) {
        let rest = &stem[i + SUFFIX.len()..];
        let numbered = rest.strip_prefix('_').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if rest.is_empty() || numbered {
            return &stem[..i];
        }
    }
    stem
}

fn tmp_path(target: &Path) -> PathBuf {
    target.with_extension(TMP_EXT)
}

/// Räumt Zwischendateien abgebrochener Schnitte weg (älter als eine Stunde, z. B. nach einem
/// Absturz mitten im Schneiden).
fn remove_stale_tmp(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let ext = format!(".{TMP_EXT}");
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.ends_with(&ext) || !name.contains(SUFFIX) {
            continue;
        }
        let age = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        if age.is_some_and(|a| a > Duration::from_secs(3600)) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

// ---------- Hilfen ----------

/// Startet `cmd`, sammelt stdout (und stderr für Fehlermeldungen) und wartet höchstens `timeout`.
/// Wird `cancel` gesetzt, endet der Prozess sofort.
fn capture(cmd: &mut Command, timeout: Duration, cancel: &AtomicBool) -> Result<Vec<u8>, String> {
    capture_as(cmd, false, timeout, cancel)
}

/// Wie [`capture`], mit `low_priority` unter normaler Priorität.
fn capture_as(cmd: &mut Command, low_priority: bool, timeout: Duration, cancel: &AtomicBool) -> Result<Vec<u8>, String> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let (mut child, tree) = winutil::spawn_tree(cmd, low_priority).map_err(|e| format!("startet nicht: {e}"))?;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    thread::scope(|s| {
        // Beide Ausgaben nebenher lesen, sonst bleibt der Prozess an einer vollen Pipe hängen.
        let out = s.spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = stdout {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        });
        let err = s.spawn(move || {
            let mut text = String::new();
            if let Some(mut pipe) = stderr {
                let _ = pipe.read_to_string(&mut text);
            }
            text
        });
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if cancel.load(Ordering::Relaxed) => break Err(STOPPED),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                _ => break Err(TOO_SLOW),
            }
        };
        if status.is_err() {
            // Den ganzen Baum: Ein echtes FFmpeg hinter einem Starter hielte sonst die Ausgaben
            // offen, und das Warten auf sie hinge.
            if let Some(tree) = &tree {
                tree.kill();
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        let (out, err) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
        match status {
            Ok(status) if status.success() => Ok(out),
            Ok(_) => Err(last_line(&err).unwrap_or("unbekannter Fehler").to_string()),
            Err(why) => Err(why.to_string()),
        }
    })
}

fn last_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).filter(|l| !l.is_empty()).last()
}

/// Sekunden für FFmpeg: immer mit Punkt, auf die Mikrosekunde.
fn secs(t: f64) -> String {
    format!("{:.6}", t.max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ein Video wie von RustClip: `fps` Bilder pro Sekunde ab `offset`, alle `gop` Sekunden
    /// ein Schlüsselbild.
    fn media(duration: f64, fps: f64, gop: f64, offset: f64) -> Media {
        let n = ((duration - offset) * fps).floor() as usize;
        let frames: Vec<f64> = (0..n).map(|i| offset + i as f64 / fps).collect();
        let per_gop = (gop * fps).round() as usize;
        let keyframes = frames.iter().step_by(per_gop).copied().collect();
        Media { duration, frames, keyframes, fps, width: 1920, height: 1080, has_audio: true, video_kbps: 20_000, b_frames: false }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn erkennt_das_fertigschreiben() {
        let (s1, s3) = (Duration::from_secs(1), Duration::from_secs(3));
        // Noch keine Meldung: Es hat noch gar nicht richtig angefangen.
        assert!(!is_finishing(0, s3, 1 << 30));
        // Die letzte Meldung ist frisch.
        assert!(!is_finishing(5, s1, 1 << 30));
        // Lange keine Meldung, aber kaum gelesen: ausgebremst oder hängt, nicht fertig.
        assert!(!is_finishing(5, s3, 32 << 10));
        assert!(!is_finishing(5, s3, FINISHING_READ - 1));
        // Lange keine Meldung und kräftig gelesen: schreibt fertig.
        assert!(is_finishing(5, s3, FINISHING_READ));
    }

    #[test]
    fn liest_ffprobe_ausgaben() {
        // So sieht es bei einem RustClip-Clip aus (Bild beginnt 21 ms nach dem Ton).
        let info = "[STREAM]\ncodec_type=video\nwidth=1920\nheight=1080\navg_frame_rate=60/1\nr_frame_rate=60/1\n\
                    bit_rate=20032832\n[/STREAM]\n[STREAM]\ncodec_type=audio\navg_frame_rate=0/0\nbit_rate=191981\n\
                    [/STREAM]\n[FORMAT]\nstart_time=0.000000\nduration=6.032000\nbit_rate=20223278\n[/FORMAT]\n";
        let packets: String = (0..360)
            .map(|i| format!("{:.6},{}\r\n", 0.021333 + i as f64 / 60.0, if i % 120 == 0 { "K__" } else { "___" }))
            .collect();
        let m = parse_media(info, &format!("{packets}N/A,K__\n"), 15_000_000).unwrap();
        assert_eq!((m.width, m.height, m.has_audio, m.video_kbps), (1920, 1080, true, 20_033));
        assert!(close(m.fps, 60.0) && close(m.duration, 6.032));
        assert_eq!(m.frames.len(), 360);
        assert_eq!(m.keyframes.len(), 3);
        assert!(close(m.keyframes[1], 2.021333));
        assert!(close(m.keyframe_interval().unwrap(), 2.0));

        // Ohne Bitrate und Bildrate: aus Dateigröße und Bildabständen geschätzt.
        let bare = "[STREAM]\ncodec_type=video\navg_frame_rate=0/0\nr_frame_rate=0/0\nbit_rate=N/A\n[/STREAM]\n";
        let m = parse_media(bare, "0.0,K\n0.04,_\n0.08,_\n0.12,K\n", 100_000).unwrap();
        assert!(close(m.fps, 25.0) && !m.has_audio);
        assert!(close(m.duration, 0.16));
        assert_eq!(m.video_kbps, 5000);

        assert!(parse_media("[STREAM]\ncodec_type=audio\n[/STREAM]\n", "", 0).is_err());
        assert!(parse_media(bare, "", 0).is_err());
    }

    #[test]
    fn schneller_schnitt_beginnt_am_schluesselbild() {
        let m = media(60.0, 60.0, 2.0, 0.0);
        let p = m.plan(10.7, 15.5, Mode::Fast).unwrap();
        assert!(!p.encode);
        assert!(close(p.from, 10.0) && close(p.to, 15.5));
        let seek = p.seek.unwrap();
        assert!(seek > 10.0 && seek < 10.0 + 1.0 / 60.0, "{seek}");
        let stop = seek + p.length.unwrap();
        assert!(stop < 15.5 && stop > 15.5 - 0.5 / 60.0, "{stop}");
        // Liegt der Start auf einem Schlüsselbild, beginnt es genau dort.
        assert!(close(m.plan(12.0, 20.0, Mode::Fast).unwrap().from, 12.0));
        // Vom Anfang: kein -ss. Bis zum Ende: kein -t.
        let p = m.plan(0.3, 20.0, Mode::Fast).unwrap();
        assert_eq!(p.seek, None);
        assert!(close(p.length.unwrap(), 20.0 - 0.25 / 60.0));
        let p = m.plan(30.0, 60.0, Mode::Fast).unwrap();
        assert_eq!(p.length, None);
        assert!(close(p.to, 60.0));
    }

    #[test]
    fn genauer_schnitt_kodiert_nur_wenn_noetig() {
        let m = media(60.0, 60.0, 2.0, 0.021333);
        let p = m.plan(10.5, 14.0, Mode::Exact).unwrap();
        assert!(p.encode);
        // Das erste Bild ab 10,5 s beginnt bei 10,504667 (Bilder ab 0,021333 im 1/60-Raster).
        assert!(close(p.from, 0.021333 + 629.0 / 60.0), "{}", p.from);
        let seek = p.seek.unwrap();
        assert!(seek < p.from && seek > p.from - 0.5 / 60.0);
        // Auf einem Schlüsselbild oder ab dem Anfang: nur kopieren.
        assert!(!m.plan(10.021333, 14.0, Mode::Exact).unwrap().encode);
        assert!(!m.plan(0.0, 14.0, Mode::Exact).unwrap().encode);
        // Mit B-Bildern endet ein kopierter Ausschnitt nicht genau: Bildgenau kodiert dann neu,
        // außer bis zum Dateiende. Schnell kopiert weiter.
        let b = Media { b_frames: true, ..m.clone() };
        let p = b.plan(10.021333, 14.0, Mode::Exact).unwrap();
        assert!(p.encode && p.seek.unwrap() < p.from, "{p:?}");
        let p = b.plan(0.0, 14.0, Mode::Exact).unwrap();
        assert!(p.encode && p.seek.is_none() && close(p.from, 0.0), "{p:?}");
        assert!(!b.plan(10.021333, 60.0, Mode::Exact).unwrap().encode);
        assert!(!b.plan(10.021333, 14.0, Mode::Fast).unwrap().encode);
    }

    #[test]
    fn nichts_zu_tun_oder_zu_kurz() {
        let m = media(60.0, 60.0, 2.0, 0.0);
        assert_eq!(m.plan(0.0, 60.0, Mode::Fast), None);
        assert_eq!(m.plan(0.0, 70.0, Mode::Exact), None);
        assert_eq!(m.plan(10.0, 10.3, Mode::Exact), None);
        // Schnell: Der Start fällt aufs Schlüsselbild davor, der Ausschnitt wird also länger.
        assert!(m.plan(11.9, 12.2, Mode::Fast).is_some());
        assert!(m.plan(10.0, 10.5, Mode::Exact).is_some());
    }

    #[test]
    fn griffe_rasten_ein_und_springen() {
        let m = media(20.0, 60.0, 2.0, 0.0);
        assert!(close(m.snap_start(11.2, Mode::Fast), 12.0));
        assert!(close(m.snap_start(10.9, Mode::Fast), 10.0));
        assert!(close(m.snap_start(0.7, Mode::Fast), 0.0));
        assert!(close(m.snap_start(10.505, Mode::Exact), 10.5));
        assert!(close(m.snap_end(19.995), 20.0));
        assert!(close(m.snap_end(10.505), 10.5));
        assert!(close(m.step_start(10.0, Mode::Fast, true), 12.0));
        assert!(close(m.step_start(10.0, Mode::Fast, false), 8.0));
        assert!(close(m.step_start(2.0, Mode::Fast, false), 0.0));
        assert!(close(m.step_start(10.0, Mode::Exact, true), 10.0 + 1.0 / 60.0));
        assert!(close(m.step_end(20.0 - 1.0 / 60.0, true), 20.0));
        assert!(close(m.step_end(20.0, true), 20.0));
        assert!(close(m.step_end(20.0, false), 20.0 - 1.0 / 60.0));
        assert!(close(m.last_frame_before(15.5), 15.5 - 1.0 / 60.0));
        assert!(close(m.last_frame_before(20.0), 20.0 - 1.0 / 60.0));
        assert!(close(m.cut_start(10.7, Mode::Fast), 10.0));
        // Genau: das erste Bild ab dem Start (10,7 s ist selbst ein Bild, 10,71 s nicht).
        assert!(close(m.cut_start(10.7, Mode::Exact), 10.7));
        assert!(close(m.cut_start(10.71, Mode::Exact), 10.7 + 1.0 / 60.0));
        // Großer Schritt: nächstes Schlüsselbild, bei Gleichstand in Schrittrichtung.
        assert!(close(m.key_near(15.0, true), 16.0) && close(m.key_near(15.0, false), 14.0));
        assert!(close(m.key_near(14.6, false), 14.0) && close(m.key_near(0.9, true), 0.0));

        // Clips mit Ton: Das erste Bild liegt 21 ms hinter 0. Vom Anfang (0) geht der Schritt
        // trotzdem weiter, statt am ersten Bild hängen zu bleiben.
        let m = media(20.0, 60.0, 2.0, 0.021333);
        assert!(close(m.step_start(0.0, Mode::Fast, true), 2.021333));
        assert!(close(m.step_start(0.0, Mode::Exact, true), 0.021333 + 1.0 / 60.0));
        assert!(close(m.step_start(2.021333, Mode::Fast, false), 0.0));
        assert!(close(m.key_near(5.021333, true), 6.021333) && close(m.key_near(5.021333, false), 4.021333));
    }

    #[test]
    fn erkennt_gekuerzte_clips() {
        assert!(is_trimmed(Path::new(r"C:\Clips\Clip_2026-12-19_10-00-00_gekürzt.mp4")));
        assert!(is_trimmed(Path::new(r"C:\Clips\Clip_2026-12-19_10-00-00_gekürzt_12.mp4")));
        assert!(!is_trimmed(Path::new(r"C:\Clips\Clip_2026-12-19_10-00-00.mp4")));
        assert!(!is_trimmed(Path::new(r"C:\Clips\Clip_gekürzt_neu.mp4")));
    }

    #[test]
    fn namen_fuer_gekuerzte_clips() {
        let dir = std::env::temp_dir().join(format!("rustclip_test_{}_trim_names", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("Clip_2026-12-19_02-42-34.mp4");
        assert_eq!(trimmed_path(&src), dir.join("Clip_2026-12-19_02-42-34_gekürzt.mp4"));
        std::fs::write(dir.join("Clip_2026-12-19_02-42-34_gekürzt.mp4"), b"x").unwrap();
        assert_eq!(trimmed_path(&src), dir.join("Clip_2026-12-19_02-42-34_gekürzt_2.mp4"));
        // Eine laufende Zwischendatei belegt den Namen auch.
        std::fs::write(dir.join("Clip_2026-12-19_02-42-34_gekürzt_2.mp4.tmp"), b"x").unwrap();
        assert_eq!(trimmed_path(&src), dir.join("Clip_2026-12-19_02-42-34_gekürzt_3.mp4"));
        // Schon gekürzt: kein zweiter Anhang.
        let again = dir.join("Clip_2026-12-19_02-42-34_gekürzt.mp4");
        assert_eq!(trimmed_path(&again), dir.join("Clip_2026-12-19_02-42-34_gekürzt_3.mp4"));
        assert_eq!(strip_suffix("Aufnahme_x_gekürzt_12"), "Aufnahme_x");
        assert_eq!(strip_suffix("Aufnahme_x_gekürzt_a"), "Aufnahme_x_gekürzt_a");
        assert_eq!(strip_suffix("Aufnahme_x_gekürzt_"), "Aufnahme_x_gekürzt_");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fortschritt_und_argumente() {
        assert_eq!(progress_permille("out_time_us=2500000", 5.0), Some(500));
        assert_eq!(progress_permille("out_time_ms=9000000", 5.0), Some(999));
        assert_eq!(progress_permille("out_time_us=N/A", 5.0), None);
        assert_eq!(progress_permille("out_time_us=-21333", 5.0), None);
        assert_eq!(progress_permille("progress=end\r", 5.0), Some(1000));
        assert_eq!(progress_permille("frame=12", 5.0), None);
        assert_eq!(out_time_us("out_time_us=3312486311\r"), Some(3_312_486_311));
        assert_eq!(out_time_us("out_time_us=-21333"), None);

        let m = media(60.0, 60.0, 2.0, 0.0);
        let job = |plan: Plan| CutJob {
            ffmpeg: "ffmpeg.exe".into(),
            ffprobe: None,
            source: r"C:\Clips\Clip_ä.mp4".into(),
            plan,
            fps: 60.0,
            video_kbps: 20_000,
            encoder: Encoder::Nvenc,
        };
        let text = |a: Vec<OsString>| a.iter().map(|s| s.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ");
        let fast = text(cut_args(&job(m.plan(10.7, 15.5, Mode::Fast).unwrap()), Encoder::Nvenc, Path::new("out.tmp")));
        assert!(fast.contains("-ss 10.008333 -i C:\\Clips\\Clip_ä.mp4 -t 5.487500 "), "{fast}");
        assert!(fast.contains("-c copy -avoid_negative_ts make_zero") && !fast.contains("nvenc"), "{fast}");
        assert!(fast.ends_with("-progress pipe:1 -nostats -f mp4 out.tmp"), "{fast}");
        let exact = text(cut_args(&job(m.plan(10.5, 60.0, Mode::Exact).unwrap()), Encoder::Nvenc, Path::new("out.tmp")));
        assert!(!exact.contains(" -t "), "{exact}");
        assert!(exact.contains("-c:v h264_nvenc -preset p5 -rc vbr -bf 0 -b:v 20000k -maxrate 30000k -bufsize 40000k -g 120"));
        assert!(exact.contains("-c:a aac -b:a 192k") && !exact.contains("-c copy"), "{exact}");
        let cpu = text(cut_args(&job(m.plan(10.5, 60.0, Mode::Exact).unwrap()), Encoder::X264, Path::new("o")));
        assert!(cpu.contains("-c:v libx264 -preset veryfast -bf 0 -pix_fmt yuv420p"), "{cpu}");
    }

    #[test]
    fn prueft_stichproben_genau() {
        // 100 Bilder zu 0,1 s, Schlüsselbild alle 10 Bilder.
        let samples: Packets = (0..100).map(|i| (f64::from(i) / 10.0, i % 10 == 0)).collect();
        let probe = |ranges: &[std::ops::Range<i32>]| -> Vec<(f64, String)> {
            ranges
                .iter()
                .flat_map(|r| r.clone())
                .map(|i| (f64::from(i) / 10.0, if i % 10 == 0 { "K__" } else { "___" }.to_string()))
                .collect()
        };
        assert_eq!(check_samples(&samples, &probe(&[0..100])), Ok(()));
        // Anfang, Sprung zur Mitte und zum Ende (je auf ein Schlüsselbild).
        assert_eq!(check_samples(&samples, &probe(&[0..40, 50..60, 70..100])), Ok(()));
        // Bei kurzen Videos überlappen die Stichproben: Sprung zurück auf ein Schlüsselbild.
        assert_eq!(check_samples(&samples, &probe(&[0..60, 50..100])), Ok(()));
        let err = |packets: Vec<(f64, String)>| check_samples(&samples, &packets).is_err();
        assert!(err(probe(&[1..100])), "erstes Bild fehlt");
        assert!(err(probe(&[0..99])), "letztes Bild fehlt");
        assert!(err(probe(&[0..40, 55..100])), "Sprung mitten in eine Bildgruppe");
        assert!(err(probe(&[0..20, 30..40, 50..60, 70..100])), "mehr als zwei Sprünge");
        let mut shifted = probe(&[0..100]);
        shifted[30].0 += 0.000_01;
        assert!(err(shifted), "Zeit um 10 µs verschoben");
        let mut flags = probe(&[0..100]);
        flags[3].1 = "K__".into();
        assert!(err(flags), "Schlüsselbild-Merkmal anders");
        let mut discard = probe(&[0..100]);
        discard[0].1 = "K_D".into();
        assert!(err(discard), "verworfenes Bild");
        let mut nan = probe(&[0..100]);
        nan[50].0 = f64::NAN;
        assert!(err(nan), "Zeit unlesbar");
        assert!(err(probe(&[0..1, 99..100])), "zu wenige Stichproben");
    }

    /// Der schnelle Weg (Inhaltsverzeichnis) liefert bei RustClip-Videos genau dieselben
    /// Bildzeiten wie ffprobe, wenn es alle Pakete liest.
    #[test]
    fn liest_bildzeiten_aus_dem_inhaltsverzeichnis() {
        let Some(ff) = ffmpeg::find_ffmpeg() else {
            eprintln!("FFmpeg nicht gefunden, Test übersprungen");
            return;
        };
        let Some(fp) = ffmpeg::find_ffprobe(&ff) else {
            eprintln!("ffprobe nicht gefunden, Test übersprungen");
            return;
        };
        let dir = std::env::temp_dir().join(format!("rustclip_test_{}_trim_index", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let out = ffmpeg::command(&ff)
                .current_dir(&dir)
                .args(["-hide_banner", "-loglevel", "error", "-y"])
                .args(args)
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        let all_packets = |file: &Path| {
            let out = ffmpeg::command(&fp)
                .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "packet=pts_time,flags", "-of", "csv=p=0"])
                .arg(file)
                .output()
                .unwrap();
            parse_packets(&String::from_utf8_lossy(&out.stdout))
        };
        let info = |file: &Path| {
            let entries = "format=duration,start_time,bit_rate:stream=codec_type,width,height,avg_frame_rate,r_frame_rate,bit_rate";
            let out = ffmpeg::command(&fp).args(["-v", "error", "-show_entries", entries]).arg(file).output().unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let same = |a: &Packets, b: &Packets| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x.0 - y.0).abs() <= 2e-6 && x.1 == y.1);

        // 1) Wie eine RustClip-Aufnahme: 2-s-Segmente (MPEG-TS) mit Ton, zusammengefügt wie beim
        //    Speichern eines Clips. 60 fps, Schlüsselbild alle 2 s.
        run(&[
            "-f", "lavfi", "-i", "testsrc2=s=160x90:r=60:d=9", "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:d=9",
            "-map", "0:v", "-map", "1:a", "-c:v", "libx264", "-preset", "ultrafast", "-bf", "0", "-g", "120",
            "-c:a", "aac", "-b:a", "96k", "-f", "segment", "-segment_time", "2", "-segment_format", "mpegts",
            "-reset_timestamps", "0", "-segment_format_options", ffmpeg::SEGMENT_FORMAT_OPTIONS, "seg_%03d.ts",
        ]);
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with("seg_"))
            .collect();
        names.sort();
        assert!(names.len() >= 4, "{names:?}");
        let clip = dir.join("Clip_2026-12-19_10-00-00.mp4");
        ffmpeg::remux_clip(&ff, &dir, &names, &clip).unwrap();
        // 2) Direkt geschrieben, 59,94 fps, mit und ohne faststart (Inhaltsverzeichnis am Ende).
        let ntsc = dir.join("ntsc.mp4");
        run(&["-f", "lavfi", "-i", "testsrc2=s=160x90:r=60000/1001:d=5", "-f", "lavfi", "-i", "sine=d=5", "-c:v", "libx264", "-preset", "ultrafast", "-bf", "0", "-g", "50", "-c:a", "aac", "-movflags", "+faststart", "ntsc.mp4"]);
        let tail = dir.join("tail.mp4");
        run(&["-f", "lavfi", "-i", "testsrc2=s=160x90:r=30:d=5", "-c:v", "libx264", "-preset", "ultrafast", "-bf", "0", "-g", "45", "tail.mp4"]);
        // 3) Ein gekürzter Clip aus 1) (schneller Schnitt wie im Editor: kopiert ab Sekunde 4).
        let cut = dir.join("Clip_2026-12-19_10-00-00_gekürzt.mp4");
        run(&["-ss", "4.008", "-i", clip.to_str().unwrap(), "-t", "3", "-map", "0", "-c", "copy", "-avoid_negative_ts", "make_zero", "-movflags", "+faststart", cut.to_str().unwrap()]);
        let no = AtomicBool::new(false);
        for file in [&clip, &ntsc, &tail, &cut] {
            let quick = quick_packets(&fp, file, &info(file), &no).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
            let slow = all_packets(file);
            assert!(same(&quick, &slow), "{}: {:?} … statt {:?} …", file.display(), &quick[..3], &slow[..3]);
        }
        // 4) Mit B-Frames (andere Programme): entweder genau gleich oder der langsame Weg.
        let bframes = dir.join("bframes.mp4");
        run(&["-f", "lavfi", "-i", "testsrc2=s=160x90:r=30:d=4", "-c:v", "libx264", "-preset", "medium", "-bf", "3", "-g", "30", "bframes.mp4"]);
        match quick_packets(&fp, &bframes, &info(&bframes), &no) {
            Ok(quick) => {
                assert!(same(&quick, &all_packets(&bframes)), "B-Frames falsch übernommen");
                eprintln!("B-Frames: schneller Weg");
            }
            Err(e) => eprintln!("B-Frames: langsamer Weg ({e})"),
        }
        // Und probe() kommt bei allen auf dieselben Bilder wie vorher.
        for file in [&clip, &ntsc, &tail, &cut, &bframes] {
            let m = probe(&fp, file, &no).unwrap();
            let slow = build_media(&info(file), all_packets(file), 0).unwrap();
            assert_eq!((m.frames.len(), m.keyframes.len()), (slow.frames.len(), slow.keyframes.len()), "{}", file.display());
            // B-Bilder werden erkannt (nur die Datei „von anderen Programmen“ hat welche).
            assert_eq!((m.b_frames, slow.b_frames), (file == &bframes, file == &bframes), "{}", file.display());
        }
        // Kein MP4: langsamer Weg, gleiches Ergebnis.
        let ts = dir.join(&names[0]);
        assert!(quick_packets(&fp, &ts, &info(&ts), &no).is_err());
        assert!(probe(&fp, &ts, &no).unwrap().frames.len() >= 100);
        // Abgebrochen (der Editor ging zu): ffprobe endet sofort, ohne Ergebnis.
        assert!(probe(&fp, &clip, &AtomicBool::new(true)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Echte Schnitte mit FFmpeg an einem künstlichen Testvideo (Testbild und Sinuston).
    #[test]
    fn schneidet_echte_videos() {
        let Some(ff) = ffmpeg::find_ffmpeg() else {
            eprintln!("FFmpeg nicht gefunden, Test übersprungen");
            return;
        };
        let Some(fp) = ffmpeg::find_ffprobe(&ff) else {
            eprintln!("ffprobe nicht gefunden, Test übersprungen");
            return;
        };
        let dir = std::env::temp_dir().join(format!("rustclip_test_{}_trim_cut", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("Clip_2026-12-19_10-00-00.mp4");
        let made = ffmpeg::command(&ff)
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30:duration=6"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=6"])
            .args(["-map", "0:v", "-map", "1:a", "-c:v", "libx264", "-preset", "ultrafast", "-g", "60", "-bf", "0"])
            .args(["-c:a", "aac", "-b:a", "96k", "-movflags", "+faststart"])
            .arg(&src)
            .stdin(Stdio::null())
            .status()
            .unwrap();
        assert!(made.success());
        let no = AtomicBool::new(false);
        let m = probe(&fp, &src, &no).unwrap();
        assert!(close(m.fps, 30.0) && m.has_audio && (m.width, m.height) == (320, 180));
        assert_eq!(m.keyframes.len(), 3, "{:?}", m.keyframes);
        assert!((m.duration - 6.0).abs() < 0.1, "{}", m.duration);

        let first_frame = |file: &Path, at: Option<f64>| {
            let mut cmd = ffmpeg::command(&ff);
            cmd.args(["-hide_banner", "-loglevel", "error"]);
            if let Some(at) = at {
                cmd.args(["-ss", &secs(at)]);
            }
            let out = cmd
                .arg("-i")
                .arg(file)
                .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"])
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(out.status.success() && out.stdout.len() == 320 * 180 * 3);
            out.stdout
        };
        let job = |plan: Plan| CutJob {
            ffmpeg: ff.clone(),
            ffprobe: Some(fp.clone()),
            source: src.clone(),
            plan,
            fps: m.fps,
            video_kbps: 2000,
            encoder: Encoder::X264,
        };

        // Schnell: beginnt verlustfrei am Schlüsselbild bei 2 s, Bild für Bild gleich.
        let plan = m.plan(2.3, 4.5, Mode::Fast).unwrap();
        let key = m.keyframes[1];
        assert!(close(plan.from, key) && !plan.encode);
        let fast = cut(&job(plan), &Progress::default()).unwrap();
        assert_eq!(fast, dir.join("Clip_2026-12-19_10-00-00_gekürzt.mp4"));
        let got = ffmpeg::probe_duration(&fp, &fast).unwrap();
        assert!((got - (4.5 - key)).abs() < 0.15, "{got}");
        assert!(first_frame(&fast, None) == first_frame(&src, Some(m.seek_for(key))), "erstes Bild weicht ab");
        // Genau die Bilder von 2 s bis vor 4,5 s.
        assert_eq!(probe(&fp, &fast, &no).unwrap().frames.len(), 75);

        // Genau: neu kodiert, beginnt beim gewählten Bild (nicht beim Nachbarn).
        let plan = m.plan(2.5, 4.0, Mode::Exact).unwrap();
        assert!(plan.encode);
        let progress = Progress::default();
        let exact = cut(&job(plan.clone()), &progress).unwrap();
        assert_eq!(progress.permille.load(Ordering::Relaxed), 1000);
        let got = ffmpeg::probe_duration(&fp, &exact).unwrap();
        assert!((got - 1.5).abs() < 0.15, "{got}");
        // Genau die Bilder von 2,5 s bis vor 4 s: das Bild bei 4 s nicht mehr.
        let again = probe(&fp, &exact, &no).unwrap();
        assert_eq!(again.frames.len(), 45);
        // Ohne B-Bilder neu kodiert: So lässt sich auch das Ergebnis wieder bildgenau kopieren.
        assert!(!again.b_frames);
        let new = first_frame(&exact, None);
        let diff = |other: &[u8]| new.iter().zip(other).map(|(a, b)| a.abs_diff(*b) as u64).sum::<u64>();
        let at = diff(&first_frame(&src, Some(m.seek_for(plan.from))));
        let before = diff(&first_frame(&src, Some(m.seek_for(plan.from - 1.0 / 30.0))));
        let after = diff(&first_frame(&src, Some(m.seek_for(plan.from + 1.0 / 30.0))));
        assert!(at * 2 < before && at * 2 < after, "Abweichung {at}, Nachbarn {before} / {after}");

        // Vorschaubilder.
        let png = frame_png(&ff, &src, m.seek_for(m.last_frame_before(m.duration)), 160, &no).unwrap();
        let img = crate::images::decode_png(&png).unwrap();
        assert_eq!((img.width, img.height), (160, 90));
        let strip = crate::images::decode_png(&filmstrip_png(&ff, &src, m.duration, 12, 32, 18, &no).unwrap()).unwrap();
        assert_eq!((strip.width, strip.height), (12 * 32, 18));
        // Kein Feld bleibt schwarz, auch nicht die letzten (das letzte Schlüsselbild liegt bei 4 s).
        for tile in 0..12 {
            let bright = (0..18)
                .flat_map(|y| (0..32).map(move |x| ((y * 12 * 32) + tile * 32 + x) * 4))
                .filter(|&i| strip.pixels[i..i + 3].iter().any(|&c| c > 40))
                .count();
            assert!(bright > 100, "Feld {tile} ist schwarz");
        }
        assert!(frame_png(&ff, &dir.join("fehlt.mp4"), 0.0, 160, &no).is_none());
        assert!(filmstrip_png(&ff, &src, m.duration, 12, 32, 18, &AtomicBool::new(true)).is_none());

        // Gelesene Bytes: Daran erkennt wait_cut beim Fertigschreiben, dass es weitergeht.
        let mut child = ffmpeg::command(&ff)
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(&src)
            .args(["-f", "null", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child.wait().unwrap();
        let size = std::fs::metadata(&src).unwrap().len();
        assert!(read_bytes(&child).is_some_and(|b| b >= size), "{:?} von {size}", read_bytes(&child));
        // Hänger-Erkennung: Wer liest, kommt voran, auch ohne Fortschrittsmeldungen (so ist es
        // beim Fertigschreiben). Wer weder liest noch meldet, hängt.
        let spawn = |args: &[&str]| {
            ffmpeg::command(&ff)
                .args(["-hide_banner", "-nostdin", "-loglevel", "error"])
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        };
        let src_arg = src.to_str().unwrap();
        let mut reading = spawn(&["-re", "-t", "2", "-i", src_arg, "-map", "0", "-f", "null", "-"]);
        let waited = wait_cut(&mut reading, None, &Progress::default(), Duration::from_millis(600));
        assert!(matches!(waited, Waited::Exit(s) if s.success()), "liest, hängt aber angeblich");
        let mut idle = spawn(&["-re", "-f", "lavfi", "-i", "nullsrc=s=16x16:r=1:d=30", "-f", "null", "-"]);
        let started = Instant::now();
        assert!(matches!(wait_cut(&mut idle, None, &Progress::default(), Duration::from_millis(600)), Waited::Stalled));
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());

        // Hinter einem Starter (hier cmd.exe, wie die Starter von Scoop oder Chocolatey): Gelesen
        // hat das echte FFmpeg, und das zählt sein Job mit. Beenden trifft auch das echte FFmpeg.
        let launcher = |args: &[&str]| {
            let mut cmd = Command::new("cmd.exe");
            cmd.args(["/d", "/c"])
                .arg(&ff)
                .args(["-hide_banner", "-nostdin", "-loglevel", "error"])
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            winutil::spawn_tree(&mut cmd, false).unwrap()
        };
        let (mut via, tree) = launcher(&["-i", src_arg, "-map", "0", "-f", "null", "-"]);
        assert!(via.wait().unwrap().success());
        let tree = tree.expect("eigener Job");
        assert!(tree.read_bytes().is_some_and(|b| b >= size), "{:?} von {size}", tree.read_bytes());
        assert!(read_bytes(&via).is_none_or(|b| b < size / 2), "cmd.exe selbst liest kaum: {:?}", read_bytes(&via));
        let (mut hung, tree) = launcher(&["-re", "-f", "lavfi", "-i", "nullsrc=s=16x16:r=1:d=30", "-f", "null", "-"]);
        let out = hung.stdout.take().unwrap();
        // Das Lesen endet erst, wenn kein Prozess die Ausgabe mehr offen hält, also auch das echte FFmpeg weg ist.
        let reader = thread::spawn(move || {
            let mut text = String::new();
            let _ = BufReader::new(out).read_to_string(&mut text);
        });
        thread::sleep(Duration::from_millis(500));
        let started = Instant::now();
        tree.expect("eigener Job").kill();
        let _ = hung.wait();
        reader.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());

        // Abbrechen: Fehler „Abgebrochen.“, keine Zwischendatei bleibt liegen.
        let stop = Progress::default();
        stop.cancel.store(true, Ordering::Relaxed);
        assert_eq!(cut(&job(m.plan(2.5, 4.0, Mode::Exact).unwrap()), &stop).unwrap_err(), CANCELLED);
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left.len(), 3, "{left:?}");

        // Kein Video: verständlicher Fehler.
        let txt = dir.join("kaputt.mp4");
        std::fs::write(&txt, "kein Video").unwrap();
        assert!(probe(&fp, &txt, &no).unwrap_err().starts_with("Das Video lässt sich nicht lesen"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
