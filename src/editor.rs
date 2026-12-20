//! Die Seite „Clip kürzen“: erstes und letztes Bild des Ausschnitts, eine Zeitleiste mit
//! Filmstreifen und zwei Griffen, Feinschritte (auch mit den Pfeiltasten), die Wahl zwischen
//! schnellem und bildgenauem Schnitt und Speichern als neue Datei (siehe `trim`).
//! Alles, wofür FFmpeg arbeitet, läuft in eigenen Threads: Das Fenster bleibt flüssig.

use crate::engine::{format_duration, format_size};
use crate::ffmpeg::{self, Encoder};
use crate::gallery::{Item, Kind};
use crate::images::{self, Rgba};
use crate::theme::{self, ACCENT, BORDER, MUTED, RED, TEXT, bold, muted};
use crate::trim::{self, CANCELLED, CutJob, MIN_LEN, Media, Mode, Plan, Progress};
use eframe::egui::{self, Align, Align2, Color32, CursorIcon, FontId, Key, Layout, Rect, RichText, Sense, Stroke, StrokeKind, pos2, vec2};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Breite der Vorschaubilder in Pixeln.
const PREVIEW_WIDTH: u32 = 960;
/// Filmstreifen in der Zeitleiste: so viele Bilder, je so groß.
const STRIP_COUNT: u32 = 16;
const STRIP_W: u32 = 160;
const STRIP_H: u32 = 90;
const TIMELINE_H: f32 = 76.0;
/// So nah (in Pixeln) muss man einen Griff treffen.
const GRAB: f32 = 14.0;
/// Großer Schritt (mit Umschalt): beim Start im schnellen Modus etwa 5 s (auf den Schnittpunkt,
/// der dort am nächsten liegt), sonst 1 s.
const BIG_STEP_FAST: f64 = 5.0;
const BIG_STEP: f64 = 1.0;
/// So lange gilt der angezeigte Name der neuen Datei, dann wird er neu ermittelt (im Ordner kann
/// inzwischen eine Datei dazugekommen oder weggefallen sein).
const NAME_TTL: Duration = Duration::from_secs(2);

/// Was der Editor dem Fenster meldet.
pub enum Outcome {
    /// Zurück zur Galerie.
    Close,
    /// Gekürzt gespeichert.
    Saved { new: PathBuf, original: PathBuf, remove_original: bool },
    /// Speichern ging nicht. Der Grund steht auch im Editor, der offen bleibt.
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Handle {
    Start = 0,
    End = 1,
}

#[derive(Clone, Copy, Debug)]
enum Drag {
    /// Ein Griff. `off`: wie weit (in Sekunden) die Maus beim Packen neben ihm lag, damit er beim
    /// Ziehen nicht unter die Maus springt.
    Start { off: f64 },
    End { off: f64 },
    /// Den ganzen Ausschnitt verschieben: wo er gepackt wurde und wie lang er ist.
    Range { grab: f64, len: f64 },
}

/// Was die Hintergrund-Threads an Bildern liefern.
#[derive(Default)]
struct Delivered {
    version: u64,
    /// (Zeitpunkt, für den es angefordert wurde; Bild)
    first: Option<(f64, Rgba)>,
    last: Option<(f64, Rgba)>,
    strip: Option<Rgba>,
}

/// Ein laufendes Speichern.
struct Job {
    progress: Arc<Progress>,
    rx: Receiver<Result<PathBuf, String>>,
    remove_original: bool,
    encode: bool,
}

pub struct Editor {
    item: Item,
    ffmpeg: Option<PathBuf>,
    media: Option<Arc<Media>>,
    loading: Option<Receiver<Result<Media, String>>>,
    load_error: Option<String>,
    /// Gewählter Start (0 = vom Anfang) und gewähltes Ende (exklusiv) in Sekunden.
    start: f64,
    end: f64,
    mode: Mode,
    remove_original: bool,
    drag: Option<Drag>,
    /// Welchen Griff die Pfeiltasten bewegen.
    last_handle: Handle,
    requests: Option<Sender<(Handle, f64)>>,
    delivered: Arc<Mutex<Delivered>>,
    seen: u64,
    requested: [Option<f64>; 2],
    first_tex: Option<(f64, egui::TextureHandle)>,
    last_tex: Option<(f64, egui::TextureHandle)>,
    strip_tex: Option<egui::TextureHandle>,
    strip_started: bool,
    job: Option<Job>,
    /// Letzte Meldung unter dem Knopf: (Fehler?, Text).
    message: Option<(bool, String)>,
    /// Wann der Editor aufging (für den Hinweis bei langen Aufnahmen).
    opened: Instant,
    /// Name der neuen Datei für die Anzeige und wann er ermittelt wurde: höchstens alle
    /// [`NAME_TTL`] neu, nicht bei jedem Bild (das fragt jedes Mal den Ordner ab, auf einem
    /// Netzlaufwerk langsam).
    target_name: Option<(String, Instant)>,
    /// Hält die Hintergrund-Prozesse an (Einlesen, Filmstreifen, Vorschaubilder), sobald der
    /// Editor zugeht. Sie halten das Video geöffnet: Solange ließe es sich nicht in den Papierkorb
    /// verschieben.
    cancel: Arc<AtomicBool>,
    helpers: Vec<JoinHandle<()>>,
    ctx: egui::Context,
}

impl Editor {
    /// Öffnet den Editor für ein Video und liest es im Hintergrund ein.
    pub fn open(item: &Item, ffmpeg_exe: Option<PathBuf>, ctx: &egui::Context) -> Editor {
        let mut ed = Editor::empty(item, ffmpeg_exe.clone(), ctx);
        let Some(ff) = ffmpeg_exe else {
            ed.load_error = Some("FFmpeg fehlt: Ohne FFmpeg kann RustClip keine Videos schneiden.".into());
            return ed;
        };
        let Some(fp) = ffmpeg::find_ffprobe(&ff) else {
            ed.load_error = Some("ffprobe fehlt (gehört zu FFmpeg): Ohne ffprobe kann RustClip das Video nicht lesen.".into());
            return ed;
        };
        let (tx, rx) = mpsc::channel();
        let (path, c, cancel) = (item.path.clone(), ctx.clone(), ed.cancel.clone());
        let probing = thread::Builder::new().name("trim-probe".into()).spawn(move || {
            let _ = tx.send(trim::probe(&fp, &path, &cancel));
            c.request_repaint();
        });
        match probing {
            Ok(handle) => ed.helpers.push(handle),
            Err(_) => {
                ed.load_error = Some("Das Video ließ sich nicht lesen (kein Thread frei).".into());
                return ed;
            }
        }
        ed.loading = Some(rx);
        let (req_tx, req_rx) = mpsc::channel();
        let (path, shared, c, cancel) = (item.path.clone(), ed.delivered.clone(), ctx.clone(), ed.cancel.clone());
        if let Ok(handle) =
            thread::Builder::new().name("trim-preview".into()).spawn(move || preview_worker(ff, path, req_rx, shared, c, cancel))
        {
            ed.helpers.push(handle);
            ed.requests = Some(req_tx);
        }
        ed
    }

