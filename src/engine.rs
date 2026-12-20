//! Steuerzentrale: hält Einstellungen und Status, startet und überwacht die Aufnahme und
//! speichert Clips (die letzten X Sekunden) und normale Aufnahmen (vom Start bis zum Stopp).
//! Läuft komplett in Hintergrund-Threads; das Fenster liest nur den Status.
//!
//! Normale Aufnahmen kosten keine zusätzliche Leistung: Sie nutzen denselben Ringpuffer.
//! Während eine Aufnahme läuft, werden ihre Segmente einfach nicht gelöscht, und beim Stopp
//! werden sie (ohne Neu-Kodierung) zu einer MP4 zusammengefügt.
//!
//! Damit dabei nichts verloren geht, liegt in ihrem Puffer-Ordner ein Merkzettel
//! (`aufnahme_<stamp>.txt`), bis die MP4 fertig ist. Stürzt RustClip ab, beendet Windows es oder
//! scheitert das Speichern (z. B. Platte voll), bleiben Merkzettel und Segmente liegen, und beim
//! nächsten Start wird die Aufnahme nachträglich gespeichert.

use crate::config::{self, EncoderChoice, SEGMENT_SECS, Settings};
use crate::ffmpeg::{self, Encoder, MAX_ENCODE_WIDTH, VideoParams};
use crate::log::log;
use crate::recorder::{self, Recorder, RecorderConfig};
use crate::sound::{self, Cue};
use crate::winutil;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Kommt so lange kein neues Segment, obwohl FFmpeg schon aufnimmt, hängt die Aufnahme.
const STALL_LIMIT: Duration = Duration::from_secs(3 * SEGMENT_SECS as u64 + 2);
/// So lange darf es nach dem Start dauern, bis das erste Segment da ist.
const START_LIMIT: Duration = Duration::from_secs(20);
/// Lief die Aufnahme länger, war ihr Ende kein schneller Fehlschlag (und nicht die Schuld des Encoders).
const STABLE_RUN: Duration = Duration::from_secs(30);
/// Solange FFmpeg fehlt, wird in diesem Abstand still erneut danach gesucht.
const FFMPEG_RETRY: Duration = Duration::from_secs(5);
/// So lange wartet ein fälliger Neustart höchstens, bis der sichere Desktop (UAC-Abfrage,
/// Sperrbildschirm) wieder weg ist. Solange er da ist, scheitert jeder Start.
const DESKTOP_WAIT: Duration = Duration::from_secs(30);
/// Merkzettel einer normalen Aufnahme im Puffer-Ordner: `aufnahme_<stamp>.txt`.
const MARKER_PREFIX: &str = "aufnahme_";
const MARKER_EXT: &str = ".txt";

