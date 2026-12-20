//! Ein laufender Aufnahmeprozess: FFmpeg schreibt den Ringpuffer, RustClip speist den Ton ein
//! und räumt alte Segmente weg.

use crate::audio;
use crate::ffmpeg::{self, VideoParams};
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Diese Zeile gibt FFmpeg direkt vor dem Aufnahmestart aus; ab da holt ddagrab Bilder.
const START_MARKER: &str = "Stream mapping:";
/// So viele der letzten FFmpeg-Zeilen merken wir uns für Fehlermeldungen.
const TAIL_LINES: usize = 40;
/// Höchstens so viele Zeilen vor dem Aufnahmestart zurückhalten, dann doch ins Log schreiben.
const MAX_DEFERRED: usize = 200;

pub struct RecorderConfig {
    pub ffmpeg: PathBuf,
    pub run_dir: PathBuf,
    pub video: VideoParams,
    pub audio: bool,
    /// Welcher PC-Sound: alles oder nur das Spiel.
    pub audio_source: crate::config::AudioSource,
}

pub struct Recorder {
    child: Child,
    run_dir: PathBuf,
    started: Instant,
    /// Wann FFmpeg wirklich aufzunehmen begann ("Stream mapping:" in der Ausgabe). Gesetzt vom
    /// stderr-Thread in dem Moment, in dem er die Zeile liest; Nullpunkt für den Ton.
    origin: Arc<OnceLock<Instant>>,
    stop: Arc<AtomicBool>,
    tail: Arc<Mutex<VecDeque<String>>>,
    audio_status: Arc<Mutex<Option<String>>>,
    /// Setzt der Ton-Thread, wenn die Aufnahme neu starten muss (z. B. Ton-Lücke nach Standby).
    audio_failure: Arc<OnceLock<String>>,
    threads: Vec<JoinHandle<()>>,
    exited: bool,
    /// FFmpeg ist beendet und die Threads sind eingesammelt (`stop`). Der Puffer-Ordner bleibt
    /// dann auch erhalten, wenn der Recorder verworfen wird.
    stopped: bool,
    shut_down: bool,
}