    fn empty(item: &Item, ffmpeg_exe: Option<PathBuf>, ctx: &egui::Context) -> Editor {
        Editor {
            item: item.clone(),
            ffmpeg: ffmpeg_exe,
            media: None,
            loading: None,
            load_error: None,
            start: 0.0,
            end: item.duration.unwrap_or(0.0),
            mode: Mode::Fast,
            remove_original: false,
            drag: None,
            last_handle: Handle::Start,
            requests: None,
            delivered: Arc::new(Mutex::new(Delivered::default())),
            seen: 0,
            requested: [None, None],
            first_tex: None,
            last_tex: None,
            strip_tex: None,
            strip_started: false,
            job: None,
            message: None,
            opened: Instant::now(),
            target_name: None,
            cancel: Arc::new(AtomicBool::new(false)),
            helpers: Vec::new(),
            ctx: ctx.clone(),
        }
    }

    /// Läuft gerade ein Speichern? Dann darf der Editor nicht geschlossen werden.
    pub fn busy(&self) -> bool {
        self.job.is_some()
    }

    /// Ein laufendes Speichern abbrechen (z. B. weil RustClip beendet werden soll).
    pub fn cancel_save(&self) {
        if let Some(job) = &self.job {
            job.progress.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Stand des Speicherns für die Anzeige: (Text, Anteil von 0 bis 1, schreibt nur noch fertig).
    pub fn save_progress(&self) -> Option<(String, f32, bool)> {
        let job = self.job.as_ref()?;
        if job.progress.finishing.load(Ordering::Relaxed) {
            // Alle Bilder sind durch; FFmpeg schreibt die Datei noch für schnelles Abspielen um.
            return Some(("Wird fertig geschrieben …".to_string(), 1.0, true));
        }
        let done = job.progress.permille.load(Ordering::Relaxed) as f32 / 1000.0;
        let what = if job.encode { "Wird neu berechnet" } else { "Wird gespeichert" };
        Some((format!("{what} … {:.0} %", done * 100.0), done, false))
    }

    /// Zeichnet die Seite. `encoder`: der Encoder der Aufnahme (für den genauen Schnitt).
    pub fn ui(&mut self, ui: &mut egui::Ui, encoder: Option<Encoder>) -> Option<Outcome> {
        let mut outcome = None;
        let busy = self.busy();
        ui.horizontal(|ui| {
            if ui.add_enabled(!busy, egui::Button::new("←  Zurück")).clicked() {
                outcome = Some(Outcome::Close);
            }
            ui.add_space(10.0);
            ui.vertical(|ui| {
                ui.label(RichText::new("Clip kürzen").font(bold(30.0)).color(Color32::WHITE));
                ui.label(muted(self.subtitle()));
            });
        });
        ui.add_space(14.0);
        let Some(media) = self.media.clone() else {
            match &self.load_error {
                Some(e) => {
                    ui.label(RichText::new(e).color(RED));
                }
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(muted("Video wird gelesen …"));
                    });
                    if self.opened.elapsed() > Duration::from_secs(3) {
                        ui.label(muted("Bei langen Aufnahmen kann das etwas dauern."));
                    }
                }
            }
            return outcome;
        };
        self.previews_ui(ui, &media);
        ui.add_space(16.0);
        self.timeline_ui(ui, &media);
        ui.add_space(4.0);
        self.steps_ui(ui, &media);
        ui.add_space(12.0);
        self.action_ui(ui, &media, encoder);
        self.keys(ui);
        outcome
    }