#[derive(Clone, Debug, PartialEq)]
pub enum RecState {
    Initializing,
    Starting,
    Recording,
    Paused,
    Restarting(String),
    Error(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SavedKind {
    Clip,
    Recording,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClipInfo {
    pub path: PathBuf,
    pub seconds: Option<f64>,
    pub bytes: u64,
    pub kind: SavedKind,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    pub state: RecState,
    pub encoder: Option<Encoder>,
    pub available: Vec<Encoder>,
    /// Wie viele Sekunden schon im Puffer liegen (höchstens die Clip-Länge).
    pub buffered_secs: u32,
    /// Läuft gerade ein Speichervorgang? (Dasselbe wie `Engine::is_saving`.)
    pub saving: bool,
    /// Letzte Meldung: (Erfolg?, Text) und wann sie kam.
    pub message: Option<(bool, String)>,
    pub message_at: Option<Instant>,
    pub recent: Vec<ClipInfo>,
    pub audio_note: Option<String>,
    /// Läuft gerade eine normale Aufnahme? Dann seit wann.
    pub recording_since: Option<Instant>,
    /// Wird bei jeder gespeicherten Datei hochgezählt (die Galerie lädt dann neu).
    pub saved_counter: u64,
    /// Video-Bitrate der laufenden Aufnahme in kbit/s.
    pub video_kbps: u32,
    /// Die letzte normale Aufnahme, die nicht gespeichert werden konnte: wann, und die Meldung.
    /// Anders als `message` überschreibt keine spätere Meldung diesen Eintrag (das Fenster
    /// prüft ihn beim Beenden).
    pub save_failure: Option<(Instant, String)>,
    /// Die letzte Fehlermeldung: wann, und der Text. Anders als `message` verdrängt keine spätere
    /// Erfolgsmeldung sie (das Fenster zeigt sie, bis sie zu sehen war).
    pub last_error: Option<(Instant, String)>,
}

impl Default for Status {
    fn default() -> Self {
        Status {
            state: RecState::Initializing,
            encoder: None,
            available: Vec::new(),
            buffered_secs: 0,
            saving: false,
            message: None,
            message_at: None,
            recent: Vec::new(),
            audio_note: None,
            recording_since: None,
            saved_counter: 0,
            video_kbps: 0,
            save_failure: None,
            last_error: None,
        }
    }
}

type Notifier = Box<dyn Fn() + Send + Sync>;

enum Command {
    /// Clip speichern. Seine Segmente stehen seit dem Tastendruck fest (oder warum es keinen gibt).
    Clip(Instant, Result<ClipJob, String>),
    /// Aufnahme starten oder stoppen. `from`: Puffer und Segment, das beim Tastendruck
    /// geschrieben wurde; `stamp`: Zeitpunkt des Tastendrucks für den Dateinamen.
    ToggleRecording { at: Instant, from: Option<(PathBuf, u64)>, stamp: String },
    StopRecording { save: bool },
}

/// Ein Clip, dessen Segmente beim Tastendruck ausgewählt und geschützt wurden.
struct ClipJob {
    run_dir: PathBuf,
    names: Vec<String>,
    stamp: String,
    _saving: SavingGuard,
}

/// Eine laufende normale Aufnahme: ab welchem Segment welches Puffers sie beginnt.
struct ManualRec {
    run_dir: PathBuf,
    first_seg: u64,
    /// Zeitpunkt des Starts (Teil des Dateinamens).
    base_stamp: String,
    /// Nach einem automatischen Neustart geht die Aufnahme als Teil 2, 3, … weiter.
    part: u32,
    /// Ihr Merkzettel im Puffer-Ordner (None, falls er nicht geschrieben werden konnte).
    marker: Option<PathBuf>,
}

impl ManualRec {
    /// Beginnt eine Aufnahme (oder ihren nächsten Teil) und legt ihren Merkzettel an.
    fn begin(run_dir: &Path, first_seg: u64, base_stamp: String, part: u32) -> ManualRec {
        let mut rec = ManualRec { run_dir: run_dir.to_path_buf(), first_seg, base_stamp, part, marker: None };
        let path = new_marker_path(run_dir, &rec.stamp());
        match write_marker(&path, &rec.marker_data(None)) {
            Ok(()) => rec.marker = Some(path),
            Err(e) => log(&format!("Merkzettel der Aufnahme nicht schreibbar: {e}")),
        }
        rec
    }

    /// Zeitstempel im Dateinamen: `<Start>` bzw. `<Start>_Teil2`, …
    fn stamp(&self) -> String {
        if self.part <= 1 { self.base_stamp.clone() } else { format!("{}_Teil{}", self.base_stamp, self.part) }
    }

    fn marker_data(&self, last: Option<u64>) -> Marker {
        Marker { stamp: self.stamp(), first: self.first_seg, last }
    }

    /// Trägt das letzte Segment in den Merkzettel ein (legt ihn an, falls das beim Start nicht ging).
    fn mark_last(&mut self, last: u64) {
        let path = self.marker.clone().unwrap_or_else(|| new_marker_path(&self.run_dir, &self.stamp()));
        match write_marker(&path, &self.marker_data(Some(last))) {
            Ok(()) => self.marker = Some(path),
            Err(e) => log(&format!("Merkzettel der Aufnahme nicht schreibbar: {e}")),
        }
    }

    fn remove_marker(&self) {
        if let Some(path) = &self.marker {
            let _ = fs::remove_file(path);
        }
    }
}

/// Eine Aufnahme, deren FFmpeg unerwartet endete: Sie geht im nächsten Puffer weiter.
struct Resume {
    base_stamp: String,
    part: u32,
}

#[derive(Default)]
struct ManualState {
    active: Option<ManualRec>,
    /// Wartet auf den nächsten Puffer (nach einem automatischen Neustart).
    resume: Option<Resume>,
}

/// Eine beendete normale Aufnahme auf dem Weg in die MP4.
struct Finish {
    rec: ManualRec,
    /// Ihr letztes Segment (None: es gibt keins).
    last: Option<u64>,
    save: bool,
    /// Die Aufnahme geht nach einem Ausfall im neuen Puffer weiter.
    continues: bool,
    _saving: Option<SavingGuard>,
}

/// Wächter: das neueste Segment eines Puffers und seit wann es das neueste ist.
struct Watch {
    run_dir: PathBuf,
    newest: Option<u64>,
    since: Instant,
}

/// Ein laufender Speichervorgang: Er liest die Segmente `first..=last` aus `run_dir`.
struct Pin {
    id: u64,
    run_dir: PathBuf,
    first: u64,
    last: u64,
}

#[derive(Default)]
struct Pins {
    next_id: u64,
    list: Vec<Pin>,
}

/// Solange er lebt, gilt ein Speichervorgang als laufend (`is_saving`), und seine Segmente
/// werden nicht gelöscht.
struct SavingGuard {
    engine: Arc<Engine>,
    id: u64,
}

impl Drop for SavingGuard {
    fn drop(&mut self) {
        let id = self.id;
        self.engine.change_pins(|pins| pins.list.retain(|p| p.id != id));
    }
}

pub struct Engine {
    /// Das Engine-Objekt selbst, für Hintergrund-Threads und Speicher-Wächter.
    me: Weak<Engine>,
    settings: Mutex<Settings>,
    status: Mutex<Status>,
    // Sperr-Reihenfolge: restart_lock -> recorder -> manual -> pins -> status. Alle übrigen
    // Mutexe sind Blätter: Wer einen davon hält, nimmt keine weitere Sperre.
    recorder: Mutex<Option<Recorder>>,
    manual: Mutex<ManualState>,
    /// Laufende Speichervorgänge und welche Segmente sie lesen (daraus folgt `Status::saving`).
    pins: Mutex<Pins>,
    /// Aufnahmen dieses Laufs, die sich nicht speichern ließen: (Puffer, erstes, letztes Segment).
    /// Ihre Segmente bleiben; beim nächsten Start versucht RustClip es erneut.
    kept: Mutex<Vec<(PathBuf, u64, u64)>>,
    /// Puffer früherer Läufe mit Merkzettel: werden gespeichert, sobald FFmpeg gefunden ist.
    pending_recovery: Mutex<Vec<PathBuf>>,
    recovery_started: AtomicBool,
    /// Hintergrund-Threads (Speichern, Puffer aufräumen), auf die `shutdown` wartet.
    background: Mutex<Vec<JoinHandle<()>>>,
    ffmpeg: Mutex<Option<PathBuf>>,
    /// Wann zuletzt vergeblich nach FFmpeg gesucht wurde.
    ffmpeg_searched: Mutex<Option<Instant>>,
    /// None = Encoder-Erkennung lief noch nicht (oder FFmpeg fehlte).
    encoders: Mutex<Option<Vec<Encoder>>>,
    /// Encoder, die bei „Automatisch“ übersprungen werden, weil sie kein einziges Bild lieferten.
    demoted: Mutex<Vec<Encoder>>,
    watch: Mutex<Option<Watch>>,
    notifier: Mutex<Option<Notifier>>,
    buffer_root: PathBuf,
    paused: AtomicBool,
    shutting_down: AtomicBool,
    /// Das Fenster schließt gleich (nach dem letzten Speichern): keine neue Aufnahme mehr starten.
    exit_pending: AtomicBool,
    initializing: AtomicBool,
    cmd_tx: Mutex<Sender<Command>>,
    cmd_rx: Mutex<Option<Receiver<Command>>>,
    restart_at: Mutex<Option<Instant>>,
    restart_lock: Mutex<()>,
    /// Zählt Neustarts wegen geänderter Einstellungen: Bei schnellen Änderungen startet nur der letzte.
    restart_gen: AtomicU64,
    quick_failures: AtomicU32,
    run_counter: AtomicU64,
}

impl Engine {
    pub fn new(mut settings: Settings, buffer_root: PathBuf) -> Arc<Engine> {
        settings.sanitize();
        let (tx, rx) = mpsc::channel();
        Arc::new_cyclic(|me| Engine {
            me: me.clone(),
            settings: Mutex::new(settings),
            status: Mutex::new(Status::default()),
            recorder: Mutex::new(None),
            manual: Mutex::new(ManualState::default()),
            pins: Mutex::new(Pins::default()),
            kept: Mutex::new(Vec::new()),
            pending_recovery: Mutex::new(Vec::new()),
            recovery_started: AtomicBool::new(false),
            background: Mutex::new(Vec::new()),
            ffmpeg: Mutex::new(None),
            ffmpeg_searched: Mutex::new(None),
            encoders: Mutex::new(None),
            demoted: Mutex::new(Vec::new()),
            watch: Mutex::new(None),
            notifier: Mutex::new(None),
            buffer_root,
            paused: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            exit_pending: AtomicBool::new(false),
            initializing: AtomicBool::new(false),
            cmd_tx: Mutex::new(tx),
            cmd_rx: Mutex::new(Some(rx)),
            restart_at: Mutex::new(None),
            restart_lock: Mutex::new(()),
            restart_gen: AtomicU64::new(0),
            quick_failures: AtomicU32::new(0),
            run_counter: AtomicU64::new(0),
        })
    }

    /// Wird bei jeder Statusänderung aufgerufen (das Fenster zeichnet sich dann neu).
    pub fn set_notifier(&self, f: Notifier) {
        *self.notifier.lock().unwrap() = Some(f);
    }

    fn notify(&self) {
        if let Some(f) = self.notifier.lock().unwrap().as_ref() {
            f();
        }
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(SeqCst)
    }

    /// Läuft eine normale Aufnahme? Auch dann, wenn sie nach einem Ausfall gerade auf den
    /// neuen Puffer wartet.
    pub fn is_recording(&self) -> bool {
        let m = self.manual.lock().unwrap();
        m.active.is_some() || m.resume.is_some()
    }

    /// Das Fenster will sich schließen, sobald alles gespeichert ist: Ab jetzt startet der
    /// Aufnahme-Hotkey keine neue Aufnahme mehr (Clips gehen weiterhin), und eine nach einem
    /// Ausfall unterbrochene Aufnahme geht nicht mehr weiter.
    pub fn set_exit_pending(&self) {
        self.exit_pending.store(true, SeqCst);
        self.end_resume();
    }

    /// Das Beenden wurde doch abgebrochen (Dialog „Speichern fehlgeschlagen“ → „Abbrechen“):
    /// Der Aufnahme-Hotkey startet wieder neue Aufnahmen.
    pub fn clear_exit_pending(&self) {
        self.exit_pending.store(false, SeqCst);
    }

    /// Wird gerade ein Clip oder eine Aufnahme gespeichert (oder wartet ein Clip darauf)?
    pub fn is_saving(&self) -> bool {
        !self.pins.lock().unwrap().list.is_empty()
    }

    pub fn ffmpeg_path(&self) -> Option<PathBuf> {
        self.ffmpeg.lock().unwrap().clone()
    }

    fn encoders_ready(&self) -> bool {
        self.encoders.lock().unwrap().as_ref().is_some_and(|e| !e.is_empty())
    }

    fn update_status(&self, f: impl FnOnce(&mut Status)) {
        let changed = {
            let mut s = self.status.lock().unwrap();
            let before = s.clone();
            f(&mut s);
            *s != before
        };
        if changed {
            self.notify();
        }
    }

    fn set_state(&self, state: RecState) {
        self.update_status(|s| s.state = state);
    }

    fn say(&self, ok: bool, text: String) {
        self.update_status(|s| {
            let now = Instant::now();
            if !ok {
                s.last_error = Some((now, text.clone()));
            }
            s.message = Some((ok, text));
            s.message_at = Some(now);
        });
    }

    /// Wie `say(false, …)` für eine normale Aufnahme, die nicht gespeichert werden konnte.
    /// Zusätzlich bleibt der Fehler in `Status::save_failure` stehen, auch wenn danach andere
    /// Meldungen kommen: Das Fenster zeigt ihn beim Beenden an.
    fn say_save_failure(&self, text: String) {
        self.update_status(|s| {
            let now = Instant::now();
            s.save_failure = Some((now, text.clone()));
            s.last_error = Some((now, text.clone()));
            s.message = Some((false, text));
            s.message_at = Some(now);
        });
    }

    /// Meldet einen Speichervorgang an, der die Segmente `first..=last` aus `run_dir` liest.
    /// Bis der Wächter fällt, gilt `is_saving()`, und diese Segmente werden nicht gelöscht.
    fn begin_saving(&self, run_dir: &Path, first: u64, last: u64) -> SavingGuard {
        let engine = self.me.upgrade().expect("Engine gibt es nur als Arc");
        let mut id = 0;
        self.change_pins(|pins| {
            pins.next_id += 1;
            id = pins.next_id;
            pins.list.push(Pin { id, run_dir: run_dir.to_path_buf(), first, last });
        });
        SavingGuard { engine, id }
    }

    /// Ändert die Liste der Speichervorgänge und hält `Status::saving` passend dazu.
    fn change_pins(&self, f: impl FnOnce(&mut Pins)) {
        let changed = {
            let mut pins = self.pins.lock().unwrap();
            f(&mut pins);
            let saving = !pins.list.is_empty();
            let mut st = self.status.lock().unwrap();
            let changed = st.saving != saving;
            st.saving = saving;
            changed
        };
        if changed {
            self.notify();
        }
    }

    /// Wartet, bis kein Speichervorgang mehr aus diesem Puffer liest.
    fn wait_for_saves_from(&self, run_dir: &Path) {
        while self.pins.lock().unwrap().list.iter().any(|p| p.run_dir == run_dir) {
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Startet einen Hintergrund-Thread, auf den `shutdown` wartet.
    fn spawn_background(&self, name: &str, f: impl FnOnce(&Engine) + Send + 'static) {
        let Some(me) = self.me.upgrade() else { return };
        match thread::Builder::new().name(name.into()).spawn(move || f(&me)) {
            Ok(handle) => {
                let mut list = self.background.lock().unwrap();
                list.retain(|h| !h.is_finished());
                list.push(handle);
            }
            Err(e) => log(&format!("Thread „{name}“ nicht startbar: {e}")),
        }
    }

    /// Wartet auf alle Hintergrund-Threads und Speichervorgänge, auch auf solche, die
    /// währenddessen noch dazukommen.
    fn wait_for_background(&self) {
        loop {
            let handles = std::mem::take(&mut *self.background.lock().unwrap());
            if handles.is_empty() {
                if !self.is_saving() {
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
            for h in handles {
                let _ = h.join();
            }
        }
    }

    /// Räumt Puffer früherer Läufe auf (z. B. nach einem Absturz). Liegt in einem ein
    /// Merkzettel, enthält er eine nicht gespeicherte Aufnahme: Er bleibt und wird gespeichert,
    /// sobald FFmpeg gefunden ist.
    pub fn cleanup_stale_buffers(&self) {
        let Ok(entries) = fs::read_dir(&self.buffer_root) else { return };
        for e in entries.flatten() {
            if !e.file_name().to_string_lossy().starts_with("run_") {
                continue;
            }
            let dir = e.path();
            if read_markers(&dir).is_empty() {
                let _ = fs::remove_dir_all(&dir);
            } else {
                log(&format!("Puffer mit nicht gespeicherter Aufnahme gefunden: {}", dir.display()));
                let mut pending = self.pending_recovery.lock().unwrap();
                if !pending.contains(&dir) {
                    pending.push(dir);
                }
            }
        }
    }

    /// Einmal pro Programmlauf, sobald FFmpeg gefunden ist: Reste abgebrochener
    /// Speichervorgänge aufräumen und Aufnahmen früherer Läufe nachträglich speichern.
    fn start_recovery(&self) {
        if self.shutting_down.load(SeqCst) || self.recovery_started.swap(true, SeqCst) {
            return;
        }
        self.spawn_background("recovery", |me| {
            me.cleanup_partial_outputs();
            let dirs = std::mem::take(&mut *me.pending_recovery.lock().unwrap());
            for dir in dirs {
                if me.shutting_down.load(SeqCst) {
                    break;
                }
                me.recover_dir(&dir);
            }
        });
    }

    /// Kümmert sich um halbfertige Dateien abgebrochener Speichervorgänge (z. B. wurde RustClip
    /// mitten im Zusammenfügen beendet). Das Zusammenfügen läuft in einem eigenen FFmpeg weiter
    /// und wird oft noch fertig, nur das Umbenennen fehlt dann: Kann ffprobe die Datei lesen,
    /// bekommt sie ihren richtigen Namen. Liegt der Merkzettel einer Aufnahme noch da, wird sie
    /// ohnehin neu gespeichert, ihre halbe Datei fliegt weg; ebenso alles, was ffprobe nicht
    /// lesen kann. Nur alte Dateien: Eine zweite Instanz im Testmodus könnte gerade schreiben.
    fn cleanup_partial_outputs(&self) {
        let dir = self.settings().output_dir;
        let Ok(entries) = fs::read_dir(&dir) else { return };
        let ff = self.ffmpeg_path();
        let ffprobe = ff.as_deref().and_then(ffmpeg::find_ffprobe);
        let pending = self.pending_recovery.lock().unwrap().clone();
        let marked: Vec<String> = pending.iter().flat_map(|d| read_markers(d)).map(|(_, m)| m.stamp).collect();
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Some(base) = name.strip_suffix(".part.mp4") else { continue };
            let stale = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > Duration::from_secs(120));
            if !stale {
                continue;
            }
            let path = e.path();
            let readable = || ffprobe.as_deref().map(|p| ffmpeg::probe_duration(p, &path).is_some());
            match partial_file_action(base, &marked, readable) {
                PartialFile::Keep => {}
                PartialFile::Delete => {
                    log(&format!("Lösche Rest eines abgebrochenen Speichervorgangs: {name}"));
                    let _ = fs::remove_file(&path);
                }
                PartialFile::Rename => {
                    let (prefix, stamp) = base.split_once('_').unwrap_or((base, ""));
                    let target = unique_path(&dir, prefix, stamp);
                    match fs::rename(&path, &target) {
                        Ok(()) => {
                            let kind = if prefix == "Clip" { SavedKind::Clip } else { SavedKind::Recording };
                            if let Some(ff) = &ff {
                                self.report_saved(saved_info(ff, target, kind), "Wiederhergestellt");
                            }
                        }
                        Err(e) => log(&format!("{name} nicht umbenennbar: {e}")),
                    }
                }
            }
        }
    }

    /// Speichert die Aufnahmen aus dem Puffer eines früheren Laufs nachträglich (siehe
    /// Merkzettel). Gelingt alles, verschwindet der Puffer; sonst bleibt er für den nächsten Start.
    fn recover_dir(&self, dir: &Path) {
        let Some(ff) = self.ffmpeg_path() else { return };
        let segs = recorder::list_segments(dir);
        for (path, marker) in read_markers(dir) {
            if self.shutting_down.load(SeqCst) {
                return;
            }
            let chosen = recording_selection(&segs, marker.first, marker.last);
            let (Some(&(first, _)), Some(&(last, _))) = (chosen.first(), chosen.last()) else {
                log(&format!("Merkzettel ohne Segmente entfernt: {}", path.display()));
                let _ = fs::remove_file(&path);
                continue;
            };
            log(&format!("Speichere Aufnahme {} nachträglich ({} Segmente)", marker.stamp, chosen.len()));
            let _saving = self.begin_saving(dir, first, last);
            let out = unique_path(&self.settings().output_dir, "Aufnahme", &marker.stamp);
            let names: Vec<String> = chosen.into_iter().map(|(_, name)| name).collect();
            match ffmpeg::remux_clip(&ff, dir, &names, &out) {
                Ok(()) => {
                    let _ = fs::remove_file(&path);
                    self.report_saved(saved_info(&ff, out, SavedKind::Recording), "Aufnahme nachträglich gespeichert");
                }
                Err(e) => {
                    log(&format!("Aufnahme {} nicht nachträglich speicherbar: {e}", marker.stamp));
                    self.say(
                        false,
                        format!(
                            "Eine frühere Aufnahme ließ sich nicht speichern: {e}\nDie Rohdaten bleiben \
                             erhalten, RustClip versucht es beim nächsten Start erneut."
                        ),
                    );
                }
            }
        }
        if read_markers(dir).is_empty() {
            let _ = fs::remove_dir_all(dir);
        }
    }

    /// Startet die Hintergrund-Threads: FFmpeg suchen, Encoder testen, Aufnahme starten, überwachen.
    pub fn boot(self: &Arc<Self>) {
        if let Some(rx) = self.cmd_rx.lock().unwrap().take() {
            let me = self.clone();
            let _ = thread::Builder::new().name("save-worker".into()).spawn(move || me.worker(rx));
        }
        let me = self.clone();
        let _ = thread::Builder::new().name("supervisor".into()).spawn(move || {
            me.initialize();
            while !me.shutting_down.load(SeqCst) {
                thread::sleep(Duration::from_millis(500));
                me.supervise_tick();
            }
        });
    }

    /// FFmpeg suchen und Encoder testen, danach die Aufnahme starten. Läuft nie doppelt.
    fn initialize(&self) {
        if self.initializing.swap(true, SeqCst) {
            return;
        }
        // Zwischen der Prüfung des Aufrufers und hier kann ein anderer Thread die Erkennung
        // abgeschlossen haben: dann nicht alles noch einmal testen (und den Status nicht auf
        // „Startet“ zurücksetzen, während schon aufgenommen wird).
        let ready = self.encoders_ready() || self.detect();
        self.initializing.store(false, SeqCst);
        if ready {
            self.reconcile();
        }
    }

    fn detect(&self) -> bool {
        self.set_state(RecState::Initializing);
        let Some(ff) = ffmpeg::find_ffmpeg() else {
            *self.ffmpeg_searched.lock().unwrap() = Some(Instant::now());
            self.set_state(RecState::Error(
                "FFmpeg wurde nicht gefunden. Installiere es mit „winget install Gyan.FFmpeg“ \
                 oder lege ffmpeg.exe neben rustclip.exe. RustClip sucht alle paar Sekunden danach."
                    .into(),
            ));
            return false;
        };
        log(&format!("FFmpeg: {}", ff.display()));
        *self.ffmpeg.lock().unwrap() = Some(ff.clone());
        self.start_recovery();
        let encoders = ffmpeg::detect_encoders(&ff);
        log(&format!("Funktionierende Encoder: {encoders:?}"));
        let found = !encoders.is_empty();
        self.update_status(|s| s.available = encoders.clone());
        *self.encoders.lock().unwrap() = Some(encoders);
        if !found {
            self.set_state(RecState::Error(
                "Kein funktionierender H.264-Encoder gefunden. Ist der Grafiktreiber aktuell?".into(),
            ));
        }
        found
    }

    /// Solange FFmpeg fehlt: alle paar Sekunden still nachsehen, ob es inzwischen da ist (z. B.
    /// gerade mit winget installiert), ohne dass der Status dabei flackert.
    fn retry_ffmpeg_search(&self) {
        if self.paused.load(SeqCst) || self.initializing.load(SeqCst) || self.ffmpeg_path().is_some() {
            return;
        }
        {
            let mut searched = self.ffmpeg_searched.lock().unwrap();
            if searched.is_some_and(|t| t.elapsed() < FFMPEG_RETRY) {
                return;
            }
            *searched = Some(Instant::now());
        }
        if ffmpeg::find_ffmpeg().is_some() {
            log("FFmpeg ist jetzt vorhanden");
            self.initialize();
        }
    }

    /// Bringt die Aufnahme in den Zustand, den `paused` verlangt. Läuft unter `restart_lock`
    /// und liest `paused` erst dort: Bei schnellem Pausieren/Fortsetzen gewinnt so immer
    /// der zuletzt gewählte Zustand.
    fn reconcile(&self) {
        if self.shutting_down.load(SeqCst) {
            return;
        }
        if !self.paused.load(SeqCst) && !self.encoders_ready() {
            // FFmpeg fehlte beim Start oder kein Encoder ging: beim Fortsetzen neu suchen.
            self.initialize();
            return;
        }
        let _serial = self.restart_lock.lock().unwrap();
        if self.shutting_down.load(SeqCst) {
            return;
        }
        if self.paused.load(SeqCst) {
            *self.restart_at.lock().unwrap() = None;
            // Pausieren beendet auch eine Aufnahme, die nach einem Ausfall auf den neuen Puffer wartet.
            self.end_resume();
            self.retire_recorder("die Aufnahme pausiert wurde");
            self.update_status(|s| {
                s.state = RecState::Paused;
                s.buffered_secs = 0;
            });
        } else if self.recorder.lock().unwrap().is_none() && self.restart_at.lock().unwrap().is_none() {
            self.start_locked();
        }
    }

    /// Nimmt den laufenden Recorder heraus und beendet ihn.
    fn retire_recorder(&self, why: &str) {
        let old = self.recorder.lock().unwrap().take();
        if let Some(old) = old {
            self.dispose(old, why, false);
        }
    }

    /// Beendet einen Recorder, der schon aus `self.recorder` genommen ist (neue Clips und
    /// Aufnahmen finden ihn also nicht mehr). FFmpeg stoppt sofort. Eine dazugehörige normale
    /// Aufnahme wird gespeichert; mit `resume` (automatischer Neustart nach einem Ausfall) geht
    /// sie danach im neuen Puffer als nächster Teil weiter. Das Speichern, das Warten auf Clips
    /// aus diesem Puffer und das Löschen des Puffers laufen im Hintergrund: Pause, Neustart und
    /// Beenden halten oft `restart_lock` und sollen darauf nicht warten.
    fn dispose(&self, mut old: Recorder, why: &str, resume: bool) {
        old.stop();
        let dir = old.run_dir().to_path_buf();
        drop(old);
        let finish = {
            let mut m = self.manual.lock().unwrap();
            // Erst hier, unter der Sperre, nachsehen: `old.stop()` dauert einen Moment, und wer
            // inzwischen pausiert oder beendet, setzt sein Flag vor `end_resume` (gleiche Sperre).
            // So bleibt keine Fortsetzung übrig, die niemand mehr beendet.
            let resume =
                resume && !self.paused.load(SeqCst) && !self.shutting_down.load(SeqCst) && !self.exit_pending.load(SeqCst);
            let taken = m.active.take_if(|r| r.run_dir == dir);
            taken.map(|rec| {
                if resume {
                    m.resume = Some(Resume { base_stamp: rec.base_stamp.clone(), part: rec.part + 1 });
                }
                // Noch unter der Sperre: Die Segmente sind geschützt, bevor jemand sieht, dass
                // keine Aufnahme mehr läuft.
                self.finish_job(rec, true, resume)
            })
        };
        if let Some(job) = &finish {
            log(&format!("Normale Aufnahme wird gespeichert, weil {why}"));
            if !job.continues {
                self.update_status(|s| s.recording_since = None);
            }
        }
        self.spawn_background("dispose", move |me| {
            if let Some(job) = finish {
                me.finalize(job);
            }
            me.wait_for_saves_from(&dir);
            me.remove_buffer(&dir);
        });
    }

    /// Löscht einen Puffer, den niemand mehr braucht. Liegen darin Merkzettel nicht
    /// gespeicherter Aufnahmen, bleiben deren Segmente (und nur die) für den nächsten Start.
    fn remove_buffer(&self, dir: &Path) {
        self.kept.lock().unwrap().retain(|(d, _, _)| d != dir);
        let markers = read_markers(dir);
        if markers.is_empty() {
            let _ = fs::remove_dir_all(dir);
            return;
        }
        let ranges: Vec<(u64, u64)> = markers.iter().map(|(_, m)| m.range()).collect();
        for (num, name) in recorder::list_segments(dir) {
            if !is_protected(num, None, &ranges) {
                let _ = fs::remove_file(dir.join(name));
            }
        }
        log(&format!("Puffer mit nicht gespeicherter Aufnahme bleibt für den nächsten Start: {}", dir.display()));
    }

    /// Neustart mit den aktuellen Einstellungen. Der alte Puffer wird verworfen.
    fn start_recorder(&self) {
        let _serial = self.restart_lock.lock().unwrap();
        self.start_locked();
    }

    /// Wie `start_recorder`, aber der Aufrufer hält `restart_lock` schon.
    fn start_locked(&self) {
        if self.shutting_down.load(SeqCst) {
            return;
        }
        *self.restart_at.lock().unwrap() = None;
        self.retire_recorder("die Aufnahme neu gestartet wurde");
        if self.paused.load(SeqCst) {
            self.update_status(|s| {
                s.state = RecState::Paused;
                s.buffered_secs = 0;
            });
            return;
        }
        let Some(ff) = self.ffmpeg_path() else { return };
        let encoders = self.encoders.lock().unwrap().clone().unwrap_or_default();
        let s = self.settings();
        let encoder = match Encoder::from_choice(s.encoder) {
            None => {
                let pick = {
                    let demoted = self.demoted.lock().unwrap();
                    encoders.iter().find(|e| !demoted.contains(e)).or(encoders.first()).copied()
                };
                match pick {
                    Some(e) => e,
                    None => {
                        self.set_state(RecState::Error("Kein funktionierender H.264-Encoder gefunden.".into()));
                        return;
                    }
                }
            }
            Some(e) if encoders.contains(&e) => e,
            Some(e) => {
                self.set_state(RecState::Error(format!(
                    "{} ist auf diesem PC nicht verfügbar. Stell den Encoder auf „Automatisch“.",
                    e.label()
                )));
                return;
            }
        };
        let plan = plan_video(&s);
        // Ein noch freier Ordner: Der Puffer eines früheren Laufs mit derselben Prozessnummer
        // kann noch eine nicht gespeicherte Aufnahme enthalten.
        let run_dir = loop {
            let run = self.run_counter.fetch_add(1, SeqCst);
            let dir = self.buffer_root.join(format!("run_{}_{}", std::process::id(), run));
            if !dir.exists() {
                break dir;
            }
        };
        let cfg = RecorderConfig {
            ffmpeg: ff,
            run_dir,
            video: VideoParams {
                encoder,
                fps: s.fps,
                kbps: plan.kbps,
                scale_to_height: plan.scale_to_height,
                monitor: s.monitor,
            },
            audio: s.record_audio,
            audio_source: s.audio_source,
        };
        match Recorder::start(&cfg) {
            Ok(rec) => {
                *self.watch.lock().unwrap() = None;
                *self.recorder.lock().unwrap() = Some(rec);
                self.update_status(|st| {
                    st.state = RecState::Starting;
                    st.encoder = Some(encoder);
                    st.buffered_secs = 0;
                    st.audio_note = None;
                    st.video_kbps = plan.kbps;
                });
            }
            Err(e) => {
                log(&format!("Aufnahme-Start fehlgeschlagen: {e}"));
                self.schedule_restart(e, None, true);
            }
        }
    }

    /// Neustart nach einer Pause, die mit jedem schnellen Fehlschlag wächst (2, 4, 8, 16,
    /// dann alle 30 s). Gibt nie auf: Nach Standby, Treiber-Update oder einem Spiel im
    /// exklusiven Vollbild läuft die Aufnahme so von selbst wieder an. Mit `count == false`
    /// (sicherer Desktop) zählt der Fehlschlag nicht, die Pause wächst dann nicht.
    fn schedule_restart(&self, err: String, uptime: Option<Duration>, count: bool) {
        let stable = uptime.is_some_and(|u| u > STABLE_RUN);
        if stable {
            // Die Aufnahme lief eine Weile: Ein zurückgestufter Encoder bekommt wieder eine Chance.
            self.demoted.lock().unwrap().clear();
        }
        let failures = if stable {
            self.quick_failures.store(1, SeqCst);
            1
        } else if count {
            self.quick_failures.fetch_add(1, SeqCst) + 1
        } else {
            self.quick_failures.load(SeqCst).max(1)
        };
        let wait = backoff_secs(failures);
        *self.restart_at.lock().unwrap() = Some(Instant::now() + Duration::from_secs(wait));
        self.set_state(if failures >= 5 {
            RecState::Error(format!("{err}\nNeuer Versuch alle {wait} Sekunden."))
        } else {
            RecState::Restarting(err)
        });
    }

    /// Wächter: Kommen noch neue Segmente? FFmpeg kann hängen bleiben, ohne sich zu beenden
    /// (z. B. wenn die Bildschirmaufnahme nach dem Standby keine Bilder mehr liefert).
    fn check_progress(&self, rec: &Recorder, newest: Option<u64>) -> Option<String> {
        let now = Instant::now();
        let mut guard = self.watch.lock().unwrap();
        if guard.as_ref().is_none_or(|w| w.run_dir != rec.run_dir()) {
            *guard = Some(Watch { run_dir: rec.run_dir().to_path_buf(), newest, since: now });
            return None;
        }
        let w = guard.as_mut()?;
        if w.newest != newest {
            w.newest = newest;
            w.since = now;
            return None;
        }
        let stalled = now.saturating_duration_since(w.since);
        if newest.is_some() && rec.is_capturing() {
            (stalled > STALL_LIMIT)
                .then(|| format!("Die Aufnahme hing (seit {} s kein neues Bild), sie startet neu.", stalled.as_secs()))
        } else {
            (stalled > START_LIMIT).then(|| "FFmpeg liefert auch nach 20 Sekunden keine Bilder.".to_string())
        }
    }

    /// Läuft alle 0,5 s: alte Segmente löschen, Status aktualisieren, abgestürzte oder
    /// hängende Aufnahmen neu starten, eine unterbrochene normale Aufnahme fortsetzen.
    fn supervise_tick(&self) {
        let clip_secs = self.settings.lock().unwrap().clip_seconds;
        let mut died: Option<(String, Recorder)> = None;
        let mut snapshot: Option<(bool, u32, Option<String>)> = None;
        let mut resumed = None;
        {
            let mut guard = self.recorder.lock().unwrap();
            let mut failure = guard.as_mut().and_then(|rec| rec.poll_exit());
            if failure.is_none() {
                if let Some(rec) = guard.as_ref() {
                    let segs = rec.segments();
                    failure = self.check_progress(rec, segs.last().map(|(n, _)| *n));
                    if failure.is_none() {
                        let capturing = rec.is_capturing();
                        if capturing {
                            resumed = self.resume_manual(rec, &segs);
                        }
                        self.trim(rec, clip_secs);
                        let buffered = ((segs.len() as u32).saturating_sub(1) * SEGMENT_SECS).min(clip_secs);
                        snapshot = Some((capturing, buffered, rec.audio_status()));
                    }
                }
            }
            if let Some(err) = failure {
                if let Some(dead) = guard.take() {
                    died = Some((err, dead));
                }
            }
        }
        if let Some(part) = resumed {
            log(&format!("Normale Aufnahme läuft im neuen Puffer weiter (Teil {part})"));
        }
        if let Some((capturing, buffered, audio)) = snapshot {
            self.update_status(|s| {
                // Auch „Initializing“: Lief die Erkennung noch einmal, während schon aufgenommen
                // wurde, bliebe der Status sonst dort stehen.
                let starting = matches!(s.state, RecState::Starting | RecState::Restarting(_) | RecState::Initializing);
                if capturing && starting {
                    s.state = RecState::Recording;
                }
                s.buffered_secs = buffered;
                s.audio_note = audio;
            });
        }
        if let Some((err, dead)) = died {
            self.handle_failure(err, dead);
        }
        self.restart_if_due();
        self.retry_ffmpeg_search();
    }

    /// Löscht alte Segmente des laufenden Puffers: Clip-Länge + 3 Segmente Reserve bleiben (das
    /// neueste wird gerade geschrieben), dazu alles ab dem Start einer laufenden normalen
    /// Aufnahme, alles, was gerade gespeichert wird, und Aufnahmen, die sich nicht speichern ließen.
    fn trim(&self, rec: &Recorder, clip_secs: u32) {
        let dir = rec.run_dir();
        let open_from = {
            let m = self.manual.lock().unwrap();
            match (&m.active, &m.resume) {
                (Some(a), _) if a.run_dir == dir => Some(a.first_seg),
                // Eine unterbrochene Aufnahme wartet auf diesen Puffer: noch nichts löschen.
                (None, Some(_)) => Some(0),
                _ => None,
            }
        };
        let mut ranges: Vec<(u64, u64)> = {
            let pins = self.pins.lock().unwrap();
            pins.list.iter().filter(|p| p.run_dir == dir).map(|p| (p.first, p.last)).collect()
        };
        ranges.extend(self.kept.lock().unwrap().iter().filter(|(d, _, _)| d == dir).map(|&(_, a, b)| (a, b)));
        rec.trim_buffer((clip_secs.div_ceil(SEGMENT_SECS) + 3) as usize, |n| is_protected(n, open_from, &ranges));
    }

    /// Nach einem automatischen Neustart: die unterbrochene normale Aufnahme im neuen Puffer
    /// fortsetzen, sobald er Bilder liefert (ab seinem ersten Segment). Gibt die Teilnummer zurück.
    fn resume_manual(&self, rec: &Recorder, segs: &[(u64, String)]) -> Option<u32> {
        let &(first, _) = segs.first()?;
        let mut m = self.manual.lock().unwrap();
        if m.active.is_some() {
            return None;
        }
        let r = m.resume.take()?;
        m.active = Some(ManualRec::begin(rec.run_dir(), first, r.base_stamp, r.part));
        Some(r.part)
    }

    /// Startet die Aufnahme neu, wenn es so weit ist. Auf dem sicheren Desktop (UAC-Abfrage,
    /// Sperrbildschirm) scheitert jeder Start: dann bis zu `DESKTOP_WAIT` warten, bis er weg
    /// ist, statt FFmpeg alle paar Sekunden vergeblich zu starten. Danach geht es sofort los.
    fn restart_if_due(&self) {
        let Some(at) = *self.restart_at.lock().unwrap() else { return };
        let now = Instant::now();
        if now < at || (now < at + DESKTOP_WAIT && !winutil::input_desktop_accessible()) {
            return;
        }
        {
            let mut r = self.restart_at.lock().unwrap();
            if *r != Some(at) {
                return;
            }
            *r = None;
        }
        if !self.paused.load(SeqCst) {
            self.start_recorder();
        }
    }

    /// FFmpeg ist abgestürzt oder hängt. Den alten Puffer im Hintergrund aufräumen (eine
    /// laufende normale Aufnahme wird vorher gespeichert und geht im neuen Puffer weiter) und
    /// mit wachsender Pause neu starten.
    fn handle_failure(&self, err: String, dead: Recorder) {
        log(&err);
        let uptime = dead.uptime();
        let capturing = dead.is_capturing();
        let produced = !recorder::list_segments(dead.run_dir()).is_empty();
        let ending = self.paused.load(SeqCst) || self.shutting_down.load(SeqCst);
        let resume = !ending && !self.exit_pending.load(SeqCst);
        self.dispose(dead, "FFmpeg unerwartet beendet wurde", resume);
        // Noch einmal nach dem Aufräumen: Wer währenddessen pausiert oder beendet hat, will keinen
        // Neustart (und keinen Status „Startet neu“ statt „Pausiert“).
        if ending || self.paused.load(SeqCst) || self.shutting_down.load(SeqCst) {
            return;
        }
        let auto = self.settings().encoder == EncoderChoice::Auto;
        let verdict = judge_failure(winutil::input_desktop_accessible(), auto, capturing, produced, uptime);
        if verdict == Verdict::Demote {
            // Der Encoder bekam Bilder und lieferte doch keins: beim nächsten Mal einen anderen nehmen.
            let current = self.status.lock().unwrap().encoder;
            if let Some(enc) = current {
                let available = self.encoders.lock().unwrap().clone().unwrap_or_default();
                let mut demoted = self.demoted.lock().unwrap();
                if !demoted.contains(&enc) && available.iter().any(|e| *e != enc && !demoted.contains(e)) {
                    demoted.push(enc);
                    log(&format!("{} liefert keine Bilder, nächster Versuch mit einem anderen Encoder", enc.label()));
                }
            }
        }
        self.schedule_restart(err, Some(uptime), verdict != Verdict::SecureDesktop);
    }

    /// Übernimmt neue Einstellungen. Betreffen sie FFmpeg, startet die Aufnahme neu.
    pub fn apply_settings(self: &Arc<Self>, mut new: Settings) {
        new.sanitize();
        let restart = {
            let mut cur = self.settings.lock().unwrap();
            let r = cur.needs_restart(&new);
            *cur = new;
            r
        };
        if restart && self.encoders_ready() && !self.paused.load(SeqCst) {
            self.quick_failures.store(0, SeqCst);
            self.demoted.lock().unwrap().clear();
            self.set_state(RecState::Restarting("Einstellungen geändert".into()));
            let generation = self.restart_gen.fetch_add(1, SeqCst) + 1;
            let me = self.clone();
            thread::spawn(move || {
                let _serial = me.restart_lock.lock().unwrap();
                // Kamen inzwischen weitere Änderungen, startet nur deren Thread neu (einmal statt mehrfach).
                if me.restart_gen.load(SeqCst) == generation {
                    // Neue Einstellungen beenden auch eine Aufnahme, die nach einem Ausfall wartet.
                    me.end_resume();
                    me.start_locked();
                }
            });
        }
    }

    pub fn set_paused(self: &Arc<Self>, paused: bool) {
        self.paused.store(paused, SeqCst);
        *self.restart_at.lock().unwrap() = None;
        if paused {
            self.set_state(RecState::Paused);
        } else {
            self.quick_failures.store(0, SeqCst);
            // Beim Fortsetzen bekommt auch ein zurückgestufter Encoder wieder eine Chance.
            self.demoted.lock().unwrap().clear();
            self.set_state(RecState::Starting);
        }
        let me = self.clone();
        thread::spawn(move || me.reconcile());
    }

    /// Hotkey oder Knopf: die letzten X Sekunden als Clip speichern. Welche Segmente das sind,
    /// steht sofort fest: Auch wenn gerade noch etwas anderes gespeichert wird, enthält der
    /// Clip die Sekunden vor dem Tastendruck.
    pub fn request_clip(&self) {
        let at = Instant::now();
        let job = self.prepare_clip();
        self.send(Command::Clip(at, job));
    }

    fn send(&self, cmd: Command) {
        let result = self.cmd_tx.lock().unwrap().send(cmd);
        // Erst ohne Sperre verwerfen: Ein nicht mehr zustellbarer Clip gibt dabei seine Segmente frei.
        drop(result);
    }

    fn prepare_clip(&self) -> Result<ClipJob, String> {
        let clip_seconds = self.settings.lock().unwrap().clip_seconds;
        let guard = self.recorder.lock().unwrap();
        let rec = guard.as_ref().ok_or_else(|| "Die Aufnahme läuft gerade nicht.".to_string())?;
        if !rec.is_capturing() {
            return Err("Die Aufnahme startet noch, versuch es gleich nochmal.".into());
        }
        let segs = rec.segments();
        let chosen = clip_selection(&segs, clip_seconds);
        let (Some(&(first, _)), Some(&(last, _))) = (chosen.first(), chosen.last()) else {
            return Err("Im Puffer ist noch nichts. Warte ein paar Sekunden.".into());
        };
        // Noch unter der Sperre: Ab jetzt löscht niemand diese Segmente.
        let saving = self.begin_saving(rec.run_dir(), first, last);
        Ok(ClipJob {
            run_dir: rec.run_dir().to_path_buf(),
            names: chosen.iter().map(|(_, name)| name.clone()).collect(),
            stamp: winutil::timestamp_for_filename(),
            _saving: saving,
        })
    }

    /// Hotkey oder Knopf: normale Aufnahme starten bzw. stoppen und speichern. Eine neue
    /// Aufnahme beginnt bei dem Segment, das beim Tastendruck geschrieben wurde.
    pub fn toggle_recording(&self) {
        let at = Instant::now();
        let from = self
            .recorder
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|rec| rec.segments().last().map(|(n, _)| (rec.run_dir().to_path_buf(), *n)));
        let stamp = winutil::timestamp_for_filename();
        self.send(Command::ToggleRecording { at, from, stamp });
    }

    /// Knopf: laufende Aufnahme beenden, mit oder ohne Speichern.
    pub fn stop_recording(&self, save: bool) {
        self.send(Command::StopRecording { save });
    }

    fn worker(&self, rx: Receiver<Command>) {
        let mut last_clip: Option<Instant> = None;
        let mut last_toggle: Option<Instant> = None;
        let too_soon = |last: Option<Instant>, at: Instant, ms: u64| {
            last.is_some_and(|t| at.saturating_duration_since(t) < Duration::from_millis(ms))
        };
        while let Ok(cmd) = rx.recv() {
            // Beim Beenden nur noch Clips speichern, deren Segmente schon feststehen: Sie zählen
            // als Speichervorgang, und `shutdown` wartet auf sie. Aufnahmen beendet `shutdown` selbst.
            if self.shutting_down.load(SeqCst) && !matches!(cmd, Command::Clip(_, Ok(_))) {
                continue;
            }
            match cmd {
                Command::Clip(at, job) => {
                    // Doppelte Tastendrücke innerhalb von 1,5 s ergeben nur einen Clip. Ging der
                    // Clip schief, zählt der Druck nicht: Ein sofortiger zweiter Versuch geht durch.
                    if too_soon(last_clip, at, 1500) {
                        continue;
                    }
                    if self.clip_and_report(job) {
                        last_clip = Some(at);
                    }
                }
                Command::ToggleRecording { at, from, stamp } => {
                    if too_soon(last_toggle, at, 1000) {
                        continue;
                    }
                    if self.is_recording() {
                        last_toggle = Some(at);
                        self.stop_manual(true);
                    } else if self.exit_pending.load(SeqCst) {
                        // Das Fenster schließt gleich: keine neue Aufnahme mehr anfangen.
                        log("Aufnahme-Hotkey ignoriert: RustClip wird gerade beendet");
                    } else {
                        match self.start_manual(from, stamp, at) {
                            Ok(()) => {
                                last_toggle = Some(at);
                                self.signal(Cue::Started);
                            }
                            Err(e) => {
                                self.say(false, e);
                                self.signal(Cue::Failed);
                            }
                        }
                    }
                }
                Command::StopRecording { save } => self.stop_manual(save),
            }
        }
    }

    /// Spielt den Ton für `cue`, wenn Töne an sind (RustClips eigener, ein eigener Sound oder der
    /// von Windows, je nach Einstellung).
    fn signal(&self, cue: Cue) {
        sound::play(cue, &self.settings());
    }

    /// Speichert einen Clip und meldet das Ergebnis. true = gespeichert.
    fn clip_and_report(&self, job: Result<ClipJob, String>) -> bool {
        let result = job.and_then(|job| self.save_clip(job));
        let ok = result.is_ok();
        match result {
            Ok(info) => self.report_saved(info, "Clip gespeichert"),
            Err(e) => {
                log(&format!("Clip fehlgeschlagen: {e}"));
                self.say(false, e);
            }
        }
        self.signal(Cue::result(ok));
        ok
    }

    fn report_saved(&self, info: ClipInfo, what: &str) {
        let name = info.path.file_name().unwrap_or_default().to_string_lossy().to_string();
        let len = info.seconds.map(|x| format!("{}, ", format_duration(x))).unwrap_or_default();
        let text = format!("{what}: {name} ({len}{})", format_size(info.bytes));
        log(&format!("{text} -> {}", info.path.display()));
        self.update_status(|st| {
            st.message = Some((true, text));
            st.message_at = Some(Instant::now());
            st.recent.insert(0, info);
            st.recent.truncate(8);
            st.saved_counter += 1;
        });
    }

    fn save_clip(&self, job: ClipJob) -> Result<ClipInfo, String> {
        let ff = self.ffmpeg_path().ok_or_else(|| "FFmpeg fehlt.".to_string())?;
        let out = unique_path(&self.settings().output_dir, "Clip", &job.stamp);
        ffmpeg::remux_clip(&ff, &job.run_dir, &job.names, &out)?;
        Ok(saved_info(&ff, out, SavedKind::Clip))
    }

    fn start_manual(&self, from: Option<(PathBuf, u64)>, stamp: String, at: Instant) -> Result<(), String> {
        {
            let rec_guard = self.recorder.lock().unwrap();
            let rec = rec_guard
                .as_ref()
                .ok_or_else(|| "Die Aufnahme läuft gerade nicht (pausiert oder Fehler).".to_string())?;
            if !rec.is_capturing() {
                return Err("Die Aufnahme startet noch, versuch es gleich nochmal.".into());
            }
            // Ab dem Segment, das beim Tastendruck geschrieben wurde: Die Aufnahme beginnt also
            // bis zu 2 Sekunden davor (geschnitten wird nur an Keyframes).
            let newest = rec.segments().last().map(|(n, _)| *n).unwrap_or(0);
            let first_seg = match from {
                Some((dir, seg)) if dir == rec.run_dir() => seg.min(newest),
                _ => newest,
            };
            let mut m = self.manual.lock().unwrap();
            if m.active.is_some() || m.resume.is_some() {
                return Ok(());
            }
            // Noch einmal unter der Sperre: Kam `set_exit_pending` seit der Prüfung im Befehls-Thread,
            // würde eine jetzt gestartete Aufnahme das Schließen für immer aufhalten.
            if self.exit_pending.load(SeqCst) {
                return Err("RustClip wird gerade beendet, eine neue Aufnahme startet nicht mehr.".into());
            }
            m.active = Some(ManualRec::begin(rec.run_dir(), first_seg, stamp, 1));
        }
        log("Normale Aufnahme gestartet");
        self.update_status(|s| {
            s.recording_since = Some(at);
            s.message = Some((true, "Aufnahme gestartet".into()));
            s.message_at = Some(Instant::now());
        });
        Ok(())
    }

    /// Beendet die laufende normale Aufnahme (Knopf oder Hotkey). Gespeichert wird im
    /// Hintergrund: Clips und neue Aufnahmen müssen nicht darauf warten.
    fn stop_manual(&self, save: bool) {
        let (job, resumed) = {
            let mut m = self.manual.lock().unwrap();
            let resumed = m.resume.take().is_some();
            // Noch unter der Sperre: Wer danach sieht, dass keine Aufnahme mehr läuft, sieht
            // auch den Speichervorgang und löscht ihre Segmente nicht.
            let job = m.active.take().map(|rec| self.finish_job(rec, save, false));
            (job, resumed)
        };
        if job.is_none() && !resumed {
            return;
        }
        self.update_status(|s| s.recording_since = None);
        match job {
            Some(job) if job.save && job.last.is_some() => {
                self.spawn_background("finalize", move |me| me.finalize(job));
            }
            Some(job) => self.finalize(job),
            None => {
                // Die Aufnahme wartete nach einem Ausfall auf den neuen Puffer, ihre Teile sind gespeichert.
                log("Unterbrochene Aufnahme beendet");
                self.say(true, "Aufnahme beendet".into());
                self.signal(Cue::Saved);
            }
        }
    }

    /// Beendet eine Aufnahme, die nach einem Ausfall auf den neuen Puffer wartet (Pause, neue
    /// Einstellungen, Beenden). Ihre bisherigen Teile sind schon gespeichert.
    fn end_resume(&self) {
        let ended = {
            let mut m = self.manual.lock().unwrap();
            m.resume.take().is_some() && m.active.is_none()
        };
        if ended {
            log("Unterbrochene Aufnahme beendet");
            self.update_status(|s| s.recording_since = None);
        }
    }

    /// Schließt eine Aufnahme ab, die der Aufrufer gerade aus `manual` genommen hat (er hält
    /// die Sperre noch): ihr letztes Segment festhalten, auch im Merkzettel, und ihre Segmente
    /// schützen, bis sie gespeichert ist.
    fn finish_job(&self, mut rec: ManualRec, save: bool, continues: bool) -> Finish {
        let last = recorder::list_segments(&rec.run_dir).last().map(|(n, _)| *n).filter(|&n| n >= rec.first_seg);
        let saving = match (save, last) {
            (true, Some(last)) => {
                rec.mark_last(last);
                Some(self.begin_saving(&rec.run_dir, rec.first_seg, last))
            }
            _ => None,
        };
        Finish { rec, last, save, continues, _saving: saving }
    }

    /// Speichert (oder verwirft) eine beendete Aufnahme. Scheitert das Speichern, bleiben
    /// Segmente und Merkzettel erhalten, und RustClip versucht es beim nächsten Start erneut.
    fn finalize(&self, job: Finish) {
        let Finish { rec, last, save, continues, _saving } = job;
        if !save {
            rec.remove_marker();
            log("Normale Aufnahme verworfen");
            self.say(true, "Aufnahme verworfen".into());
            return;
        }
        let names = recording_selection(&recorder::list_segments(&rec.run_dir), rec.first_seg, last);
        let Some(&(last, _)) = names.last() else {
            rec.remove_marker();
            log("Aufnahme speichern fehlgeschlagen: Die Aufnahme ist leer.");
            self.say_save_failure("Aufnahme nicht gespeichert: Die Aufnahme ist leer.".into());
            self.signal(Cue::Failed);
            return;
        };
        let result = self.save_recording(&rec.run_dir, &names, &rec.stamp());
        let ok = result.is_ok();
        match result {
            Ok(info) => {
                rec.remove_marker();
                let what = if continues { "Teil gespeichert, die Aufnahme läuft weiter" } else { "Aufnahme gespeichert" };
                self.report_saved(info, what);
            }
            Err(e) => {
                // Nicht freigeben: Die Segmente bleiben geschützt (auch nachdem `_saving` fällt),
                // der Merkzettel kennt schon das letzte Segment.
                self.kept.lock().unwrap().push((rec.run_dir.clone(), rec.first_seg, last));
                log(&format!("Aufnahme speichern fehlgeschlagen, Rohdaten bleiben erhalten: {e}"));
                self.say_save_failure(format!(
                    "Aufnahme nicht gespeichert: {e}\nDie Rohdaten bleiben erhalten, RustClip \
                     versucht es beim nächsten Start erneut."
                ));
            }
        }
        // Ein gespeicherter Teil einer weiterlaufenden Aufnahme macht keinen Ton: Sie läuft ja weiter.
        if !(ok && continues) {
            self.signal(Cue::result(ok));
        }
    }

    fn save_recording(&self, run_dir: &Path, segs: &[(u64, String)], stamp: &str) -> Result<ClipInfo, String> {
        let ff = self.ffmpeg_path().ok_or_else(|| "FFmpeg fehlt.".to_string())?;
        let out = unique_path(&self.settings().output_dir, "Aufnahme", stamp);
        let names: Vec<String> = segs.iter().map(|(_, name)| name.clone()).collect();
        ffmpeg::remux_clip(&ff, run_dir, &names, &out)?;
        Ok(saved_info(&ff, out, SavedKind::Recording))
    }

    /// Beim Beenden: keine Neustarts mehr, FFmpeg stoppen, eine laufende Aufnahme speichern
    /// und alles Speichern abwarten, ohne Zeitgrenze (abbrechen hieße, die Aufnahme zu
    /// verlieren). Danach sind die Puffer gelöscht, nur was sich nicht speichern ließ, bleibt
    /// für den nächsten Start.
    pub fn shutdown(&self) {
        self.shutting_down.store(true, SeqCst);
        // Keine neue Aufnahme mehr, und eine nach einem Ausfall unterbrochene geht nicht weiter.
        self.set_exit_pending();
        *self.restart_at.lock().unwrap() = None;
        // Lief der Befehls-Thread nie, lägen Clip-Aufträge sonst für immer in der Warteschlange
        // (verworfen erst ohne Sperre, dabei geben sie ihre Segmente frei).
        let unused = self.cmd_rx.lock().unwrap().take();
        drop(unused);
        {
            // Ein gerade laufender (Neu-)Start in einem anderen Thread soll erst fertig werden.
            let _serial = self.restart_lock.lock().unwrap();
            let old = self.recorder.lock().unwrap().take();
            if let Some(old) = old {
                self.dispose(old, "RustClip beendet wird", false);
            }
            // Eine Aufnahme ohne laufenden Puffer (sollte es nicht geben) ebenfalls speichern.
            self.stop_manual(true);
        }
        self.wait_for_background();
    }
}

/// Wartezeit vor dem n-ten Neustart in Folge: 2, 4, 8, 16, dann immer 30 Sekunden.
fn backoff_secs(failures: u32) -> u64 {
    (2u64 << failures.saturating_sub(1).min(4)).min(30)
}

/// Was ein Ausfall der Aufnahme bedeutet.
#[derive(Debug, PartialEq)]
enum Verdict {
    /// Auf dem sicheren Desktop (UAC-Abfrage, Sperrbildschirm) kann niemand aufnehmen: Der
    /// Fehlschlag zählt nicht, und kein Encoder ist schuld.
    SecureDesktop,
    /// Der Encoder bekam Bilder und lieferte trotzdem kein Segment: bei „Automatisch“ beim
    /// nächsten Start einen anderen nehmen.
    Demote,
    /// Ein gewöhnlicher Ausfall.
    Count,
}

/// FFmpeg öffnet erst die Eingänge (ddagrab) und danach den Encoder. Kam es nie bis zur
/// Aufnahme (`capturing`), lag es an der Bildquelle, nicht am Encoder.
fn judge_failure(desktop_accessible: bool, auto: bool, capturing: bool, produced: bool, uptime: Duration) -> Verdict {
    if !desktop_accessible {
        Verdict::SecureDesktop
    } else if auto && capturing && !produced && uptime < STABLE_RUN {
        Verdict::Demote
    } else {
        Verdict::Count
    }
}

/// Merkzettel einer normalen Aufnahme (Inhalt von `aufnahme_<stamp>.txt` im Puffer-Ordner).
#[derive(Clone, Debug, PartialEq)]
struct Marker {
    stamp: String,
    first: u64,
    /// Letztes Segment, sobald die Aufnahme beendet ist. Fehlt es (Absturz), gehört alles ab
    /// `first` dazu.
    last: Option<u64>,
}

impl Marker {
    fn to_text(&self) -> String {
        let mut text = format!("stamp={}\nfirst={}\n", self.stamp, self.first);
        if let Some(last) = self.last {
            text.push_str(&format!("last={last}\n"));
        }
        text
    }

    /// Liest einen Merkzettel. Fehlt der Inhalt oder ist er kaputt, gilt der Zeitstempel aus
    /// dem Dateinamen, und der ganze Puffer gehört zur Aufnahme.
    fn parse(text: &str, fallback_stamp: &str) -> Marker {
        let stamp = if valid_stamp(fallback_stamp) { fallback_stamp } else { "wiederhergestellt" };
        let mut m = Marker { stamp: stamp.to_string(), first: 0, last: None };
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else { continue };
            let value = value.trim();
            match key.trim() {
                "stamp" if valid_stamp(value) => m.stamp = value.to_string(),
                "first" => m.first = value.parse().unwrap_or(0),
                "last" => m.last = value.parse().ok(),
                _ => {}
            }
        }
        if m.last.is_some_and(|last| last < m.first) {
            m.last = None;
        }
        m
    }

    /// Die Segmente der Aufnahme als Bereich (erstes, letztes).
    fn range(&self) -> (u64, u64) {
        (self.first, self.last.unwrap_or(u64::MAX))
    }
}

/// Taugt der Text als Teil eines Dateinamens? (Zeitstempel wie 2026-12-18_22-13-05_Teil2)
fn valid_stamp(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Ein noch freier Name für einen Merkzettel (zwei Aufnahmen können in derselben Sekunde beginnen).
fn new_marker_path(run_dir: &Path, stamp: &str) -> PathBuf {
    let mut path = run_dir.join(format!("{MARKER_PREFIX}{stamp}{MARKER_EXT}"));
    let mut i = 2;
    while path.exists() {
        path = run_dir.join(format!("{MARKER_PREFIX}{stamp}_{i}{MARKER_EXT}"));
        i += 1;
    }
    path
}

/// Schreibt einen Merkzettel: erst unter Temp-Namen, dann umbenennen, damit nie ein halber da liegt.
fn write_marker(path: &Path, m: &Marker) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, m.to_text())?;
    fs::rename(&tmp, path)
}

/// Alle Merkzettel in einem Puffer-Ordner, nach erstem Segment sortiert.
fn read_markers(dir: &Path) -> Vec<(PathBuf, Marker)> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    let mut found: Vec<(PathBuf, Marker)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let stamp = name.strip_prefix(MARKER_PREFIX)?.strip_suffix(MARKER_EXT)?.to_string();
            let text = fs::read_to_string(e.path()).unwrap_or_default();
            Some((e.path(), Marker::parse(&text, &stamp)))
        })
        .collect();
    found.sort_by_key(|(_, m)| m.first);
    found
}