/// Mutex sperren, auch wenn ein anderer Thread dabei abgestürzt ist.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Recorder {
    pub fn start(cfg: &RecorderConfig) -> Result<Recorder, String> {
        fs::create_dir_all(&cfg.run_dir)
            .map_err(|e| format!("Puffer-Ordner {} nicht anlegbar: {e}", cfg.run_dir.display()))?;
        let args = ffmpeg::recorder_args(&cfg.video, cfg.audio);
        crate::log::log(&format!("Starte Aufnahme: ffmpeg {}", args.join(" ")));
        let mut child = ffmpeg::command(&cfg.ffmpeg)
            .args(&args)
            .current_dir(&cfg.run_dir)
            .stdin(if cfg.audio { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("FFmpeg konnte nicht gestartet werden: {e}"))?;
        crate::winutil::bind_to_app_lifetime(&child);
        let stderr = child.stderr.take();
        let stdin = child.stdin.take();

        // Ab hier räumt Drop (shutdown) bei jedem Fehler auf: FFmpeg beenden, Threads einsammeln,
        // Puffer-Ordner löschen. Kein Panic, kein FFmpeg ohne Besitzer.
        let mut rec = Recorder {
            child,
            run_dir: cfg.run_dir.clone(),
            started: Instant::now(),
            origin: Arc::new(OnceLock::new()),
            stop: Arc::new(AtomicBool::new(false)),
            tail: Arc::new(Mutex::new(VecDeque::new())),
            audio_status: Arc::new(Mutex::new(None)),
            audio_failure: Arc::new(OnceLock::new()),
            threads: Vec::new(),
            exited: false,
            stopped: false,
            shut_down: false,
        };

        // FFmpegs Ausgabe mitlesen: Startzeitpunkt erkennen, letzte Zeilen für Fehlermeldungen merken.
        if let Some(stderr) = stderr {
            let origin = rec.origin.clone();
            let tail = rec.tail.clone();
            let handle = thread::Builder::new()
                .name("ffmpeg-stderr".into())
                .spawn(move || read_stderr(stderr, &origin, &tail))
                .map_err(|e| format!("FFmpeg-Ausgabe kann nicht gelesen werden: {e}"))?;
            rec.threads.push(handle);
        }

        if cfg.audio {
            if let Some(stdin) = stdin {
                let handle = audio::spawn_feeder(
                    stdin,
                    cfg.audio_source,
                    rec.origin.clone(),
                    rec.stop.clone(),
                    rec.audio_status.clone(),
                    rec.audio_failure.clone(),
                )?;
                rec.threads.push(handle);
            }
        }

        Ok(rec)
    }

    pub fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }

    pub fn is_capturing(&self) -> bool {
        self.origin.get().is_some()
    }

    pub fn audio_status(&self) -> Option<String> {
        lock(&self.audio_status).clone()
    }

    /// Muss die Aufnahme neu gestartet werden? Dann kommt eine kurze Beschreibung zurück:
    /// FFmpeg ist unerwartet beendet, oder der Ton-Thread hat aufgegeben (z. B. nach Standby).
    pub fn poll_exit(&mut self) -> Option<String> {
        if self.exited {
            return Some("FFmpeg ist beendet.".into());
        }
        if let Some(reason) = self.audio_failure.get() {
            return Some(reason.clone());
        }
        match self.child.try_wait() {
            Ok(None) => None,
            Ok(Some(status)) => {
                self.exited = true;
                Some(self.describe_failure(&format!("FFmpeg wurde beendet ({status})")))
            }
            Err(e) => {
                self.exited = true;
                Some(format!("FFmpeg-Status unbekannt: {e}"))
            }
        }
    }

    fn describe_failure(&self, headline: &str) -> String {
        // Kurz warten, damit der stderr-Thread die letzten Zeilen noch einsammelt.
        thread::sleep(Duration::from_millis(100));
        let tail = lock(&self.tail);
        let lines: Vec<&str> = tail.iter().map(String::as_str).collect();
        match failure_detail(&lines) {
            Some(d) => format!("{headline}: {d}"),
            None => headline.to_string(),
        }
    }

    /// Alle Segmente im Puffer, älteste zuerst (Nummer, Dateiname).
    pub fn segments(&self) -> Vec<(u64, String)> {
        list_segments(&self.run_dir)
    }

    /// Löscht alles außer den neuesten `keep` Segmenten. Segmente, für deren Nummer `protected`
    /// true liefert (normale Aufnahmen, gerade gespeicherte Clips), bleiben immer erhalten.
    pub fn trim_buffer(&self, keep: usize, protected: impl Fn(u64) -> bool) {
        let segs = self.segments();
        if segs.len() > keep {
            for (num, name) in &segs[..segs.len() - keep] {
                if protected(*num) {
                    continue;
                }
                let _ = fs::remove_file(self.run_dir.join(name));
            }
        }
    }

    /// FFmpeg beenden und Threads einsammeln. Der Puffer-Ordner bleibt, auch wenn der Recorder
    /// danach verworfen wird: Speichervorgänge können noch daraus lesen. Mehrfach aufrufbar.
    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.child.kill();
        let _ = self.child.wait();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }

    /// FFmpeg beenden, Threads einsammeln, Puffer löschen. Mehrfach aufrufbar.
    pub fn shutdown(&mut self) {
        self.stop();
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        let _ = fs::remove_dir_all(&self.run_dir);
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // Nach stop() bleibt der Puffer-Ordner, sonst wird aufgeräumt wie bei shutdown().
        if !self.stopped {
            self.shutdown();
        }
    }
}

/// Liest FFmpegs Fehlerausgabe bis zum Ende: hält den Aufnahmestart fest und merkt sich die
/// letzten Zeilen. Zeilen vor dem Start kommen erst danach ins Logfile: Jede Log-Zeile öffnet
/// die Datei neu, und diese Zeit würde sonst den Nullpunkt für den Ton nach hinten verschieben.
/// Die Meldung, mit der der Segment-Muxer alle 2 Sekunden ein neues Segment öffnet, landet
/// weder im Log noch bei den letzten Zeilen: Sie sagt nichts und machte das Log ~4 MB pro Tag groß.
fn read_stderr(stderr: impl Read, origin: &OnceLock<Instant>, tail: &Mutex<VecDeque<String>>) {
    let mut deferred: Vec<String> = Vec::new();
    for line in BufReader::new(stderr).split(b'\n') {
        let Ok(bytes) = line else { break };
        let text = String::from_utf8_lossy(&bytes).trim_end().to_string();
        if is_segment_open_line(&text) {
            continue;
        }
        if origin.get().is_some() {
            crate::log::log(&format!("[ffmpeg] {text}"));
        } else if text.starts_with(START_MARKER) {
            let _ = origin.set(Instant::now());
            flush_deferred(&mut deferred);
            crate::log::log(&format!("[ffmpeg] {text}"));
        } else {
            deferred.push(text.clone());
            if deferred.len() >= MAX_DEFERRED {
                flush_deferred(&mut deferred);
            }
        }
        let mut t = lock(tail);
        t.push_back(text);
        if t.len() > TAIL_LINES {
            t.pop_front();
        }
    }
    // FFmpeg endete vor dem Aufnahmestart: die gesammelten Zeilen trotzdem ins Log.
    flush_deferred(&mut deferred);
}