    /// Ergebnisse der Hintergrund-Threads abholen (jedes Bild, auch wenn die Seite nicht offen ist).
    pub fn poll(&mut self) -> Option<Outcome> {
        if let Some(rx) = &self.loading {
            match rx.try_recv() {
                Ok(Ok(media)) => {
                    self.loading = None;
                    self.start = 0.0;
                    self.end = media.duration;
                    let media = Arc::new(media);
                    self.media = Some(media.clone());
                    self.start_strip(&media);
                    self.request_previews();
                }
                Ok(Err(e)) => {
                    self.loading = None;
                    self.load_error = Some(e);
                }
                Err(TryRecvError::Disconnected) => {
                    self.loading = None;
                    self.load_error = Some("Das Video ließ sich nicht lesen.".into());
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        {
            let mut d = self.delivered.lock().unwrap();
            if d.version != self.seen {
                self.seen = d.version;
                if let Some((t, img)) = d.first.take() {
                    self.first_tex = Some((t, texture(&self.ctx, "trim-first", img)));
                }
                if let Some((t, img)) = d.last.take() {
                    self.last_tex = Some((t, texture(&self.ctx, "trim-last", img)));
                }
                if let Some(img) = d.strip.take() {
                    self.strip_tex = Some(texture(&self.ctx, "trim-strip", img));
                }
            }
        }
        if let Some(job) = &self.job {
            match job.rx.try_recv() {
                Ok(Ok(path)) => {
                    let remove_original = job.remove_original;
                    self.job = None;
                    return Some(Outcome::Saved { new: path, original: self.item.path.clone(), remove_original });
                }
                Ok(Err(e)) => {
                    self.job = None;
                    self.target_name = None;
                    if e == CANCELLED {
                        self.message = Some((false, "Speichern abgebrochen.".into()));
                    } else {
                        self.message = Some((true, e.clone()));
                        return Some(Outcome::Failed(e));
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.job = None;
                    self.target_name = None;
                    let e = "Speichern ging schief.".to_string();
                    self.message = Some((true, e.clone()));
                    return Some(Outcome::Failed(e));
                }
                Err(TryRecvError::Empty) => self.ctx.request_repaint_after(Duration::from_millis(100)),
            }
        }
        None
    }

    /// Filmstreifen für die Zeitleiste einmal im Hintergrund erzeugen.
    fn start_strip(&mut self, media: &Media) {
        if self.strip_started {
            return;
        }
        self.strip_started = true;
        let Some(ff) = self.ffmpeg.clone() else { return };
        let (path, shared, ctx, duration) = (self.item.path.clone(), self.delivered.clone(), self.ctx.clone(), media.duration);
        let cancel = self.cancel.clone();
        let spawned = thread::Builder::new().name("trim-strip".into()).spawn(move || {
            let strip = trim::filmstrip_png(&ff, &path, duration, STRIP_COUNT, STRIP_W, STRIP_H, &cancel);
            if let Some(img) = strip.and_then(|png| images::decode_png(&png)) {
                let mut d = shared.lock().unwrap();
                d.strip = Some(img);
                d.version += 1;
                drop(d);
                ctx.request_repaint();
            }
        });
        if let Ok(handle) = spawned {
            self.helpers.push(handle);
        }
    }

    /// Vorschaubilder für den aktuellen Start und das aktuelle Ende anfordern (nur, wenn sich
    /// etwas geändert hat; beim Ziehen zählt im Vorschau-Thread nur die letzte Anfrage).
    fn request_previews(&mut self) {
        let (Some(m), Some(tx)) = (&self.media, &self.requests) else { return };
        let first = m.seek_for(m.cut_start(self.start, self.mode));
        let last = m.seek_for(m.last_frame_before(self.end));
        for (handle, t) in [(Handle::Start, first), (Handle::End, last)] {
            let slot = &mut self.requested[handle as usize];
            if slot.is_none_or(|old| (old - t).abs() > 1e-6) {
                *slot = Some(t);
                let _ = tx.send((handle, t));
            }
        }
    }

    /// Wo der Ausschnitt wirklich anfängt (0 = am Dateianfang).
    fn from(&self, m: &Media) -> f64 {
        if self.start <= 0.0 { 0.0 } else { m.cut_start(self.start, self.mode) }
    }

    fn set_start(&mut self, t: f64) {
        let Some(m) = self.media.clone() else { return };
        let limit = (self.end - MIN_LEN).max(0.0);
        let mut s = m.snap_start(t.clamp(0.0, m.duration).min(limit), self.mode);
        // Mindestens MIN_LEN bis zum Ende: sonst den letzten passenden Punkt davor nehmen.
        while s > 0.0 && self.end - m.cut_start(s, self.mode) < MIN_LEN {
            let earlier = m.step_start(s, self.mode, false);
            if earlier >= s {
                break;
            }
            s = earlier;
        }
        self.start = s;
        self.last_handle = Handle::Start;
        self.request_previews();
    }

    fn set_end(&mut self, t: f64) {
        let Some(m) = self.media.clone() else { return };
        let from = self.from(&m);
        let mut e = m.snap_end(t.clamp(0.0, m.duration).max((from + MIN_LEN).min(m.duration)));
        while e < m.duration && e - from < MIN_LEN {
            let later = m.step_end(e, true);
            if later <= e {
                break;
            }
            e = later;
        }
        self.end = e;
        self.last_handle = Handle::End;
        self.request_previews();
    }

    /// Den ganzen Ausschnitt verschieben, die Länge bleibt.
    fn move_range(&mut self, t: f64, grab: f64, len: f64) {
        let Some(m) = self.media.clone() else { return };
        let s = (t - grab).clamp(0.0, (m.duration - len).max(0.0));
        let mut start = m.snap_start(s, self.mode);
        // Rastet der Start hinter der Stelle ein und stieße der Ausschnitt so ans Dateiende, würde
        // er kürzer (kurze Ausschnitte zu kurz zum Speichern): dann am Schnittpunkt davor anfangen.
        if start > s && m.cut_start(start, self.mode) + len > m.duration {
            start = m.step_start(start, self.mode, false);
        }
        self.start = start;
        let from = self.from(&m);
        self.end = m.snap_end((from + len).min(m.duration));
        self.request_previews();
    }

    fn set_mode(&mut self, mode: Mode) {
        if self.mode != mode {
            self.mode = mode;
            // Schnell: Der Start muss auf einem Schlüsselbild liegen.
            self.set_start(self.start);
        }
    }

    /// Ein Griff einen Schritt weiter oder zurück; `big` (Umschalt) springt weiter.
    fn step(&mut self, handle: Handle, forward: bool, big: bool) {
        let Some(m) = self.media.clone() else { return };
        let sign = if forward { 1.0 } else { -1.0 };
        match handle {
            Handle::Start if big && self.mode == Mode::Fast => {
                // Etwa 5 Sekunden, auf dem Schnittpunkt, der dort am nächsten liegt; mindestens einer.
                let mut s = m.key_near(self.start + sign * BIG_STEP_FAST, forward);
                if (s - self.start).abs() < 1e-6 {
                    s = m.step_start(self.start, Mode::Fast, forward);
                }
                self.set_start(s)
            }
            Handle::Start if big => self.set_start(self.start + sign * BIG_STEP),
            Handle::Start => self.set_start(m.step_start(self.start, self.mode, forward)),
            Handle::End if big => self.set_end(self.end + sign * BIG_STEP),
            Handle::End => self.set_end(m.step_end(self.end, forward)),
        }
    }

    fn subtitle(&self) -> String {
        let kind = match self.item.kind {
            Kind::Clip => "Clip",
            Kind::Recording => "Aufnahme",
        };
        let mut parts = vec![kind.to_string()];
        if trim::is_trimmed(&self.item.path) {
            parts.push("gekürzt".into());
        }
        if !self.item.when.is_empty() {
            parts.push(self.item.when.clone());
        }
        if let Some(d) = self.media.as_ref().map(|m| m.duration).or(self.item.duration) {
            parts.push(format_duration(d));
        }
        parts.push(format_size(self.item.bytes));
        parts.join(" · ")
    }

    // ---------- Teile der Seite ----------

    fn previews_ui(&self, ui: &mut egui::Ui, m: &Media) {
        let gap = 16.0;
        let w = ((ui.available_width() - gap) / 2.0).floor().max(120.0);
        let h = (w * 9.0 / 16.0).round();
        let first = m.cut_start(self.start, self.mode);
        let last = m.last_frame_before(self.end);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            frame_box(ui, self.first_tex.as_ref(), m.seek_for(first), vec2(w, h), &format!("ERSTES BILD · {}", fmt_time(first)));
            frame_box(ui, self.last_tex.as_ref(), m.seek_for(last), vec2(w, h), &format!("LETZTES BILD · {}", fmt_time(last)));
        });
    }

    fn timeline_ui(&mut self, ui: &mut egui::Ui, m: &Media) {
        let busy = self.busy();
        let sense = if busy { Sense::hover() } else { Sense::click_and_drag() };
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), TIMELINE_H), sense);
        let duration = m.duration.max(0.001);
        let x_of = |t: f64| rect.left() + ((t / duration).clamp(0.0, 1.0) as f32) * rect.width();
        // Auch neben der Leiste (beim Ziehen über den Rand hinaus); t_of bleibt in der Leiste.
        let t_free = |x: f32| time_at(x, rect.left(), rect.width(), duration);
        let t_of = |x: f32| t_free(x).clamp(0.0, duration);