/// Die Segmente für einen Clip: genug ganze Segmente für `clip_seconds` und dazu das gerade
/// laufende (es endet beim Tastendruck).
fn clip_selection(segs: &[(u64, String)], clip_seconds: u32) -> &[(u64, String)] {
    let wanted = (clip_seconds.div_ceil(SEGMENT_SECS) + 1) as usize;
    &segs[segs.len().saturating_sub(wanted)..]
}

/// Die Segmente einer normalen Aufnahme: ab `first` bis einschließlich `last` (ohne `last`:
/// bis zum neuesten).
fn recording_selection(segs: &[(u64, String)], first: u64, last: Option<u64>) -> Vec<(u64, String)> {
    segs.iter().filter(|(n, _)| *n >= first && last.is_none_or(|l| *n <= l)).cloned().collect()
}

/// Muss das Segment `n` bleiben? Ja, wenn eine laufende Aufnahme es braucht (alles ab
/// `open_from`) oder es in einem der Bereiche `ranges` (erstes, letztes) liegt.
fn is_protected(n: u64, open_from: Option<u64>, ranges: &[(u64, u64)]) -> bool {
    open_from.is_some_and(|first| n >= first) || ranges.iter().any(|&(a, b)| a <= n && n <= b)
}

/// Was mit einer liegengebliebenen `<base>.part.mp4` geschieht.
#[derive(Debug, PartialEq)]
enum PartialFile {
    Keep,
    Rename,
    Delete,
}