fn flush_deferred(lines: &mut Vec<String>) {
    for l in lines.drain(..) {
        crate::log::log(&format!("[ffmpeg] {l}"));
    }
}

/// „[segment @ 0000…] Opening 'seg_00000042.ts' for writing“
fn is_segment_open_line(text: &str) -> bool {
    text.starts_with("[segment @") && text.contains("] Opening '") && text.ends_with("' for writing")
}

/// Diese Zeilen schreibt FFmpeg bei jedem Abbruch (z. B. nach -xerror) ans Ende. Sie melden
/// nur, dass etwas schiefging, nicht was.
const ABORT_LINES: [&str; 4] = [
    "Conversion failed",
    "Task finished with error code",
    "Terminating thread with return code",
    "Nothing was written into output file",
];

/// Diese Zeilen reichen einen Fehler nur weiter („Error during demuxing: Invalid argument“). Die
/// eigentliche Ursache (z. B. von ddagrab oder dem Encoder) steht davor.
const PASS_ON_LINES: [&str; 5] =
    ["Error during ", "Error while ", "Error opening input", "Error sending frames", "Error submitting"];

/// Wörter, an denen eine Fehlerzeile zu erkennen ist (in Kleinbuchstaben).
const ERROR_WORDS: [&str; 7] = ["error", "failed", "invalid", "cannot", "denied", "could not", "unable"];

/// Ohne die Vorsilben „[Parsed_ddagrab_0 @ 000001d2] “, die FFmpeg vor seine Meldungen setzt.
fn strip_ffmpeg_prefix(line: &str) -> &str {
    let mut rest = line.trim();
    while rest.starts_with('[') {
        match rest.find("] ") {
            Some(end) => rest = rest[end + 2..].trim_start(),
            None => break,
        }
    }
    rest
}

/// Die aussagekräftigste der letzten FFmpeg-Zeilen für eine Fehlermeldung: die letzte Fehlerzeile,
/// die die Ursache nennt. Gibt es keine, die letzte weiterreichende Zeile (besser als „Conversion
/// failed!“), sonst einfach die letzte Zeile.
fn failure_detail(lines: &[&str]) -> Option<String> {
    fn starts(line: &str, list: &[&str]) -> bool {
        list.iter().any(|p| line.starts_with(p))
    }
    fn is_error(line: &str) -> bool {
        let lower = line.to_ascii_lowercase();
        ERROR_WORDS.iter().any(|w| lower.contains(w))
    }
    let lines: Vec<&str> = lines.iter().map(|l| strip_ffmpeg_prefix(l)).filter(|l| !l.is_empty()).collect();
    let cause = lines.iter().rev().find(|l| is_error(l) && !starts(l, &ABORT_LINES) && !starts(l, &PASS_ON_LINES));
    let passed_on = || lines.iter().rev().find(|l| starts(l, &PASS_ON_LINES));
    let other = || lines.iter().rev().find(|l| !starts(l, &ABORT_LINES));
    cause.or_else(passed_on).or_else(other).or(lines.last()).map(|l| l.to_string())
}