        if let Some(pos) = resp.interact_pointer_pos().filter(|_| !busy) {
            // Wo die Maus gedrückt wurde, nicht wo sie nach den ersten Pixeln ist.
            let press = ui.input(|i| i.pointer.press_origin()).unwrap_or(pos);
            let (xs, xe) = (x_of(self.start), x_of(self.end));
            let (ds, de) = ((press.x - xs).abs(), (press.x - xe).abs());
            // Auf einen Griff gedrückt (liegen beide nah, auf den näheren)?
            let on_handle = if ds <= GRAB && ds <= de {
                Some(Handle::Start)
            } else if de <= GRAB {
                Some(Handle::End)
            } else {
                None
            };
            if resp.drag_started() {
                let at = t_of(press.x);
                self.drag = Some(match on_handle {
                    Some(Handle::Start) => Drag::Start { off: at - self.start },
                    Some(Handle::End) => Drag::End { off: at - self.end },
                    None if press.x > xs && press.x < xe => Drag::Range { grab: at - self.start, len: self.end - self.from(m) },
                    None if press.x <= xs => Drag::Start { off: 0.0 },
                    None => Drag::End { off: 0.0 },
                });
            }
            if resp.dragged() {
                match self.drag {
                    // Ohne Begrenzung auf die Leiste, sonst käme ein neben der Linie gepackter
                    // Griff nicht bis an den Rand (set_start und set_end begrenzen selbst).
                    Some(Drag::Start { off }) => self.set_start(t_free(pos.x) - off),
                    Some(Drag::End { off }) => self.set_end(t_free(pos.x) - off),
                    Some(Drag::Range { grab, len }) => self.move_range(t_of(pos.x), grab, len),
                    None => {}
                }
            }
            if resp.clicked() {
                match on_handle {
                    // Ein Klick auf einen Griff wählt ihn nur aus (für die Pfeiltasten); er bleibt, wo er ist.
                    Some(handle) => self.last_handle = handle,
                    // Sonst kommt der nähere Griff dorthin.
                    None => {
                        let t = t_of(pos.x);
                        if (t - self.start).abs() <= (t - self.end).abs() {
                            self.set_start(t);
                        } else {
                            self.set_end(t);
                        }
                    }
                }
            }
        }
        if resp.drag_stopped() {
            self.drag = None;
        }