/// `readable`: Kann ffprobe die Datei lesen? (None: ffprobe fehlt, dann bleibt sie liegen.)
fn partial_file_action(base: &str, marked_stamps: &[String], readable: impl FnOnce() -> Option<bool>) -> PartialFile {
    if !base.starts_with("Clip_") && !base.starts_with("Aufnahme_") {
        return PartialFile::Keep;
    }
    // Die Aufnahme wird aus ihrem Merkzettel ohnehin vollständig neu gespeichert.
    if marked_stamps.iter().any(|stamp| is_recording_output(base, stamp)) {
        return PartialFile::Delete;
    }
    match readable() {
        Some(true) => PartialFile::Rename,
        Some(false) => PartialFile::Delete,
        None => PartialFile::Keep,
    }
}

/// Ist `base` (Dateiname ohne Endung) die Datei der Aufnahme mit diesem Zeitstempel?
/// „Aufnahme_<stamp>“ oder mit Zähler „Aufnahme_<stamp>_2“ (siehe `unique_path`).
fn is_recording_output(base: &str, stamp: &str) -> bool {
    let Some(rest) = base.strip_prefix("Aufnahme_").and_then(|r| r.strip_prefix(stamp)) else {
        return false;
    };
    rest.is_empty() || rest.strip_prefix('_').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Angaben zu einer gerade gespeicherten Datei.
fn saved_info(ffmpeg: &Path, path: PathBuf, kind: SavedKind) -> ClipInfo {
    let bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let seconds = ffmpeg::find_ffprobe(ffmpeg).and_then(|p| ffmpeg::probe_duration(&p, &path));
    ClipInfo { path, seconds, bytes, kind }
}

/// Was FFmpeg aus den Einstellungen macht: Zielhöhe (falls verkleinert wird) und Bitrate.
#[derive(Debug, PartialEq)]
pub struct VideoPlan {
    pub scale_to_height: Option<u32>,
    pub height: u32,
    pub kbps: u32,
}

/// Plant mit der echten Größe des aufgenommenen Bildschirms (auch für `monitor` ≠ 0).
pub fn plan_video(s: &Settings) -> VideoPlan {
    plan_for(s, winutil::display_size(s.monitor))
}

fn plan_for(s: &Settings, native: Option<(u32, u32)>) -> VideoPlan {
    let native_h = native.map(|(_, h)| h);
    // Sehr breite Bildschirme so weit verkleinern, dass der Hardware-Encoder sie schafft.
    let width_cap = native
        .filter(|&(w, _)| w > MAX_ENCODE_WIDTH)
        .map(|(w, h)| (h as u64 * MAX_ENCODE_WIDTH as u64 / w as u64) as u32 & !1);
    let limit = match (s.resolution.max_height(), width_cap) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    // Verkleinern nur, wenn der Bildschirm wirklich größer ist (spart die CPU-Kopie).
    let scale_to_height = limit.filter(|&h| native_h.is_none_or(|nh| nh > h));
    let height = scale_to_height.or(native_h).unwrap_or(1080);
    VideoPlan { scale_to_height, height, kbps: config::video_kbps(s.quality, s.fps, height) }
}

fn unique_path(dir: &Path, prefix: &str, stamp: &str) -> PathBuf {
    let base = format!("{prefix}_{stamp}");
    let mut path = dir.join(format!("{base}.mp4"));
    let mut i = 2;
    while path.exists() {
        path = dir.join(format!("{base}_{i}.mp4"));
        i += 1;
    }
    path
}

pub fn format_duration(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    if total >= 3600 {
        format!("{}:{:02}:{:02}", total / 3600, total / 60 % 60, total % 60)
    } else {
        format!("{}:{:02}", total / 60, total % 60)
    }
}

pub fn format_size(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1e9).replace('.', ",")
    } else if bytes >= 1_000_000 {
        format!("{:.0} MB", bytes as f64 / 1e6)
    } else {
        format!("{:.0} KB", bytes as f64 / 1e3)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Resolution;
    use std::process::Stdio;

    #[test]
    fn backoff_grows_and_is_capped() {
        let waits: Vec<u64> = (1..=7).map(backoff_secs).collect();
        assert_eq!(waits, vec![2, 4, 8, 16, 30, 30, 30]);
        assert_eq!(backoff_secs(0), 2);
        assert_eq!(backoff_secs(u32::MAX), 30);
    }

    fn settings(res: Resolution) -> Settings {
        Settings { resolution: res, ..Settings::default() }
    }

    #[test]
    fn plan_never_upscales_and_respects_encoder_width() {
        let full_hd = plan_for(&settings(Resolution::Native), Some((1920, 1080)));
        assert_eq!((full_hd.scale_to_height, full_hd.height), (None, 1080));

        let small = plan_for(&settings(Resolution::P1080), Some((1280, 720)));
        assert_eq!((small.scale_to_height, small.height), (None, 720));

        let qhd = plan_for(&settings(Resolution::P1080), Some((2560, 1440)));
        assert_eq!((qhd.scale_to_height, qhd.height), (Some(1080), 1080));

        // 5120×1440: höchstens 4096 breit -> 1152 hoch.
        let ultrawide = plan_for(&settings(Resolution::Native), Some((5120, 1440)));
        assert_eq!((ultrawide.scale_to_height, ultrawide.height), (Some(1152), 1152));

        let ultrawide_1080 = plan_for(&settings(Resolution::P1080), Some((5120, 1440)));
        assert_eq!(ultrawide_1080.scale_to_height, Some(1080));

        let unknown = plan_for(&settings(Resolution::Native), None);
        assert_eq!((unknown.scale_to_height, unknown.height), (None, 1080));
    }

    #[test]
    fn plan_uses_the_size_of_the_recorded_display() {
        // Ein 4K-Bildschirm (z. B. monitor = 1) bekommt die Bitrate für 2160 Zeilen, nicht für 1080.
        let native = settings(Resolution::Native);
        let uhd = plan_for(&native, Some((3840, 2160)));
        assert_eq!((uhd.scale_to_height, uhd.height), (None, 2160));
        assert_eq!(uhd.kbps, config::video_kbps(native.quality, native.fps, 2160));
        assert!(uhd.kbps > plan_for(&native, None).kbps);
        // Hochkant: schmaler als die Encoder-Grenze, bleibt also, wie es ist.
        let portrait = plan_for(&native, Some((1440, 2560)));
        assert_eq!((portrait.scale_to_height, portrait.height), (None, 2560));
        // Breiter als 4096 auch bei einem zweiten Bildschirm: verkleinert, gerade Höhe.
        let wide = plan_for(&native, Some((7680, 2160)));
        assert_eq!(wide.scale_to_height, Some(1152));
        // plan_video fragt die Größe genau des eingestellten Bildschirms ab.
        for monitor in [0, 1, 63] {
            let s = Settings { monitor, ..native.clone() };
            assert_eq!(plan_video(&s), plan_for(&s, winutil::display_size(monitor)), "monitor {monitor}");
        }
        assert_eq!(winutil::display_size(63), None);
    }

    #[test]
    fn durations_and_sizes() {
        assert_eq!(format_duration(65.4), "1:05");
        assert_eq!(format_duration(3725.0), "1:02:05");
        assert_eq!(format_size(2_500_000_000), "2,5 GB");
        assert_eq!(format_size(15_400_000), "15 MB");
    }

    fn segs(nums: &[u64]) -> Vec<(u64, String)> {
        nums.iter().map(|&n| (n, format!("seg_{n:08}.ts"))).collect()
    }

    fn nums(list: &[(u64, String)]) -> Vec<u64> {
        list.iter().map(|(n, _)| *n).collect()
    }

    #[test]
    fn segment_ranges_for_clips_and_recordings() {
        let all = segs(&[3, 4, 5, 6, 7, 8, 9, 10]);
        // 10 s = 5 ganze Segmente + das gerade laufende.
        assert_eq!(nums(clip_selection(&all, 10)), [5, 6, 7, 8, 9, 10]);
        assert_eq!(nums(clip_selection(&all, 5)), [7, 8, 9, 10]);
        assert_eq!(nums(clip_selection(&all, 3600)), nums(&all));
        assert!(clip_selection(&[], 10).is_empty());

        assert_eq!(nums(&recording_selection(&all, 5, Some(7))), [5, 6, 7]);
        assert_eq!(nums(&recording_selection(&all, 8, None)), [8, 9, 10]);
        assert_eq!(nums(&recording_selection(&all, 0, None)), nums(&all));
        assert!(recording_selection(&all, 11, None).is_empty());
        assert!(recording_selection(&all, 0, Some(2)).is_empty());
        // Lücken (schon gelöschte Segmente) stören nicht.
        assert_eq!(nums(&recording_selection(&segs(&[1, 2, 7, 8]), 2, Some(7))), [2, 7]);
    }

    #[test]
    fn protected_segments() {
        assert!(!is_protected(5, None, &[]));
        assert!(is_protected(5, Some(5), &[]));
        assert!(is_protected(500, Some(5), &[]));
        assert!(!is_protected(4, Some(5), &[]));
        let ranges = [(2, 4), (10, 10)];
        assert!(is_protected(2, None, &ranges) && is_protected(4, None, &ranges) && is_protected(10, None, &ranges));
        assert!(!is_protected(1, None, &ranges) && !is_protected(5, None, &ranges) && !is_protected(11, None, &ranges));
        assert!(is_protected(7, Some(6), &ranges));
        // Merkzettel ohne letztes Segment: alles ab dem ersten.
        let open = Marker { stamp: "x".into(), first: 3, last: None };
        assert!(is_protected(u64::MAX, None, &[open.range()]));
    }

    #[test]
    fn marker_text_roundtrip_and_damage() {
        let running = Marker { stamp: "2026-12-18_22-13-05".into(), first: 42, last: None };
        assert_eq!(Marker::parse(&running.to_text(), "x"), running);
        let done = Marker { last: Some(99), ..running.clone() };
        assert_eq!(Marker::parse(&done.to_text(), "x"), done);
        let part = Marker::parse("stamp = 2026-12-18_22-13-05_Teil2\r\nfirst=7\r\nlast=9\r\n", "x");
        assert_eq!(part, Marker { stamp: "2026-12-18_22-13-05_Teil2".into(), first: 7, last: Some(9) });
        // Leer oder kaputt: Zeitstempel aus dem Dateinamen, der ganze Puffer gehört dazu.
        let empty = Marker::parse("", "2026-01-02_03-04-05");
        assert_eq!(empty, Marker { stamp: "2026-01-02_03-04-05".into(), first: 0, last: None });
        let broken = Marker::parse("stamp=..\\böse\nfirst=abc\nlast=3\nunsinn", "s");
        assert_eq!(broken, Marker { stamp: "s".into(), first: 0, last: Some(3) });
        // Letztes vor dem ersten Segment ist unbrauchbar: dann alles ab dem ersten.
        assert_eq!(Marker::parse("first=10\nlast=3", "s").last, None);
        assert_eq!(Marker::parse("", "a/b").stamp, "wiederhergestellt");
        assert!(valid_stamp("2026-12-18_22-13-05_Teil2"));
        assert!(!valid_stamp("") && !valid_stamp("a b") && !valid_stamp("..\\x"));
    }

    /// Frischer, leerer Ordner im Temp-Verzeichnis.
    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rustclip_engine_{}_{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_segments(dir: &Path, nums: std::ops::Range<u64>) {
        fs::create_dir_all(dir).unwrap();
        for n in nums {
            fs::write(dir.join(format!("seg_{n:08}.ts")), b"").unwrap();
        }
    }

    fn quiet_settings(output_dir: PathBuf) -> Settings {
        Settings { output_dir, beep: false, ..Settings::default() }
    }

    #[test]
    fn marker_files_in_a_buffer() {
        let dir = test_dir("marker");
        let a = new_marker_path(&dir, "2026-01-01_10-00-00");
        write_marker(&a, &Marker { stamp: "2026-01-01_10-00-00".into(), first: 5, last: None }).unwrap();
        // Zweite Aufnahme in derselben Sekunde: eigener Merkzettel.
        let b = new_marker_path(&dir, "2026-01-01_10-00-00");
        assert_ne!(a, b);
        write_marker(&b, &Marker { stamp: "2026-01-01_10-00-00".into(), first: 2, last: Some(4) }).unwrap();
        fs::write(dir.join("aufnahme_x.tmp"), b"first=1").unwrap();
        fs::write(dir.join("rustclip.log"), b"").unwrap();
        let found = read_markers(&dir);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!((found[0].0.clone(), found[0].1.range()), (b, (2, 4)));
        assert_eq!((found[1].0.clone(), found[1].1.range()), (a.clone(), (5, u64::MAX)));
        // Überschreiben ersetzt den Inhalt ganz.
        write_marker(&a, &Marker { stamp: "2026-01-01_10-00-00".into(), first: 5, last: Some(9) }).unwrap();
        assert_eq!(read_markers(&dir)[1].1.last, Some(9));
        assert!(read_markers(&dir.join("fehlt")).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn demotion_only_when_the_encoder_is_to_blame() {
        let quick = Duration::from_secs(3);
        // Der Encoder bekam Bilder und lieferte nichts.
        assert_eq!(judge_failure(true, true, true, false, quick), Verdict::Demote);
        // UAC-Abfrage oder Sperrbildschirm: zählt nicht, egal was sonst war.
        assert_eq!(judge_failure(false, true, true, false, quick), Verdict::SecureDesktop);
        assert_eq!(judge_failure(false, true, false, false, quick), Verdict::SecureDesktop);
        // ddagrab scheiterte schon beim Öffnen (nie aufgenommen): nicht der Encoder.
        assert_eq!(judge_failure(true, true, false, false, quick), Verdict::Count);
        // Es gab schon Segmente, oder der Encoder ist fest eingestellt, oder es lief lange.
        assert_eq!(judge_failure(true, true, true, true, quick), Verdict::Count);
        assert_eq!(judge_failure(true, false, true, false, quick), Verdict::Count);
        assert_eq!(judge_failure(true, true, true, false, Duration::from_secs(31)), Verdict::Count);
    }

    #[test]
    fn leftover_part_files() {
        let marked = vec!["2026-01-01_10-00-00".to_string(), "2026-01-01_11-00-00_Teil2".to_string()];
        let never = || -> Option<bool> { panic!("ffprobe ist hier unnötig") };
        // Die Aufnahme wird aus dem Merkzettel neu gespeichert: halbe Datei weg.
        assert_eq!(partial_file_action("Aufnahme_2026-01-01_10-00-00", &marked, never), PartialFile::Delete);
        assert_eq!(partial_file_action("Aufnahme_2026-01-01_10-00-00_2", &marked, never), PartialFile::Delete);
        assert_eq!(partial_file_action("Aufnahme_2026-01-01_11-00-00_Teil2", &marked, never), PartialFile::Delete);
        // Ein anderer Teil derselben Aufnahme oder eine andere Aufnahme: nach ffprobe.
        assert_eq!(partial_file_action("Aufnahme_2026-01-01_11-00-00", &marked, || Some(true)), PartialFile::Rename);
        assert_eq!(partial_file_action("Aufnahme_2026-01-01_10-00-00_Teil2", &marked, || Some(false)), PartialFile::Delete);
        assert_eq!(partial_file_action("Clip_2026-01-01_10-00-00", &marked, || Some(true)), PartialFile::Rename);
        assert_eq!(partial_file_action("Clip_2026-01-01_10-00-00", &marked, || Some(false)), PartialFile::Delete);
        // Ohne ffprobe lieber liegen lassen; fremde Dateien sowieso.
        assert_eq!(partial_file_action("Clip_2026-01-01_10-00-00", &marked, || None), PartialFile::Keep);
        assert_eq!(partial_file_action("Urlaub", &marked, never), PartialFile::Keep);
        assert!(is_recording_output("Aufnahme_s", "s") && is_recording_output("Aufnahme_s_12", "s"));
        assert!(!is_recording_output("Aufnahme_s_", "s") && !is_recording_output("Aufnahme_s_Teil2", "s"));
        assert!(!is_recording_output("Clip_s", "s") && !is_recording_output("Aufnahme_st", "s"));
    }

    #[test]
    fn stale_buffers_with_markers_are_kept() {
        let root = test_dir("stale");
        let plain = root.join("run_1_0");
        let marked = root.join("run_1_1");
        fake_segments(&plain, 0..3);
        fake_segments(&marked, 0..3);
        write_marker(&marked.join("aufnahme_2026-01-01_10-00-00.txt"), &Marker {
            stamp: "2026-01-01_10-00-00".into(),
            first: 1,
            last: None,
        })
        .unwrap();
        fs::write(root.join("rustclip.log"), b"").unwrap();
        let engine = Engine::new(quiet_settings(root.join("out")), root.clone());
        engine.cleanup_stale_buffers();
        assert!(!plain.exists());
        assert!(marked.join("seg_00000002.ts").is_file());
        assert!(root.join("rustclip.log").is_file());
        assert_eq!(*engine.pending_recovery.lock().unwrap(), [marked.clone()]);
        // Zweiter Aufruf: kein doppelter Eintrag.
        engine.cleanup_stale_buffers();
        assert_eq!(engine.pending_recovery.lock().unwrap().len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_save_keeps_the_raw_data() {
        let root = test_dir("failed");
        let dir = root.join("run_9_0");
        fake_segments(&dir, 0..6);
        // Ohne FFmpeg scheitert das Speichern sicher (wie bei voller Platte).
        let engine = Engine::new(quiet_settings(root.join("out")), root.clone());
        let rec = ManualRec::begin(&dir, 2, "2026-01-01_10-00-00".into(), 1);
        let marker = rec.marker.clone().expect("Merkzettel fehlt");
        assert_eq!(read_markers(&dir)[0].1.range(), (2, u64::MAX));

        let job = engine.finish_job(rec, true, false);
        assert_eq!(job.last, Some(5));
        assert!(engine.is_saving() && engine.status().saving);
        assert_eq!(read_markers(&dir)[0].1.range(), (2, 5), "letztes Segment fehlt im Merkzettel");

        engine.finalize(job);
        assert!(!engine.is_saving() && !engine.status().saving);
        assert!(marker.is_file(), "Merkzettel wurde gelöscht");
        assert_eq!(*engine.kept.lock().unwrap(), [(dir.clone(), 2, 5)]);
        let (ok, text) = engine.status().message.unwrap();
        assert!(!ok && text.contains("Rohdaten bleiben erhalten"), "{text}");

        // Beim Aufräumen bleiben nur die Segmente der Aufnahme (und ihr Merkzettel).
        engine.remove_buffer(&dir);
        assert_eq!(nums(&recorder::list_segments(&dir)), [2, 3, 4, 5]);
        assert!(marker.is_file());
        assert!(engine.kept.lock().unwrap().is_empty());
        engine.cleanup_stale_buffers();
        assert_eq!(*engine.pending_recovery.lock().unwrap(), [dir.clone()]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn discarded_or_empty_recordings_leave_nothing_behind() {
        let root = test_dir("discard");
        let dir = root.join("run_9_1");
        fake_segments(&dir, 0..4);
        let engine = Engine::new(quiet_settings(root.join("out")), root.clone());

        let rec = ManualRec::begin(&dir, 1, "2026-01-01_10-00-00".into(), 1);
        let job = engine.finish_job(rec, false, false);
        assert!(!engine.is_saving(), "Verwerfen schützt nichts");
        engine.finalize(job);
        assert!(read_markers(&dir).is_empty());
        assert_eq!(engine.status().message, Some((true, "Aufnahme verworfen".to_string())));

        // Beginnt nach dem neuesten Segment: leer, Merkzettel weg.
        let rec = ManualRec::begin(&dir, 9, "2026-01-01_10-00-01".into(), 2);
        assert!(rec.marker.as_ref().unwrap().ends_with("aufnahme_2026-01-01_10-00-01_Teil2.txt"));
        let job = engine.finish_job(rec, true, false);
        assert_eq!(job.last, None);
        engine.finalize(job);
        assert!(read_markers(&dir).is_empty());
        assert!(engine.kept.lock().unwrap().is_empty());
        engine.remove_buffer(&dir);
        assert!(!dir.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pins_protect_their_range_and_drive_the_saving_flag() {
        let root = test_dir("pins");
        let engine = Engine::new(quiet_settings(root.join("out")), root.clone());
        let dir = root.join("run_1_0");
        let a = engine.begin_saving(&dir, 3, 5);
        let b = engine.begin_saving(&root.join("run_1_1"), 0, 1);
        assert!(engine.is_saving() && engine.status().saving);
        drop(b);
        assert!(engine.status().saving);
        drop(a);
        assert!(!engine.is_saving() && !engine.status().saving);
        engine.wait_for_saves_from(&dir);
        let _ = fs::remove_dir_all(&root);
    }

    // Ab hier mit dem echten FFmpeg, nur mit synthetischen Quellen. Ohne FFmpeg übersprungen.

    /// Ein Puffer wie von der Aufnahme: 2-s-Segmente aus einem Testbild (30 fps, 60 Bilder je Segment).
    fn synthetic_buffer(ff: &Path, dir: &Path, secs: u32) {
        fs::create_dir_all(dir).unwrap();
        let src = format!("testsrc2=s=320x180:r=30:d={secs}");
        let made = ffmpeg::command(ff)
            .current_dir(dir)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", &src])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "60"])
            .args(["-f", "segment", "-segment_time", "2", "-segment_format", "mpegts", "-reset_timestamps", "0"])
            .args(["-segment_format_options", ffmpeg::SEGMENT_FORMAT_OPTIONS, "seg_%08d.ts"])
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    }

    fn frames(fp: &Path, file: &Path) -> String {
        let out = ffmpeg::command(fp)
            .args(["-v", "error", "-count_frames", "-select_streams", "v:0"])
            .args(["-show_entries", "stream=nb_read_frames", "-of", "default=nw=1:nk=1"])
            .arg(file)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn set_age(path: &Path, secs: u64) {
        let f = fs::File::options().write(true).open(path).unwrap();
        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(secs)).unwrap();
    }

    #[test]
    fn recordings_of_earlier_runs_are_saved_at_the_next_start() {
        let Some(ff) = ffmpeg::find_ffmpeg() else {
            eprintln!("FFmpeg nicht gefunden, Test übersprungen");
            return;
        };
        let fp = ffmpeg::find_ffprobe(&ff).unwrap();
        let root = test_dir("recover");
        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();

        // Puffer eines abgestürzten Laufs: Teil 1 war beendet (Segmente 1-2), Teil 2 lief noch.
        let dir = root.join("run_4242_0");
        synthetic_buffer(&ff, &dir, 8);
        assert_eq!(nums(&recorder::list_segments(&dir)), [0, 1, 2, 3]);
        let first = Marker { stamp: "2026-01-01_10-00-00".into(), first: 1, last: Some(2) };
        let second = Marker { stamp: "2026-01-01_10-00-00_Teil2".into(), first: 3, last: None };
        write_marker(&new_marker_path(&dir, &first.stamp), &first).unwrap();
        write_marker(&new_marker_path(&dir, &second.stamp), &second).unwrap();
        // Ein anderer Lauf ohne Merkzettel: wird gelöscht.
        fake_segments(&root.join("run_4242_1"), 0..2);

        // Reste im Zielordner: ein fertig gewordener Clip ohne Umbenennung, die halbe Datei der
        // Aufnahme (wird neu gespeichert), Unlesbares und eine Datei, die gerade geschrieben wird.
        let clip = out.join("Clip_2026-01-01_09-00-00.part.mp4");
        let made = ffmpeg::command(&ff)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=160x90:r=30:d=1"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-f", "mp4"])
            .arg(&clip)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(made.status.success());
        let half = out.join("Aufnahme_2026-01-01_10-00-00.part.mp4");
        let junk = out.join("Clip_2026-01-01_09-30-00.part.mp4");
        let fresh = out.join("Clip_2026-01-01_09-40-00.part.mp4");
        for f in [&half, &junk, &fresh] {
            fs::write(f, b"kein Video").unwrap();
        }
        for f in [&clip, &half, &junk] {
            set_age(f, 600);
        }

        let engine = Engine::new(quiet_settings(out.clone()), root.clone());
        engine.cleanup_stale_buffers();
        assert!(!root.join("run_4242_1").exists());
        *engine.ffmpeg.lock().unwrap() = Some(ff.clone());
        engine.start_recovery();
        engine.wait_for_background();

        assert!(out.join("Clip_2026-01-01_09-00-00.mp4").is_file(), "fertiger Clip nicht umbenannt");
        assert!(!clip.exists() && !junk.exists() && !half.exists());
        assert!(fresh.exists(), "eine frische Datei könnte gerade geschrieben werden");
        let part1 = out.join("Aufnahme_2026-01-01_10-00-00.mp4");
        let part2 = out.join("Aufnahme_2026-01-01_10-00-00_Teil2.mp4");
        assert_eq!(frames(&fp, &part1), "120", "Teil 1: genau die Segmente 1 und 2");
        assert_eq!(frames(&fp, &part2), "60", "Teil 2: alles ab Segment 3");
        assert!(!dir.exists(), "Puffer nach erfolgreichem Speichern nicht gelöscht");
        let st = engine.status();
        assert_eq!(st.saved_counter, 3);
        assert!(!st.saving);
        assert!(st.recent.iter().any(|c| c.path == part1 && c.kind == SavedKind::Recording));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn recovery_that_fails_keeps_the_buffer() {
        let Some(ff) = ffmpeg::find_ffmpeg() else {
            eprintln!("FFmpeg nicht gefunden, Test übersprungen");
            return;
        };
        let root = test_dir("recover_fail");
        let dir = root.join("run_4243_0");
        synthetic_buffer(&ff, &dir, 4);
        let marker = Marker { stamp: "2026-01-01_12-00-00".into(), first: 0, last: None };
        write_marker(&new_marker_path(&dir, &marker.stamp), &marker).unwrap();
        // Zielordner ist eine Datei: Speichern unmöglich (wie ein abgezogener USB-Stick).
        let blocked = root.join("blockiert");
        fs::write(&blocked, b"").unwrap();
        let engine = Engine::new(quiet_settings(blocked.join("clips")), root.clone());
        engine.cleanup_stale_buffers();
        *engine.ffmpeg.lock().unwrap() = Some(ff);
        engine.start_recovery();
        engine.wait_for_background();
        assert_eq!(read_markers(&dir).len(), 1);
        assert_eq!(nums(&recorder::list_segments(&dir)), [0, 1]);
        let (ok, text) = engine.status().message.unwrap();
        assert!(!ok && text.contains("nächsten Start"), "{text}");
        let _ = fs::remove_dir_all(&root);
    }
}