pub fn list_segments(dir: &Path) -> Vec<(u64, String)> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    let mut segs: Vec<(u64, String)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let num = name.strip_prefix("seg_")?.strip_suffix(".ts")?.parse::<u64>().ok()?;
            Some((num, name))
        })
        .collect();
    segs.sort_unstable_by_key(|(n, _)| *n);
    segs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_marker_sets_origin_and_keeps_tail() {
        let origin = OnceLock::new();
        let tail = Mutex::new(VecDeque::new());
        let text = concat!(
            "Input #0, lavfi, from 'x':\r\n",
            "  Stream #0:0: Video\r\n",
            "Stream mapping:\r\n",
            "  Stream #0:0 -> #0:0\r\n",
            "Press [q] to stop\n",
        )
        .as_bytes();
        let before = Instant::now();
        read_stderr(&text[..], &origin, &tail);
        let t = origin.get().copied().expect("Aufnahmestart erkannt");
        assert!(t >= before);
        let tail = tail.into_inner().unwrap();
        assert_eq!(tail.len(), 5);
        assert_eq!(tail[2], "Stream mapping:");
        assert_eq!(tail[4], "Press [q] to stop");
    }

    #[test]
    fn stderr_without_marker_leaves_origin_unset_and_caps_tail() {
        let origin = OnceLock::new();
        let tail = Mutex::new(VecDeque::new());
        let text: String = (0..300).map(|i| format!("Zeile {i}\n")).collect();
        read_stderr(text.as_bytes(), &origin, &tail);
        assert!(origin.get().is_none());
        let tail = tail.into_inner().unwrap();
        assert_eq!(tail.len(), TAIL_LINES);
        assert_eq!(tail.back().map(String::as_str), Some("Zeile 299"));
    }

    #[test]
    fn indented_stream_line_is_not_the_marker() {
        let origin = OnceLock::new();
        let tail = Mutex::new(VecDeque::new());
        read_stderr(&b"  Stream mapping: nope\n"[..], &origin, &tail);
        assert!(origin.get().is_none());
    }

    #[test]
    fn segment_open_lines_stay_out_of_the_tail() {
        let origin = OnceLock::new();
        let tail = Mutex::new(VecDeque::new());
        let text = concat!(
            "Stream mapping:\n",
            "[segment @ 000001f2c3d4e5f0] Opening 'seg_00000000.ts' for writing\n",
            "[segment @ 000001f2c3d4e5f0] Opening 'seg_00000001.ts' for writing\r\n",
            "[aac @ 000001f2c3d4e5f0] Opening 'x' for writing nope\n",
        );
        read_stderr(text.as_bytes(), &origin, &tail);
        let tail: Vec<String> = tail.into_inner().unwrap().into();
        assert_eq!(tail, ["Stream mapping:", "[aac @ 000001f2c3d4e5f0] Opening 'x' for writing nope"]);
    }

    #[test]
    fn failure_names_the_cause_not_the_abort() {
        // So endet FFmpeg mit -xerror, wenn ddagrab den Bildschirm verliert.
        let xerror = [
            "[segment @ 000001] Opening 'seg_00000007.ts' for writing",
            "[Parsed_ddagrab_0 @ 000002] AcquireNextFrame failed: 887a0026",
            "[in#0/lavfi @ 000003] Error during demuxing: Generic error in an external library",
            "[vf#0:0 @ 000004] Task finished with error code: -542398533 (Generic error in an external library)",
            "[vf#0:0 @ 000004] Terminating thread with return code -542398533 (Generic error in an external library)",
            "[out#0/segment @ 000005] video:1234KiB audio:56KiB subtitle:0KiB other streams:0KiB",
            "Conversion failed!",
        ];
        assert_eq!(failure_detail(&xerror).as_deref(), Some("AcquireNextFrame failed: 887a0026"));

        // Ohne eigene Meldung der Ursache: lieber die weiterreichende Zeile als „Conversion failed!“.
        let passed_on = [
            "[in#0/lavfi @ 000003] Error during demuxing: Invalid argument",
            "[vf#0:0 @ 000004] Task finished with error code: -22 (Invalid argument)",
            "[vf#0:0 @ 000004] Terminating thread with return code -22 (Invalid argument)",
            "Conversion failed!",
        ];
        assert_eq!(failure_detail(&passed_on).as_deref(), Some("Error during demuxing: Invalid argument"));

        // Gesperrter Desktop beim Start: ddagrab scheitert schon beim Öffnen des Eingangs.
        let denied = [
            "[Parsed_ddagrab_0 @ 000002] Desktop duplication access denied",
            "[in#0 @ 000003] Error opening input: Operation not permitted",
            "Error opening input file ddagrab=output_idx=0:framerate=60:draw_mouse=1.",
            "Error opening input files: Operation not permitted",
        ];
        assert_eq!(failure_detail(&denied).as_deref(), Some("Desktop duplication access denied"));

        let encoder = [
            "[h264_nvenc @ 000006] InitializeEncoder failed: invalid param (8): Invalid Level.",
            "[vost#0:0/h264_nvenc @ 000007] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height.",
            "[vf#0:0 @ 000004] Error sending frames to consumers: Invalid argument",
            "[vf#0:0 @ 000004] Task finished with error code: -22 (Invalid argument)",
            "Conversion failed!",
        ];
        assert_eq!(failure_detail(&encoder).as_deref(), Some("InitializeEncoder failed: invalid param (8): Invalid Level."));

        assert_eq!(failure_detail(&["Conversion failed!"]).as_deref(), Some("Conversion failed!"));
        assert_eq!(failure_detail(&["Press [q] to stop", ""]).as_deref(), Some("Press [q] to stop"));
        assert_eq!(failure_detail(&[]), None);
    }

    #[test]
    fn ffmpeg_prefixes_are_stripped() {
        assert_eq!(strip_ffmpeg_prefix("[vist#0:0/rawvideo @ 01] [dec:rawvideo @ 02] Fehler"), "Fehler");
        assert_eq!(strip_ffmpeg_prefix("  Conversion failed!"), "Conversion failed!");
        assert_eq!(strip_ffmpeg_prefix("[kaputt"), "[kaputt");
    }
}