        let p = ui.painter_at(rect);
        p.rect_filled(rect, 8, Color32::from_rgb(10, 12, 17));
        if let Some(strip) = &self.strip_tex {
            let n = STRIP_COUNT as f32;
            let slot_w = rect.width() / n;
            for i in 0..STRIP_COUNT {
                let i = i as f32;
                let r = Rect::from_min_size(pos2(rect.left() + i * slot_w, rect.top()), vec2(slot_w, rect.height()));
                let crop = cover_uv(vec2(STRIP_W as f32, STRIP_H as f32), r.size());
                let uv = Rect::from_min_max(pos2((i + crop.min.x) / n, crop.min.y), pos2((i + crop.max.x) / n, crop.max.y));
                p.image(strip.id(), r, uv, Color32::WHITE);
            }
        }
        let (xs, xe) = (x_of(self.start), x_of(self.end));
        let shade = Color32::from_black_alpha(185);
        p.rect_filled(Rect::from_min_max(rect.min, pos2(xs, rect.max.y)), 0, shade);
        p.rect_filled(Rect::from_min_max(pos2(xe, rect.min.y), rect.max), 0, shade);
        let selection = Rect::from_min_max(pos2(xs, rect.min.y), pos2(xe.max(xs + 1.0), rect.max.y));
        p.rect_stroke(selection, 6, Stroke::new(2.5, ACCENT), StrokeKind::Inside);
        for (x, inside_right) in [(xs, true), (xe, false)] {
            let r = if inside_right {
                Rect::from_min_max(pos2(x, rect.min.y), pos2(x + 12.0, rect.max.y))
            } else {
                Rect::from_min_max(pos2(x - 12.0, rect.min.y), pos2(x, rect.max.y))
            };
            p.rect_filled(r, 5, ACCENT);
            let c = r.center();
            for dx in [-2.0, 2.0] {
                p.line_segment([pos2(c.x + dx, c.y - 10.0), pos2(c.x + dx, c.y + 10.0)], Stroke::new(1.5, Color32::WHITE));
            }
        }
        if let Some(hover) = resp.hover_pos().filter(|_| self.drag.is_none() && !busy) {
            p.line_segment([pos2(hover.x, rect.min.y), pos2(hover.x, rect.max.y)], Stroke::new(1.0, Color32::from_white_alpha(170)));
            // Die Zeitangabe bleibt in der Leiste. Ist die sehr schmal (Fenster stark vergrößert),
            // steht sie am Rand: clamp mit min > max wäre ein Absturz.
            let lo = rect.left() + 30.0;
            let at = pos2(hover.x.clamp(lo, (rect.right() - 30.0).max(lo)), rect.min.y + 5.0);
            theme::paint_badge(&p, at, Align2::CENTER_TOP, &fmt_time(t_of(hover.x)), Color32::from_black_alpha(215), Color32::WHITE);
        }
        if !busy {
            let near = resp.hover_pos().is_some_and(|h| (h.x - xs).abs() <= GRAB || (h.x - xe).abs() <= GRAB);
            let _ = resp.on_hover_cursor(if near || self.drag.is_some() { CursorIcon::ResizeHorizontal } else { CursorIcon::PointingHand });
        }
        // Darunter: Anfang, ein kurzer Tipp, Ende.
        let (row, _) = ui.allocate_exact_size(vec2(rect.width(), 20.0), Sense::hover());
        let p = ui.painter();
        let small = FontId::proportional(12.5);
        p.text(row.left_center(), Align2::LEFT_CENTER, "0:00", small.clone(), MUTED);
        p.text(row.right_center(), Align2::RIGHT_CENTER, format_duration(m.duration), small.clone(), MUTED);
        if row.width() > 640.0 {
            let tip = "Griffe ziehen · die Mitte verschiebt alles · Klick setzt den näheren Griff · Pfeiltasten: Feinschritt";
            p.text(row.center(), Align2::CENTER_CENTER, tip, small, MUTED);
        }
    }

    fn steps_ui(&mut self, ui: &mut egui::Ui, m: &Media) {
        let (from, to) = (self.from(m), self.end);
        let shift = ui.input(|i| i.modifiers.shift);
        let start_tip = match self.mode {
            Mode::Fast => "Zum Schnittpunkt davor / danach (mit Umschalt: etwa 5 Sekunden)",
            Mode::Exact => "Ein Bild zurück / vor (mit Umschalt: 1 Sekunde)",
        };
        let end_tip = "Ein Bild zurück / vor (mit Umschalt: 1 Sekunde)";
        let mut act: Option<(Handle, bool)> = None;
        ui.add_enabled_ui(!self.busy(), |ui| {
            ui.horizontal(|ui| {
                ui.label(muted("Start"));
                ui.label(RichText::new(fmt_time(from)).font(bold(17.0)).color(TEXT));
                if ui.button("◀").on_hover_text(start_tip).clicked() {
                    act = Some((Handle::Start, false));
                }
                if ui.button("▶").on_hover_text(start_tip).clicked() {
                    act = Some((Handle::Start, true));
                }
                ui.add_space(24.0);
                ui.label(muted("Länge"));
                ui.label(RichText::new(fmt_len(to - from)).font(bold(17.0)).color(Color32::WHITE));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("▶").on_hover_text(end_tip).clicked() {
                        act = Some((Handle::End, true));
                    }
                    if ui.button("◀").on_hover_text(end_tip).clicked() {
                        act = Some((Handle::End, false));
                    }
                    ui.label(RichText::new(fmt_time(to)).font(bold(17.0)).color(TEXT));
                    ui.label(muted("Ende"));
                });
            });
        });
        if let Some((handle, forward)) = act {
            self.step(handle, forward, shift);
        }
    }

    /// Schnitt-Art, Papierkorb-Haken, Speichern (bzw. Fortschritt und Abbrechen) in einer Karte.
    fn action_ui(&mut self, ui: &mut egui::Ui, m: &Media, encoder: Option<Encoder>) {
        let plan = m.plan(self.start, self.end, self.mode);
        let ready = plan.is_some() && self.ffmpeg.is_some();
        let progress = self.save_progress();
        let busy = progress.is_some();
        let info = match &plan {
            None if self.end - self.from(m) < MIN_LEN - 1e-3 => {
                format!("Der Ausschnitt ist zu kurz: Er muss mindestens {} Sekunden lang sein.", fmt_secs(MIN_LEN))
            }
            None => "Zieh die roten Griffe, um vorne oder hinten etwas abzuschneiden.".to_string(),
            Some(plan) => {
                let name = match &self.target_name {
                    Some((name, at)) if at.elapsed() < NAME_TTL => name.clone(),
                    _ => {
                        let path = trim::trimmed_path(&self.item.path);
                        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        self.target_name = Some((name.clone(), Instant::now()));
                        name
                    }
                };
                let original = if self.remove_original { "das Original kommt in den Papierkorb" } else { "das Original bleibt" };
                let how = if plan.encode { "bildgenau" } else { "verlustfrei" };
                format!("Neue Datei „{name}“ ({}, {how}); {original}.", fmt_len(plan.to - plan.from))
            }
        };
        let mut mode = self.mode;
        let hint = mode_hint(m, mode, encoder);
        let (mut save, mut cancel) = (false, false);
        let remove_original = &mut self.remove_original;
        let message = &self.message;
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.add_enabled_ui(!busy, |ui| {
                    ui.label(RichText::new("Schnitt").font(bold(17.0)).color(Color32::WHITE));
                    ui.add_space(10.0);
                    if theme::pill(ui, mode == Mode::Fast, "Schnell, ohne Qualitätsverlust").clicked() {
                        mode = Mode::Fast;
                    }
                    if theme::pill(ui, mode == Mode::Exact, "Bildgenau").clicked() {
                        mode = Mode::Exact;
                    }
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if let Some((text, _, finishing)) = &progress {
                        cancel = ui.button("Abbrechen").clicked();
                        ui.add_space(8.0);
                        ui.label(RichText::new(text).color(TEXT));
                        if *finishing {
                            ui.spinner();
                        }
                    } else {
                        let fill = if ready { ACCENT } else { Color32::from_rgb(58, 62, 74) };
                        save = theme::color_button(ui, "✂  Gekürzt speichern", fill).clicked() && ready;
                    }
                });
            });
            if let Some((_, done, _)) = &progress {
                ui.add_space(8.0);
                theme::progress(ui, *done, ACCENT);
            }
            ui.add_space(4.0);
            ui.add(egui::Label::new(muted(hint)).wrap());
            ui.add_space(6.0);
            ui.add_enabled_ui(!busy, |ui| {
                ui.checkbox(remove_original, "Original danach in den Papierkorb verschieben")
                    .on_hover_text("Passt es nicht in den Papierkorb, fragt Windows vorher, ob es endgültig gelöscht werden soll.");
            });
            if progress.is_none() {
                ui.add_space(6.0);
                ui.add(egui::Label::new(muted(info)).wrap());
                if let Some((error, text)) = message {
                    ui.add(egui::Label::new(RichText::new(text).color(if *error { RED } else { MUTED })).wrap());
                }
            }
        });
        if cancel {
            self.cancel_save();
        }
        self.set_mode(mode);
        if save && let Some(plan) = plan {
            self.save(m, plan, encoder);
        }
    }

    fn save(&mut self, m: &Media, plan: Plan, encoder: Option<Encoder>) {
        let Some(ff) = self.ffmpeg.clone() else { return };
        let encode = plan.encode;
        crate::log::log(&format!(
            "Kürzen: {} von {:.2} s bis {:.2} s ({})",
            self.item.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            plan.from,
            plan.to,
            if encode { "bildgenau" } else { "schnell" }
        ));
        let job = CutJob {
            ffprobe: ffmpeg::find_ffprobe(&ff),
            ffmpeg: ff,
            source: self.item.path.clone(),
            plan,
            fps: m.fps,
            video_kbps: m.video_kbps,
            encoder: encoder.unwrap_or(Encoder::X264),
        };
        let progress = Arc::new(Progress::default());
        let (tx, rx) = mpsc::channel();
        let (p, ctx) = (progress.clone(), self.ctx.clone());
        let spawned = thread::Builder::new().name("trim-cut".into()).spawn(move || {
            let result = trim::cut(&job, &p);
            match &result {
                Err(e) if e == CANCELLED => crate::log::log("Kürzen abgebrochen"),
                Err(e) => crate::log::log(&format!("Kürzen ging nicht: {e}")),
                Ok(_) => {}
            }
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        match spawned {
            Ok(_) => {
                self.job = Some(Job { progress, rx, remove_original: self.remove_original, encode });
                self.message = None;
            }
            Err(e) => self.message = Some((true, format!("Speichern startet nicht: {e}"))),
        }
    }

    /// Pfeiltasten bewegen den zuletzt benutzten Griff (mit Umschalt weiter).
    fn keys(&mut self, ui: &egui::Ui) {
        if self.busy() || self.media.is_none() || ui.ctx().memory(|m| m.focused().is_some()) {
            return;
        }
        let (left, right, shift) = ui.input(|i| (i.key_pressed(Key::ArrowLeft), i.key_pressed(Key::ArrowRight), i.modifiers.shift));
        if left != right {
            self.step(self.last_handle, right, shift);
        }
    }
}

impl Drop for Editor {
    /// Wird RustClip mitten im Speichern beendet: abbrechen und kurz warten, bis FFmpeg beendet
    /// und die halb fertige Datei gelöscht ist. Auch Einlesen, Filmstreifen und Vorschaubilder
    /// anhalten und abwarten: Danach hat kein FFmpeg das Video mehr geöffnet, und das Original
    /// lässt sich in den Papierkorb verschieben.
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        // Ohne Absender endet der Vorschau-Thread.
        self.requests = None;
        self.cancel_save();
        if let Some(job) = &self.job {
            let _ = job.rx.recv_timeout(Duration::from_secs(3));
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.helpers.iter().any(|h| !h.is_finished()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Erklärung unter der Wahl „Schnell“ / „Bildgenau“.
fn mode_hint(m: &Media, mode: Mode, encoder: Option<Encoder>) -> String {
    match mode {
        Mode::Fast => {
            let every = m.keyframe_interval().map_or("an festen Stellen".to_string(), |g| format!("alle {} s", fmt_secs(g)));
            let end = if m.b_frames {
                "das Ende kann bei diesem Video ein paar Bilder danebenliegen"
            } else {
                "das Ende ist bildgenau"
            };
            format!(
                "Fertig in Sekunden und ohne jeden Qualitätsverlust. Der Start rastet dafür an Schnittpunkten ein \
                 ({every}), {end}."
            )
        }
        Mode::Exact => {
            let enc = encoder.unwrap_or(Encoder::X264);
            let time = if enc == Encoder::X264 {
                "auf dem Prozessor kann das so lange dauern wie der Ausschnitt"
            } else {
                "mit der Grafikkarte grob ein Drittel seiner Länge"
            };
            let quick = if m.b_frames {
                "Reicht der Ausschnitt bis zum Ende und liegt der Start auf einem Schnittpunkt, geht es schnell und verlustfrei."
            } else {
                "Liegt der Start auf einem Schnittpunkt, geht es schnell und verlustfrei."
            };
            format!(
                "Beginnt genau beim gewählten Bild. Der Ausschnitt wird dafür mit {} neu berechnet, in fast gleicher \
                 Qualität; {time}. {quick}",
                enc.label()
            )
        }
    }
}

/// Die Zeit an der Stelle `x` einer Zeitleiste, die bei `left` beginnt, `width` breit ist und
/// `duration` Sekunden zeigt. Links und rechts der Leiste unter 0 bzw. über `duration`.
fn time_at(x: f32, left: f32, width: f32, duration: f64) -> f64 {
    f64::from((x - left) / width.max(1.0)) * duration
}

/// Holt angeforderte Einzelbilder mit FFmpeg. Kommen beim Ziehen viele Anfragen, zählt je Griff
/// nur die neueste.
fn preview_worker(
    ff: PathBuf,
    file: PathBuf,
    rx: Receiver<(Handle, f64)>,
    shared: Arc<Mutex<Delivered>>,
    ctx: egui::Context,
    cancel: Arc<AtomicBool>,
) {
    while let Ok((handle, t)) = rx.recv() {
        let mut want: [Option<f64>; 2] = [None, None];
        want[handle as usize] = Some(t);
        while let Ok((handle, t)) = rx.try_recv() {
            want[handle as usize] = Some(t);
        }
        for (i, t) in want.into_iter().enumerate() {
            let Some(t) = t else { continue };
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let Some(img) = trim::frame_png(&ff, &file, t, PREVIEW_WIDTH, &cancel).and_then(|png| images::decode_png(&png)) else {
                continue;
            };
            let mut d = shared.lock().unwrap();
            if i == Handle::Start as usize {
                d.first = Some((t, img));
            } else {
                d.last = Some((t, img));
            }
            d.version += 1;
            drop(d);
            ctx.request_repaint();
        }
    }
}

fn texture(ctx: &egui::Context, name: &str, img: Rgba) -> egui::TextureHandle {
    let image = egui::ColorImage::from_rgba_unmultiplied([img.width as usize, img.height as usize], &img.pixels);
    ctx.load_texture(name, image, egui::TextureOptions::LINEAR)
}

/// Ein Vorschaubild mit Beschriftung. Gehört das gezeigte Bild noch zu einer älteren Position
/// (das neue wird gerade geholt), ist es etwas abgedunkelt.
fn frame_box(ui: &mut egui::Ui, tex: Option<&(f64, egui::TextureHandle)>, want: f64, size: egui::Vec2, label: &str) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 12, Color32::from_rgb(8, 10, 14));
    match tex {
        Some((shown, t)) => {
            let area = rect.shrink(1.0);
            let r = contain(t.resolution_vec2(), area);
            let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
            let fills = (r.width() - area.width()).abs() < 2.0 && (r.height() - area.height()).abs() < 2.0;
            let radius = if fills { 11 } else { 0 };
            p.add(egui::epaint::RectShape::filled(r, radius, Color32::WHITE).with_texture(t.id(), uv));
            if (shown - want).abs() > 1e-6 {
                p.rect_filled(r, radius, Color32::from_black_alpha(90));
            }
        }
        None => {
            p.text(rect.center(), Align2::CENTER_CENTER, "…", FontId::proportional(30.0), MUTED);
        }
    }
    p.rect_stroke(rect, 12, Stroke::new(1.0, BORDER), StrokeKind::Inside);
    theme::paint_badge(p, rect.left_top() + vec2(12.0, 12.0), Align2::LEFT_TOP, label, Color32::from_black_alpha(200), Color32::WHITE);
}

/// Größtes Rechteck mit dem Seitenverhältnis von `img`, das in `area` passt (mittig).
fn contain(img: egui::Vec2, area: Rect) -> Rect {
    let scale = (area.width() / img.x.max(1.0)).min(area.height() / img.y.max(1.0));
    Rect::from_center_size(area.center(), img * scale)
}

/// UV-Ausschnitt, damit ein Bild eine Fläche ganz füllt (wie CSS "object-fit: cover").
fn cover_uv(tex: egui::Vec2, target: egui::Vec2) -> Rect {
    let tex_aspect = tex.x / tex.y.max(1.0);
    let target_aspect = target.x / target.y.max(1.0);
    if tex_aspect > target_aspect {
        let w = target_aspect / tex_aspect;
        Rect::from_min_max(pos2((1.0 - w) / 2.0, 0.0), pos2((1.0 + w) / 2.0, 1.0))
    } else {
        let h = tex_aspect / target_aspect;
        Rect::from_min_max(pos2(0.0, (1.0 - h) / 2.0), pos2(1.0, (1.0 + h) / 2.0))
    }
}

/// Zeitpunkt: 75.344 -> "1:15,34", ab einer Stunde "1:02:03,45". Abgeschnitten, nicht gerundet:
/// Ein Bild bei 59,996 s gehört noch zur Sekunde 59. Hundertstel, damit sich die Zeit auch beim
/// Schritt um ein Bild ändert.
fn fmt_time(t: f64) -> String {
    let cs = (t.max(0.0) * 100.0 + 1e-6).floor() as u64;
    let (s, c) = (cs / 100, cs % 100);
    if s >= 3600 { format!("{}:{:02}:{:02},{c:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02},{c:02}", s / 60, s % 60) }
}

/// Länge, auf Hundertstel gerundet.
fn fmt_len(t: f64) -> String {
    fmt_time((t.max(0.0) * 100.0).round() / 100.0)
}

/// 2.0 -> "2", 1.5 -> "1,5".
fn fmt_secs(t: f64) -> String {
    let r = (t * 10.0).round() / 10.0;
    if r.fract() == 0.0 { format!("{}", r as i64) } else { format!("{r:.1}").replace('.', ",") }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ein Editor mit fertig eingelesenem Video (60 FPS, Schlüsselbild alle 2 s), ohne FFmpeg.
    fn editor(duration: f64) -> Editor {
        editor_in(duration, &egui::Context::default())
    }

    fn editor_in(duration: f64, ctx: &egui::Context) -> Editor {
        let item = Item::for_test(PathBuf::from(r"C:\Clips\Clip_2026-12-19_10-00-00.mp4"), Kind::Clip, Some(duration));
        let mut ed = Editor::empty(&item, None, ctx);
        let n = (duration * 60.0).round() as usize;
        let frames: Vec<f64> = (0..n).map(|i| i as f64 / 60.0).collect();
        let keyframes = frames.iter().step_by(120).copied().collect();
        ed.media = Some(Arc::new(Media {
            duration,
            frames,
            keyframes,
            fps: 60.0,
            width: 1920,
            height: 1080,
            has_audio: true,
            video_kbps: 20_000,
            b_frames: false,
        }));
        ed.end = duration;
        ed
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    /// Spielt Maus-Ereignisse in die echte Zeitleiste, ohne Fenster.
    struct Maus {
        ctx: egui::Context,
        time: f64,
        /// Wo die Zeitleiste im letzten Bild lag.
        rect: Rect,
    }

    impl Maus {
        fn new() -> Maus {
            Maus { ctx: egui::Context::default(), time: 0.0, rect: Rect::NOTHING }
        }

        fn frame(&mut self, ed: &mut Editor, events: Vec<egui::Event>) {
            self.time += 1.0 / 60.0;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1100.0, 300.0))),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let media = ed.media.clone().unwrap();
            let mut rect = Rect::NOTHING;
            self.ctx
                .run_ui(input, |ui| {
                    rect = Rect::from_min_size(ui.cursor().min, vec2(ui.available_width(), TIMELINE_H));
                    ed.timeline_ui(ui, &media);
                })
                .drop_without_applying_deltas();
            self.rect = rect;
        }

        fn x(&self, ed: &Editor, t: f64) -> f32 {
            self.rect.left() + (t / ed.media.as_ref().unwrap().duration) as f32 * self.rect.width()
        }

        /// Bei `from` drücken, in Schritten nach `to` ziehen (auch über die Leiste hinaus), loslassen.
        fn drag(&mut self, ed: &mut Editor, from: f32, to: f32) {
            let y = self.rect.center().y;
            let button = |x: f32, pressed| egui::Event::PointerButton {
                pos: pos2(x, y),
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            self.frame(ed, vec![egui::Event::PointerMoved(pos2(from, y))]);
            self.frame(ed, vec![button(from, true)]);
            for i in 1..=20 {
                self.frame(ed, vec![egui::Event::PointerMoved(pos2(from + (to - from) * i as f32 / 20.0, y))]);
            }
            self.frame(ed, vec![button(to, false)]);
            self.frame(ed, vec![]);
        }
    }

    #[test]
    fn griff_neben_der_linie_gepackt_kommt_bis_an_den_rand() {
        // 10 Minuten, beide Schnitt-Arten: die Griffe 3 bis 13 Pixel neben der Linie packen und
        // weit über den Rand ziehen, wie mit der Maus in der echten Zeitleiste.
        for mode in [Mode::Fast, Mode::Exact] {
            for d in [3.0f32, 10.0, 13.0] {
                let mut maus = Maus::new();
                let mut ed = editor_in(600.0, &maus.ctx);
                ed.set_mode(mode);
                ed.set_start(100.0);
                ed.set_end(500.0);
                maus.frame(&mut ed, vec![]);
                let (from, to) = (maus.x(&ed, ed.end) + d, maus.rect.right() + 300.0);
                maus.drag(&mut ed, from, to);
                assert!(close(ed.end, 600.0), "{mode:?}, {d} px: Ende {}", ed.end);
                let (from, to) = (maus.x(&ed, ed.start) - d, maus.rect.left() - 300.0);
                maus.drag(&mut ed, from, to);
                assert_eq!(ed.start, 0.0, "{mode:?}, {d} px: Start {}", ed.start);
            }
        }
        // In der Leiste bleibt der Abstand zur Linie: Der Griff springt nicht unter die Maus.
        let mut maus = Maus::new();
        let mut ed = editor_in(600.0, &maus.ctx);
        ed.set_mode(Mode::Exact);
        ed.set_end(500.0);
        maus.frame(&mut ed, vec![]);
        let (from, to) = (maus.x(&ed, 500.0) + 10.0, maus.x(&ed, 300.0) + 10.0);
        maus.drag(&mut ed, from, to);
        assert!((ed.end - 300.0).abs() < 0.05, "{}", ed.end);
    }

    #[test]
    fn griffe_halten_abstand_und_rasten_ein() {
        let mut ed = editor(60.0);
        ed.set_start(10.7);
        assert!(close(ed.start, 10.0), "{}", ed.start);
        ed.set_end(10.2);
        assert!(close(ed.end, 10.5), "Mindestlänge: {}", ed.end);
        ed.set_end(20.0);
        // Start hinter das Ende gezogen: bleibt beim letzten Schnittpunkt, der noch passt.
        ed.set_start(30.0);
        assert!(close(ed.start, 18.0), "{}", ed.start);
        // Genau: rastet auf Bildern ein; zurück auf schnell: aufs nächste Schlüsselbild.
        ed.set_mode(Mode::Exact);
        ed.set_start(10.71);
        assert!(close(ed.start, 10.7166666666), "{}", ed.start);
        ed.set_mode(Mode::Fast);
        assert!(close(ed.start, 10.0), "{}", ed.start);
        // Ganz an den Anfang: 0 (vom Dateianfang).
        ed.set_start(0.4);
        assert_eq!(ed.start, 0.0);
    }

    #[test]
    fn ausschnitt_verschieben_und_schritte() {
        let mut ed = editor(60.0);
        ed.set_start(10.0);
        ed.set_end(20.0);
        ed.move_range(35.0, 5.0, 10.0);
        assert!(close(ed.start, 30.0) && close(ed.end, 40.0), "{} {}", ed.start, ed.end);
        // Ans Ende geschoben: bleibt im Video, die Länge bleibt.
        ed.move_range(70.0, 5.0, 10.0);
        assert!(close(ed.start, 50.0) && close(ed.end, 60.0), "{} {}", ed.start, ed.end);
        ed.step(Handle::Start, false, false);
        assert!(close(ed.start, 48.0));
        // Umschalt: etwa 5 s (Gleichstand zwischen 52 und 54: in Schrittrichtung), zurück hebt es auf.
        ed.step(Handle::Start, true, true);
        assert!(close(ed.start, 54.0), "{}", ed.start);
        ed.step(Handle::Start, false, true);
        assert!(close(ed.start, 48.0), "{}", ed.start);
        ed.step(Handle::End, false, false);
        assert!(close(ed.end, 60.0 - 1.0 / 60.0));
        assert_eq!(ed.last_handle, Handle::End);

        // Ein kurzer Ausschnitt ans Ende geschoben: Rastet der Start hinter der Stelle ein, passte er
        // nicht mehr ganz ins Video. Dann fängt er am Schnittpunkt davor an und bleibt so lang.
        let mut ed = editor(30.3);
        ed.set_start(10.0);
        ed.set_end(11.0);
        ed.move_range(40.0, 0.5, 1.0);
        assert!(close(ed.start, 28.0) && close(ed.end, 29.0), "{} {}", ed.start, ed.end);
        let m = ed.media.clone().unwrap();
        assert!(m.plan(ed.start, ed.end, ed.mode).is_some());
    }

    #[test]
    fn zeiten_und_bildflaechen() {
        assert_eq!(fmt_time(75.34), "1:15,34");
        assert_eq!(fmt_time(0.021333), "0:00,02");
        assert_eq!(fmt_time(10.0), "0:10,00");
        assert_eq!(fmt_time(14399.0 / 240.0), "0:59,99", "letztes Bild bei 240 FPS");
        assert_eq!(fmt_time(3723.45), "1:02:03,45");
        assert_eq!(fmt_len(7.28999), "0:07,29");
        assert_eq!(fmt_len(10.004999), "0:10,00");
        assert_eq!(fmt_secs(2.0), "2");
        assert_eq!(fmt_secs(1.5), "1,5");
        let r = contain(vec2(1920.0, 1080.0), Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 400.0)));
        assert!((r.width() - 400.0).abs() < 0.01 && (r.height() - 225.0).abs() < 0.01 && (r.center().y - 200.0).abs() < 0.01);
        let uv = cover_uv(vec2(160.0, 90.0), vec2(80.0, 90.0));
        assert!((uv.width() - 0.5).abs() < 0.001 && uv.height() == 1.0);
    }
}
