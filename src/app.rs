//! Das Hauptfenster: Seitenleiste mit Logo, Startseite mit großen Knöpfen, Clip-Galerie mit
//! Vorschaubildern und Einstellungen. Es zeichnet nur neu, wenn sich etwas ändert
//! (Statuswechsel, Maus, Timer); im Leerlauf und minimiert kostet es praktisch nichts.

use crate::config::{
    self, AudioSource, CLIP_PRESETS, ClipSound, EncoderChoice, FPS_PRESETS, MAX_CLIP_SECS, MAX_FPS, MIN_CLIP_SECS, MIN_FPS,
    Quality, Resolution, Settings,
};
use crate::editor::{Editor, Outcome};
use crate::engine::{self, Engine, RecState, Status, format_duration, format_size};
use crate::ffmpeg::Encoder;
use crate::gallery::{Item, Kind, Library};
use crate::hotkey::{Action, Binding, Capture, CaptureResult, Hotkeys};
use crate::images;
use crate::sound::{self, Cue};
use crate::theme::{self, ACCENT, BORDER, CARD, CARD_HOVER, GOLD, GREEN, Glyph, MUTED, RED, TEXT, YELLOW, bold, muted};
use crate::winutil;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Layout, Margin, Rect, RichText, Sense, Stroke,
    StrokeKind, pos2, vec2,
};
use std::collections::{HashMap, HashSet};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CARD_MIN_W: f32 = 250.0;
const CARD_GAP: f32 = 16.0;
const THUMB_CACHE_MAX: usize = 80;
/// Geänderte Einstellungen werden gespeichert, wenn sie so lange gleich geblieben sind.
const SAVE_DELAY: Duration = Duration::from_millis(700);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    Clips,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Clips,
    Recordings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ExitState {
    Running,
    /// Fenster soll schließen, aber eine Aufnahme läuft: nachfragen.
    Asking,
    /// Es wird noch gespeichert (die Aufnahme oder was gerade lief), danach schließt das Fenster.
    /// Eine Fehlermeldung ab `since` heißt: Das Speichern vor dem Beenden ging schief.
    Saving { since: Instant },
    /// Das Speichern vor dem Beenden ging schief: Grund zeigen und nachfragen.
    Failed(String),
    /// Der Nutzer will trotzdem beenden: Das Schließen wird nicht mehr abgefangen.
    Closing,
}

/// Was beim Schließen des Fensters zu tun ist (siehe [`exit_step`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CloseSteps {
    /// Den Schließen-Wunsch abfangen: Das Fenster bleibt offen.
    cancel: bool,
    /// Das Fenster nach vorn holen (auch aus der Taskleiste), weil ein Dialog zu sehen sein soll.
    show: bool,
    /// Jetzt schließen.
    close: bool,
    /// Gleich noch einmal nachsehen: Es wird noch gespeichert.
    poll: bool,
}

/// Entscheidet, was beim Schließen passiert. Ohne Fenster und Aufnahme, damit es sich testen lässt.
/// `recording`/`saving`: Läuft eine normale Aufnahme, wird gerade etwas gespeichert?
/// `failure(since)` liefert den Text, falls das Speichern vor dem Beenden schiefging.
/// Ergebnis: neuer Zustand (None = bleibt) und was zu tun ist.
fn exit_step(
    state: &ExitState,
    close_requested: bool,
    recording: bool,
    saving: bool,
    now: Instant,
    failure: impl FnOnce(Instant) -> Option<String>,
) -> (Option<ExitState>, CloseSteps) {
    // Schließen abfangen und das Fenster mit dem Dialog nach vorn holen.
    let intercept = CloseSteps { cancel: true, show: true, ..Default::default() };
    let intercept_again = if close_requested { intercept } else { CloseSteps::default() };
    match state {
        ExitState::Running if close_requested && recording => (Some(ExitState::Asking), intercept),
        // Es wird noch gespeichert, z. B. eine gerade gestoppte lange Aufnahme: abwarten. Sonst
        // bliebe das Fenster beim Beenden hängen, und die halb fertige Datei ginge verloren.
        ExitState::Running if close_requested && saving => (Some(ExitState::Saving { since: now }), intercept),
        ExitState::Running | ExitState::Closing => (None, CloseSteps::default()),
        ExitState::Asking | ExitState::Failed(_) => (None, intercept_again),
        ExitState::Saving { .. } if recording || saving => (None, CloseSteps { poll: true, ..intercept_again }),
        ExitState::Saving { since } => match failure(*since) {
            Some(text) => (Some(ExitState::Failed(text)), CloseSteps { show: true, ..intercept_again }),
            None => (Some(ExitState::Closing), CloseSteps { close: true, ..Default::default() }),
        },
    }
}

/// So beginnt die Meldung der Engine, wenn eine normale Aufnahme nicht gespeichert werden konnte.
const RECORDING_NOT_SAVED: &str = "Aufnahme nicht gespeichert";

/// Ging das Speichern der Aufnahme vor dem Beenden schief? Ja, wenn die Engine seit `since` (dem
/// Moment, in dem das Beenden begann: als die Rückfrage erschien, oder ohne Rückfrage, als das
/// Warten aufs Speichern begann) eine Aufnahme nicht speichern konnte.
/// Sie hält diesen Fehler eigens fest, damit ihn keine spätere Meldung verdeckt. Andere
/// Fehlermeldungen (z. B. ein abgelehnter Aufnahme-Start) halten das Beenden nicht auf.
fn exit_failure(st: &Status, since: Instant) -> Option<String> {
    match &st.save_failure {
        Some((at, text)) if *at > since => {
            Some(exit_failure_text(text.strip_prefix(RECORDING_NOT_SAVED).unwrap_or(text)))
        }
        _ => None,
    }
}

/// Text für den Dialog, wenn das Speichern vor dem Beenden schiefging. `reason`: was in der
/// Meldung nach „Aufnahme nicht gespeichert“ steht, samt allem, was die Engine dazu schreibt.
/// Ob die Rohdaten erhalten bleiben, weiß nur sie (bei einer leeren Aufnahme z. B. gibt es
/// keine): Darum hier nichts dazu erfinden.
fn exit_failure_text(reason: &str) -> String {
    let reason = reason.trim_start_matches(':').trim().trim_end_matches('.');
    let reason = if reason.is_empty() { String::new() } else { format!(": {reason}") };
    format!("Die Aufnahme konnte nicht gespeichert werden{reason}.")
}

/// Ging das Kürzen schief, seit das Beenden begann (`since`, siehe [`exit_failure`])? Dann der
/// Text für den Dialog. `failure`: wann und warum das Kürzen zuletzt schiefging.
fn trim_exit_failure(failure: Option<&(Instant, String)>, since: Instant) -> Option<String> {
    let (_, reason) = failure.filter(|(at, _)| *at > since)?;
    Some(format!("Der gekürzte Clip konnte nicht gespeichert werden: {reason}"))
}

/// So beginnt der Text, wenn beim Beenden das Original eines gekürzten Clips liegen blieb.
const ORIGINAL_KEPT: &str = "Der gekürzte Clip ist gespeichert, aber das Original blieb";

/// Kamen Originale gekürzter Clips nicht in den Papierkorb, seit das Beenden begann (siehe
/// [`trim_exit_failure`])? Ein Absatz je Original. Lehnte der Nutzer die Nachfrage von Windows ab,
/// steht hier nichts.
fn recycle_exit_failure(failures: &[(Instant, String)], since: Instant) -> Option<String> {
    joined(failures.iter().filter(|(at, _)| *at > since).map(|(_, reason)| Some(format!("{ORIGINAL_KEPT}: {reason}"))))
}

/// Alles, was beim Beenden schiefging, in einem Text (ein Absatz je Fehler), oder nichts.
fn joined(texts: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    let texts: Vec<String> = texts.into_iter().flatten().collect();
    (!texts.is_empty()).then(|| texts.join("\n\n"))
}

/// Überschrift des Dialogs, wenn beim Beenden etwas schiefging. Blieb nur ein Original liegen
/// (dessen Text steht immer zuletzt, siehe `handle_close`), ging beim Speichern nichts schief.
fn failed_title(text: &str) -> &'static str {
    if text.starts_with(ORIGINAL_KEPT) { "Original nicht gelöscht" } else { "Speichern fehlgeschlagen" }
}

/// So lange stehen Meldungen unten rechts: Erfolge ab ihrem Entstehen, Fehler ab dem ersten Bild,
/// in dem das Fenster vorn ist (siehe [`error_since`]).
const OK_TOAST: Duration = Duration::from_secs(4);
const ERROR_TOAST: Duration = Duration::from_secs(8);

/// Seit wann ein Fehler zu sehen ist: ab dem ersten Bild, in dem das Fenster vorn ist. Minimiert
/// oder hinter einem Spiel sieht ihn niemand. `seen` merkt sich den Stand (Fehler von wann, seit
/// wann zu sehen), ein neuer Fehler beginnt von vorn.
fn error_since(seen: &mut Option<(Instant, Option<Instant>)>, error_at: Instant, focused: bool, now: Instant) -> Option<Instant> {
    let since = match *seen {
        Some((at, since)) if at == error_at => since,
        _ => None,
    };
    let since = since.or(focused.then_some(now));
    *seen = Some((error_at, since));
    since
}

/// Was unten rechts steht, Älteres zuerst: die neueste Meldung, wenn sie ein Erfolg ist, und der
/// neueste Fehler, auch wenn danach noch Erfolge kamen (sonst bekäme ihn, wer gerade spielt, nie
/// zu sehen). `error`: wann er entstand, Text, seit wann er zu sehen ist. Dazu, wann sich das
/// Bild von selbst wieder ändert.
fn toast_items(
    newest: Option<(bool, String, Instant)>,
    error: Option<(Instant, String, Option<Instant>)>,
    now: Instant,
) -> (Vec<(bool, String)>, Option<Duration>) {
    let mut items = Vec::new();
    let mut wake: Option<Duration> = None;
    if let Some((true, text, at)) = newest {
        let age = now.saturating_duration_since(at);
        if age < OK_TOAST {
            items.push((at, true, text));
            wake = Some(OK_TOAST - age);
        }
    }
    if let Some((at, text, since)) = error {
        match since.map(|s| now.saturating_duration_since(s)) {
            Some(age) if age >= ERROR_TOAST => {}
            Some(age) => {
                items.push((at, false, text));
                let left = ERROR_TOAST - age;
                wake = Some(wake.map_or(left, |w| w.min(left)));
            }
            // Noch nicht zu sehen gewesen: bleibt, bis das Fenster vorn ist.
            None => items.push((at, false, text)),
        }
    }
    items.sort_by_key(|(at, _, _)| *at);
    (items.into_iter().map(|(_, ok, text)| (ok, text)).collect(), wake)
}

/// Zahlenfelder (DragValue), deren Wert erst gilt, wenn die Eingabe fertig ist.
#[derive(Clone, Copy)]
enum NumField {
    ClipMinutes,
    ClipSeconds,
    Fps,
}

/// Der noch nicht übernommene Wert eines Zahlenfelds, das gerade bearbeitet wird.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Held {
    /// Stand der Einstellung, als die Bearbeitung begann.
    from: u32,
    value: u32,
}

/// Der gehaltene Wert eines Zahlenfelds, solange die Einstellung (`setting`) noch auf dem Stand
/// vom Beginn der Bearbeitung ist. Wurde sie inzwischen anders geändert (z. B. mit einem der
/// Knöpfe daneben), gilt diese Änderung, und der gehaltene Wert verfällt.
fn held_value(held: &mut Option<Held>, setting: u32) -> Option<u32> {
    if held.is_some_and(|h| h.from != setting) {
        *held = None;
    }
    held.map(|h| h.value)
}

/// Ein Zahlenfeld übernimmt seinen Wert erst, wenn die Eingabe fertig ist: nach dem Ziehen mit
/// der Maus beim Loslassen, beim Tippen mit Enter oder beim Verlassen des Felds. Zwischenwerte
/// würden sonst sofort gelten, also den Puffer kürzen (Clip-Länge) oder FFmpeg neu starten (FPS).
/// `held` hält den Wert, solange das Feld bearbeitet wird (`editing`: es wird gezogen oder hat
/// den Fokus). Ist das Feld gesperrt (`enabled` = false, z. B. während einer Aufnahme), verfällt
/// er. Ergebnis: der Wert, der jetzt übernommen werden soll.
fn settle_number(
    held: &mut Option<Held>,
    setting: u32,
    value: u32,
    editing: bool,
    changed: bool,
    enabled: bool,
) -> Option<u32> {
    if !enabled {
        *held = None;
        None
    } else if editing {
        *held = Some(Held { from: setting, value });
        None
    } else if held.take().is_some() || changed {
        Some(value)
    } else {
        None
    }
}

/// Welche Vorschaubilder fliegen raus, damit höchstens `max` bleiben? Die am längsten nicht
/// gezeigten, aber nie eins, das ab Bild `keep_from` gezeigt wurde: Das ist gerade zu sehen und
/// würde sofort neu geladen. Sind mehr zu sehen als `max`, bleiben eben vorübergehend mehr.
fn thumbs_to_evict<K>(entries: impl Iterator<Item = (K, u64)>, max: usize, keep_from: u64) -> Vec<K> {
    let mut count = 0usize;
    let mut old: Vec<(K, u64)> = Vec::new();
    for (key, used) in entries {
        count += 1;
        if used < keep_from {
            old.push((key, used));
        }
    }
    old.sort_by_key(|(_, used)| *used);
    old.truncate(count.saturating_sub(max));
    old.into_iter().map(|(key, _)| key).collect()
}

enum CardAction {
    Play(PathBuf),
    Reveal(PathBuf),
    Delete(PathBuf),
    /// Im Editor öffnen, um Anfang oder Ende abzuschneiden.
    Trim(Item),
}

/// Vorschaubilder als Texturen. Geladen wird nur, was sichtbar ist, höchstens 6 pro Bild,
/// und es bleiben höchstens 80 im Speicher (die am längsten nicht gezeigten fliegen raus;
/// nur wenn mehr gleichzeitig zu sehen sind, entsprechend mehr).
#[derive(Default)]
struct Thumbs {
    map: HashMap<PathBuf, (egui::TextureHandle, u64)>,
    failed: HashSet<PathBuf>,
    frame: u64,
    loaded_this_frame: usize,
}

impl Thumbs {
    fn begin_frame(&mut self) {
        // Was im letzten Bild nicht zu sehen war, darf raus (z. B. nach dem Wechsel auf eine
        // Seite mit weniger Vorschaubildern).
        self.trim(self.frame);
        self.frame += 1;
        self.loaded_this_frame = 0;
    }

    /// Hält den Speicher bei höchstens THUMB_CACHE_MAX, ohne die ab Bild `keep_from` gezeigten anzufassen.
    fn trim(&mut self, keep_from: u64) {
        if self.map.len() <= THUMB_CACHE_MAX {
            return;
        }
        let entries = self.map.iter().map(|(p, (_, used))| (p, *used));
        let evict: Vec<PathBuf> = thumbs_to_evict(entries, THUMB_CACHE_MAX, keep_from).into_iter().cloned().collect();
        for p in evict {
            self.map.remove(&p);
        }
    }

    fn get(&mut self, ctx: &egui::Context, path: &Path) -> Option<egui::TextureHandle> {
        if let Some((tex, used)) = self.map.get_mut(path) {
            *used = self.frame;
            return Some(tex.clone());
        }
        if self.failed.contains(path) {
            return None;
        }
        if self.loaded_this_frame >= 6 {
            ctx.request_repaint();
            return None;
        }
        self.loaded_this_frame += 1;
        let Some(img) = std::fs::read(path).ok().and_then(|b| images::decode_png(&b)) else {
            self.failed.insert(path.to_path_buf());
            return None;
        };
        let color = egui::ColorImage::from_rgba_unmultiplied([img.width as usize, img.height as usize], &img.pixels);
        let tex = ctx.load_texture(format!("thumb:{}", path.display()), color, texture_options());
        self.insert(path.to_path_buf(), tex.clone());
        Some(tex)
    }

    /// Nimmt ein frisch geladenes Vorschaubild auf. Raus fliegt dabei keins, das in diesem oder im
    /// letzten Bild zu sehen war: Es kommt in diesem Bild vielleicht erst noch dran (nach dem
    /// Hochscrollen wird z. B. oben zuerst Neues geladen) und müsste sonst sofort neu geladen werden.
    fn insert(&mut self, path: PathBuf, tex: egui::TextureHandle) {
        self.map.insert(path, (tex, self.frame));
        self.trim(self.frame.saturating_sub(1));
    }

    fn retain(&mut self, keep: &HashSet<PathBuf>) {
        self.map.retain(|p, _| keep.contains(p));
        self.failed.retain(|p| keep.contains(p));
    }
}

fn texture_options() -> egui::TextureOptions {
    egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear))
}

/// Nur im Testmodus (RUSTCLIP_HOME gesetzt): ein künstlicher Mauszeiger und Scrollen für
/// automatische Bildschirmfotos, ohne die echte Maus zu bewegen.
/// RUSTCLIP_TEST_POINTER=x,y und RUSTCLIP_TEST_SCROLL=Pixel nach unten.
struct TestInput {
    pointer: egui::Pos2,
    scroll: f32,
    frames: u32,
    /// RUSTCLIP_TEST_CLICKS=1: Steht in dieser Datei „x,y“, klickt der Test einmal dorthin.
    click_file: Option<PathBuf>,
    /// Loslassen des Test-Klicks, im Bild nach dem Drücken.
    release: Option<egui::Pos2>,
}

impl TestInput {
    fn from_env() -> Option<TestInput> {
        config::dev_home()?;
        let pointer = std::env::var("RUSTCLIP_TEST_POINTER").ok().and_then(|s| {
            let (x, y) = s.split_once(',')?;
            Some(pos2(x.trim().parse().ok()?, y.trim().parse().ok()?))
        });
        let scroll: f32 = std::env::var("RUSTCLIP_TEST_SCROLL").ok().and_then(|s| s.parse().ok()).unwrap_or(0.0);
        let click_file = std::env::var_os("RUSTCLIP_TEST_CLICKS").map(|_| config::config_dir().join("test-click.txt"));
        if pointer.is_none() && scroll == 0.0 && click_file.is_none() {
            return None;
        }
        Some(TestInput { pointer: pointer.unwrap_or(pos2(700.0, 500.0)), scroll, frames: 0, click_file, release: None })
    }

    fn inject(&mut self, raw: &mut egui::RawInput) {
        self.frames += 1;
        // Echte Zeiger-Ereignisse verwerfen (das Fenster liegt außerhalb des Bildschirms).
        raw.events.retain(|e| !matches!(e, egui::Event::PointerGone | egui::Event::PointerMoved(_)));
        raw.events.push(egui::Event::PointerMoved(self.pointer));
        if self.scroll != 0.0 && self.frames == 3 {
            raw.events.push(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: vec2(0.0, -self.scroll),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: egui::Modifiers::NONE,
            });
        }
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        if let Some(pos) = self.release.take() {
            raw.events.push(button(pos, false));
        }
        if let Some(file) = &self.click_file
            && let Ok(text) = std::fs::read_to_string(file)
        {
            let _ = std::fs::remove_file(file);
            // „x,y“ klickt dorthin, „move:x,y“ fährt nur mit der Maus dorthin. „down:x,y“ drückt
            // die Taste dort, „up:x,y“ lässt sie dort los: Dazwischen ziehen „move:“-Zeilen.
            let text = text.trim();
            let (kind, coords) =
                ["move:", "down:", "up:"].into_iter().find_map(|p| Some((p, text.strip_prefix(p)?))).unwrap_or(("", text));
            if let Some((x, y)) = coords.split_once(',')
                && let (Ok(x), Ok(y)) = (x.trim().parse::<f32>(), y.trim().parse::<f32>())
            {
                self.pointer = pos2(x, y);
                raw.events.push(egui::Event::PointerMoved(self.pointer));
                match kind {
                    "move:" => {}
                    "down:" => raw.events.push(button(self.pointer, true)),
                    "up:" => raw.events.push(button(self.pointer, false)),
                    _ => {
                        raw.events.push(button(self.pointer, true));
                        self.release = Some(self.pointer);
                    }
                }
            }
        }
    }
}

/// Das Original eines gekürzten Clips wandert gerade in den Papierkorb (im Hintergrund: Passt es
/// nicht hinein, fragt Windows, ob es endgültig gelöscht werden soll).
struct Recycle {
    /// Name der neuen, gekürzten Datei (für die Meldung).
    name: String,
    original: PathBuf,
    rx: std::sync::mpsc::Receiver<Result<(), String>>,
}

pub struct App {
    engine: Arc<Engine>,
    hotkeys: Hotkeys,
    library: Library,
    draft: Settings,
    dirty_since: Option<Instant>,
    page: Page,
    /// In der Seitenleiste gewählt: Gewechselt wird erst am Ende des Bilds (siehe `sidebar`).
    next_page: Option<Page>,
    filter: Filter,
    logo: egui::TextureHandle,
    thumbs: Thumbs,
    items: Vec<Item>,
    /// Wie viele RustClip-Videos der Ordner hat, auch die, die nicht mehr in der Liste stehen.
    items_total: usize,
    items_version: u64,
    scanned_dir: PathBuf,
    seen_saved: u64,
    capture: Option<(Action, Capture)>,
    hotkey_note: Option<(bool, String)>,
    /// Noch nicht übernommene Werte der Zahlenfelder, die gerade bearbeitet werden (je `NumField`).
    held_numbers: [Option<Held>; 3],
    confirm_delete: Option<PathBuf>,
    /// Offener Editor zum Kürzen (auf der Seite „Clips“).
    editor: Option<Editor>,
    /// „Wirklich verwerfen?“ gilt nur für die Aufnahme, die beim Klick lief (ihre Startzeit).
    confirm_discard: Option<Instant>,
    exit: ExitState,
    /// Beim Beenden schon einmal „Aufnahme stoppen und speichern“ geschickt (Sicherheitsnetz).
    exit_stop_sent: bool,
    /// Wann die Rückfrage beim Beenden erschien: Ab da zählt ein Speicherfehler als Fehler beim
    /// Beenden, auch einer, der passiert, während die Frage noch offen ist.
    exit_asked_at: Instant,
    local_msg: Option<(bool, String, Instant)>,
    /// Der zuletzt gemeldete eigene Fehler: Eine spätere Erfolgsmeldung verdrängt ihn nicht.
    local_error: Option<(Instant, String)>,
    /// Der zuletzt gezeigte Fehler (wann er entstand) und seit wann er zu sehen ist.
    error_seen: Option<(Instant, Option<Instant>)>,
    /// Ein eigener Clip-Sound wird gerade umgewandelt: sein Dateiname und das Ergebnis.
    sound_job: Option<(String, std::sync::mpsc::Receiver<Result<(), String>>)>,
    /// Originale gekürzter Clips, die gerade in den Papierkorb wandern.
    recycles: Vec<Recycle>,
    /// Wann und warum das Kürzen zuletzt schiefging (für den Dialog beim Beenden).
    trim_failure: Option<(Instant, String)>,
    /// Wann und warum Originale gekürzter Clips nicht in den Papierkorb kamen (alle der letzten
    /// Stunde: Schlagen zwei fehl, muss der Dialog beim Beenden beide nennen).
    recycle_failures: Vec<(Instant, String)>,
    refresh_hz: Option<u32>,
    side_status_h: f32,
    test_input: Option<TestInput>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, engine: Arc<Engine>, hotkeys: Hotkeys) -> Self {
        let ctx = cc.egui_ctx.clone();
        theme::install_fonts(&ctx);
        theme::apply(&ctx);
        let notify_ctx = ctx.clone();
        engine.set_notifier(Box::new(move || notify_ctx.request_repaint()));
        let lib_ctx = ctx.clone();
        let library = Library::new(config::thumbs_dir(), move || lib_ctx.request_repaint());
        let draft = engine.settings();
        library.rescan(&draft.output_dir);
        let logo_img = images::decode_png(images::LOGO_PNG)
            .map(|i| egui::ColorImage::from_rgba_unmultiplied([i.width as usize, i.height as usize], &i.pixels))
            .unwrap_or_else(|| egui::ColorImage::filled([1, 1], Color32::TRANSPARENT));
        let logo = ctx.load_texture("logo", logo_img, texture_options());
        // Nur im Testmodus: mit einer bestimmten Seite starten (für Bildschirmfotos).
        let page = match config::dev_home().and(std::env::var("RUSTCLIP_PAGE").ok()).as_deref() {
            Some("clips") => Page::Clips,
            Some("settings") => Page::Settings,
            _ => Page::Home,
        };
        App {
            seen_saved: engine.status().saved_counter,
            engine,
            hotkeys,
            library,
            scanned_dir: draft.output_dir.clone(),
            draft,
            dirty_since: None,
            page,
            next_page: None,
            filter: Filter::All,
            logo,
            thumbs: Thumbs::default(),
            items: Vec::new(),
            items_total: 0,
            items_version: 0,
            capture: None,
            hotkey_note: None,
            held_numbers: [None; 3],
            confirm_delete: None,
            editor: None,
            confirm_discard: None,
            exit: ExitState::Running,
            exit_stop_sent: false,
            exit_asked_at: Instant::now(),
            local_msg: None,
            local_error: None,
            error_seen: None,
            sound_job: None,
            recycles: Vec::new(),
            trim_failure: None,
            recycle_failures: Vec::new(),
            refresh_hz: winutil::primary_refresh_rate(),
            side_status_h: 170.0,
            test_input: TestInput::from_env(),
        }
    }

    fn binding(&self, action: Action) -> Option<Binding> {
        let text = match action {
            Action::Clip => &self.draft.clip_hotkey,
            Action::Record => &self.draft.record_hotkey,
        };
        Binding::parse(text).ok().flatten()
    }

    fn key_label(&self, action: Action) -> Option<String> {
        self.binding(action).map(|b| b.short_display())
    }

    fn note(&mut self, ok: bool, text: impl Into<String>) {
        let (text, now) = (text.into(), Instant::now());
        if !ok {
            self.local_error = Some((now, text.clone()));
        }
        self.local_msg = Some((ok, text, now));
    }

    /// Der noch nicht übernommene Wert eines Zahlenfelds (siehe [`held_value`]).
    fn held(&mut self, field: NumField, setting: u32) -> Option<u32> {
        held_value(&mut self.held_numbers[field as usize], setting)
    }

    /// Siehe [`settle_number`]: der Wert, der jetzt übernommen werden soll.
    fn settle(&mut self, field: NumField, resp: &egui::Response, setting: u32, value: u32) -> Option<u32> {
        let editing = resp.dragged() || resp.has_focus();
        let held = &mut self.held_numbers[field as usize];
        settle_number(held, setting, value, editing, resp.changed(), resp.enabled())
    }

    // ---------- Hintergrund-Abgleich ----------

    fn sync_library(&mut self, st: &Status) {
        if st.saved_counter != self.seen_saved || self.draft.output_dir != self.scanned_dir {
            self.seen_saved = st.saved_counter;
            self.scanned_dir = self.draft.output_dir.clone();
            self.library.rescan(&self.scanned_dir);
        }
        if self.library.version() != self.items_version {
            let (version, items) = self.library.snapshot();
            self.items_version = version;
            self.items = items;
            self.items_total = self.library.total();
            let keep: HashSet<PathBuf> = self.items.iter().filter_map(|i| i.thumb.clone()).collect();
            self.thumbs.retain(&keep);
        }
    }

    /// Geänderte Einstellungen sofort an die Aufnahme geben. Gespeichert werden sie kurz danach
    /// (`save_settings_when_due`).
    fn apply_draft(&mut self, ctx: &egui::Context) {
        let mut clean = self.draft.clone();
        clean.sanitize();
        if clean != self.draft {
            self.draft = clean;
        }
        if self.draft != self.engine.settings() {
            self.engine.apply_settings(self.draft.clone());
            self.dirty_since = Some(Instant::now());
            ctx.request_repaint_after(SAVE_DELAY);
        }
    }

    /// Speichert geänderte Einstellungen, sobald sie eine Weile gleich geblieben sind. Läuft in
    /// `logic`, also auch bei minimiertem Fenster.
    fn save_settings_when_due(&mut self, ctx: &egui::Context) {
        let Some(since) = self.dirty_since else { return };
        let left = SAVE_DELAY.saturating_sub(since.elapsed());
        if left.is_zero() {
            self.save_settings();
        } else {
            ctx.request_repaint_after(left);
        }
    }

    fn save_settings(&mut self) {
        if let Err(e) = config::save(&self.draft) {
            crate::log::log(&format!("Einstellungen nicht gespeichert: {e}"));
        }
        self.dirty_since = None;
    }

    // ---------- Hotkeys festlegen ----------

    fn start_capture(&mut self, action: Action) {
        self.hotkeys.set_suspended(true);
        self.capture = Some((action, Capture::start()));
        self.hotkey_note = None;
    }

    fn cancel_capture(&mut self) {
        if self.capture.take().is_some() {
            self.hotkeys.set_suspended(false);
        }
    }

    /// Läuft in `logic`, also auch bei minimiertem Fenster.
    fn poll_capture(&mut self, ctx: &egui::Context) {
        let Some((action, capture)) = self.capture.as_mut() else { return };
        let action = *action;
        // Fenster minimiert oder verlassen (z. B. ins Spiel gewechselt): Festlegen abbrechen, sonst
        // würde die nächste Taste im Spiel zum neuen Hotkey, und bis dahin gingen keine Hotkeys.
        let away = ctx.input(|i| i.viewport().minimized == Some(true) || i.viewport().focused == Some(false));
        let result = if away { CaptureResult::Cancelled } else { capture.poll() };
        match result {
            CaptureResult::Waiting => ctx.request_repaint_after(Duration::from_millis(15)),
            CaptureResult::Cancelled => self.cancel_capture(),
            CaptureResult::Captured(b) => {
                self.capture = None;
                self.set_hotkey(action, Some(b));
                self.hotkeys.set_suspended(false);
            }
        }
    }

    fn set_hotkey(&mut self, action: Action, binding: Option<Binding>) {
        let other = match action {
            Action::Clip => Action::Record,
            Action::Record => Action::Clip,
        };
        if let (Some(b), Some(o)) = (binding, self.binding(other)) {
            if b == o {
                self.hotkey_note =
                    Some((false, format!("{} ist schon für „{}“ belegt.", b.display(), action_title(other))));
                return;
            }
        }
        let text = binding.map(|b| b.config_text()).unwrap_or_default();
        match action {
            Action::Clip => self.draft.clip_hotkey = text,
            Action::Record => self.draft.record_hotkey = text,
        }
        self.hotkeys.set(action, binding);
        self.hotkey_note = Some(match binding {
            Some(b) => (true, format!("{} gilt jetzt für „{}“.", b.display(), action_title(action))),
            None => (true, format!("„{}“ hat jetzt keinen Hotkey mehr.", action_title(action))),
        });
    }

    // ---------- Fenster schließen ----------

    /// Läuft in `logic`: auch bei minimiertem Fenster, wo eframe kein `ui` aufruft. Sonst ginge
    /// z. B. „Fenster schließen“ in der Taskleiste ohne Rückfrage durch.
    fn handle_close(&mut self, ctx: &egui::Context) {
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        // Vor dem Abfragen festhalten: Ein Fehler, der genau dazwischen passiert, zählt dann mit.
        let now = Instant::now();
        // Erst nach der Aufnahme fragen, dann nach dem Speichern: Beim Stoppen zählt die Engine das
        // Speichern hoch, bevor die Aufnahme als beendet gilt. So rutscht nichts dazwischen durch.
        let recording = self.engine.is_recording();
        // Auch ein gekürzter Clip, der gerade gespeichert wird (oder dessen Original gerade in den
        // Papierkorb wandert): abwarten wie beim Speichern einer Aufnahme.
        let saving = self.engine.is_saving() || self.trimming();
        // Sicherheitsnetz: Startete eine Aufnahme genau in dem Moment, in dem das Beenden begann,
        // würde sie niemand mehr stoppen (Hotkeys aus, der Dialog verdeckt den Knopf), und das
        // Fenster wartete ewig. Dann einmal „stoppen und speichern“ schicken. Läuft schon ein Stopp
        // (auch „Verwerfen“), kommt dieser danach an und bewirkt nichts mehr.
        match self.exit {
            ExitState::Running => self.exit_stop_sent = false,
            ExitState::Saving { .. } if recording && !self.exit_stop_sent => {
                self.exit_stop_sent = true;
                self.engine.stop_recording(true);
            }
            _ => {}
        }
        // Auch ein gekürzter Clip, der beim Warten aufs Beenden nicht gespeichert werden konnte
        // (oder dessen Original liegen blieb), hält das Schließen auf: Sonst ginge das Fenster zu,
        // als wäre alles erledigt. Ging mehreres schief, steht alles da.
        let (trim_failure, recycle_failures) = (self.trim_failure.clone(), self.recycle_failures.clone());
        let (next, steps) = exit_step(&self.exit, close_requested, recording, saving, now, |since| {
            joined([
                exit_failure(&self.engine.status(), since),
                trim_exit_failure(trim_failure.as_ref(), since),
                recycle_exit_failure(&recycle_failures, since),
            ])
        });
        if steps.cancel {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        if let Some(next) = next {
            if let ExitState::Saving { since } = next {
                self.begin_exit_save(since);
            } else {
                if next == ExitState::Asking {
                    self.exit_asked_at = now;
                }
                self.exit = next;
            }
        }
        if steps.show {
            bring_to_front(ctx);
        }
        if steps.close {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if steps.poll {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }

    /// Ab jetzt wird nur noch fertig gespeichert und dann beendet: Ein laufendes Festlegen endet,
    /// die Hotkeys bleiben aus, und die Aufnahme startet keine neue normale Aufnahme mehr (sonst
    /// würde sich RustClip nie schließen).
    fn begin_exit_save(&mut self, since: Instant) {
        self.capture = None;
        self.hotkeys.set_suspended(true);
        self.engine.set_exit_pending();
        self.exit = ExitState::Saving { since };
    }

    fn exit_dialog(&mut self, ctx: &egui::Context) {
        if matches!(self.exit, ExitState::Running | ExitState::Closing) {
            return;
        }
        egui::Modal::new(egui::Id::unique("exit-confirm")).frame(theme::dialog_frame()).show(ctx, |ui| {
            ui.set_width(460.0);
            match self.exit.clone() {
                ExitState::Saving { .. } => {
                    let engine_busy = self.engine.is_recording() || self.engine.is_saving();
                    let trim = self.editor.as_ref().and_then(Editor::save_progress);
                    if let (false, Some((text, done, _))) = (engine_busy, &trim) {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Speichere den gekürzten Clip … RustClip schließt sich danach von selbst.");
                        });
                        ui.add_space(6.0);
                        ui.label(RichText::new(text).color(TEXT));
                        theme::progress(ui, *done, ACCENT);
                        ui.add_space(4.0);
                        ui.label(muted("Bildgenaues Kürzen kann bei langen Ausschnitten eine Weile dauern."));
                    } else if !engine_busy && !self.recycles.is_empty() {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Der gekürzte Clip ist gespeichert, das Original kommt noch in den Papierkorb …");
                        });
                        ui.add(
                            egui::Label::new(muted("Fragt Windows nach, ob es endgültig gelöscht werden soll: Bitte dort antworten."))
                                .wrap(),
                        );
                    } else {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Speichere die Aufnahme … RustClip schließt sich danach von selbst.");
                        });
                        ui.label(muted("Bei langen Aufnahmen kann das ein paar Minuten dauern."));
                    }
                    // Hält nur das Kürzen (oder der Papierkorb) das Beenden auf, lässt es sich
                    // zurücknehmen: Sonst blieben die Hotkeys womöglich lange aus.
                    let trim_only = !engine_busy && self.trimming();
                    if trim.is_some() || trim_only {
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if trim.is_some() {
                                let label = if engine_busy { "Kürzen abbrechen" } else { "Kürzen abbrechen und beenden" };
                                if ui.button(label).clicked()
                                    && let Some(editor) = &self.editor
                                {
                                    editor.cancel_save();
                                }
                            }
                            if trim_only && ui.button("Nicht beenden").clicked() {
                                self.exit = ExitState::Running;
                                // Erst die Engine freigeben, dann die Hotkeys (wie bei „Abbrechen“ unten).
                                self.engine.clear_exit_pending();
                                self.hotkeys.set_suspended(false);
                            }
                        });
                    }
                }
                ExitState::Failed(text) => {
                    ui.label(RichText::new(failed_title(&text)).font(bold(19.0)).color(Color32::WHITE));
                    ui.add(egui::Label::new(muted(text)).wrap());
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if theme::color_button(ui, "Trotzdem beenden", ACCENT).clicked() {
                            self.exit = ExitState::Closing;
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        if ui.button("Abbrechen").clicked() {
                            self.exit = ExitState::Running;
                            // Erst die Engine freigeben, dann die Hotkeys: Sonst würde ein Tastendruck
                            // genau dazwischen noch als „RustClip wird beendet“ verworfen.
                            self.engine.clear_exit_pending();
                            self.hotkeys.set_suspended(false);
                        }
                    });
                }
                _ => {
                    ui.label(RichText::new("Eine Aufnahme läuft noch").font(bold(19.0)).color(Color32::WHITE));
                    ui.label(muted("Soll sie vor dem Beenden gespeichert werden?"));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if theme::color_button(ui, "Speichern und beenden", ACCENT).clicked() {
                            self.begin_exit_save(self.exit_asked_at);
                            self.engine.stop_recording(true);
                        }
                        if ui.button("Verwerfen und beenden").clicked() {
                            self.begin_exit_save(self.exit_asked_at);
                            self.engine.stop_recording(false);
                        }
                        if ui.button("Abbrechen").clicked() {
                            self.exit = ExitState::Running;
                        }
                    });
                }
            }
        });
    }

    // ---------- Seitenleiste ----------

    fn sidebar(&mut self, ui: &mut egui::Ui, st: &Status) {
        ui.horizontal(|ui| {
            ui.add(egui::Image::new(&self.logo).fit_to_exact_size(vec2(48.0, 48.0)));
            ui.vertical(|ui| {
                ui.add_space(1.0);
                ui.label(RichText::new("RustClip").font(bold(23.0)).color(Color32::WHITE));
                ui.label(RichText::new("Clips ohne Ruckeln").size(12.5).color(MUTED));
            });
        });
        ui.add_space(22.0);
        ui.spacing_mut().item_spacing.y = 4.0;
        // Alle Videos im Ordner, auch die, die wegen der Obergrenze nicht in der Liste stehen.
        let total = self.items_total.max(self.items.len());
        let count = (total > 0).then(|| total.to_string());
        let entries = [
            (Page::Home, "🏠", "Start", None),
            (Page::Clips, "🎬", "Clips", count.as_deref()),
            (Page::Settings, "⚙", "Einstellungen", None),
        ];
        for (page, icon, label, badge) in entries {
            let clicked = theme::nav_item(ui, self.page == page, icon, label, badge).clicked();
            // „Clips“ im Editor: zurück zur Galerie (nicht mitten im Speichern).
            if clicked && self.page == page && page == Page::Clips && self.editor.as_ref().is_some_and(|e| !e.busy()) {
                self.editor = None;
            }
            if clicked && self.page != page {
                if page == Page::Clips {
                    self.library.rescan(&self.draft.output_dir);
                }
                self.cancel_capture();
                // Erst am Ende des Bilds wechseln: Die alte Seite wird so noch einmal gezeichnet, und
                // ein Zahlenfeld, in das gerade getippt wurde, übernimmt dabei seinen Wert. Sonst
                // ginge der beim Seitenwechsel verloren.
                self.next_page = Some(page);
            }
        }
        // Status-Kasten unten in der Seitenleiste (Höhe vom letzten Bild).
        let space = ui.available_height() - self.side_status_h;
        if space > 0.0 {
            ui.add_space(space);
        }
        let h = self.sidebar_status(ui, st);
        if (h - self.side_status_h).abs() > 0.5 {
            self.side_status_h = h;
            ui.ctx().request_repaint();
        }
    }

    fn sidebar_status(&mut self, ui: &mut egui::Ui, st: &Status) -> f32 {
        let (color, title, detail) = self.state_summary(st);
        let clip_key = self.key_label(Action::Clip).unwrap_or_else(|| "–".into());
        let rec_key = self.key_label(Action::Record).unwrap_or_else(|| "–".into());
        let paused = self.engine.is_paused();
        // Pausieren würde eine laufende normale Aufnahme beenden (und Fortsetzen sie nicht
        // weiterführen). Deshalb erst die Aufnahme stoppen lassen.
        let can_toggle = paused || st.recording_since.is_none();
        let mut toggle_pause = false;
        let resp = egui::Frame::new()
            .fill(CARD)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::same(14))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.horizontal(|ui| {
                    theme::status_dot(ui, color);
                    ui.label(RichText::new(title).font(bold(14.5)).color(Color32::WHITE));
                });
                ui.add(egui::Label::new(RichText::new(detail).size(12.5).color(MUTED)).wrap());
                ui.add_space(2.0);
                for (key, what) in [(&clip_key, "Clip speichern"), (&rec_key, "Aufnahme")] {
                    ui.horizontal(|ui| {
                        theme::key_chip(ui, key, false);
                        ui.label(RichText::new(what).size(13.0).color(MUTED));
                    });
                }
                ui.add_space(2.0);
                let label = if paused { "▶  Fortsetzen" } else { "⏸  Pausieren" };
                let size = [ui.available_width(), 32.0];
                let button = ui.add_enabled_ui(can_toggle, |ui| ui.add_sized(size, egui::Button::new(label))).inner;
                if button.on_disabled_hover_text("Erst die Aufnahme stoppen").clicked() {
                    toggle_pause = true;
                }
            });
        if toggle_pause {
            self.engine.set_paused(!paused);
        }
        resp.response.rect.height()
    }

    fn state_summary(&self, st: &Status) -> (Color32, String, String) {
        let clip = self.draft.clip_seconds;
        match &st.state {
            RecState::Initializing => (MUTED, "Startet …".into(), "Suche FFmpeg und teste die Grafikkarte".into()),
            RecState::Starting => (YELLOW, "Startet …".into(), "Die Aufnahme wird gestartet".into()),
            RecState::Restarting(why) => (YELLOW, "Startet neu …".into(), why.clone()),
            RecState::Paused => (MUTED, "Pausiert".into(), "Es wird nichts aufgenommen".into()),
            RecState::Error(_) => (RED, "Fehler".into(), "Details auf der Startseite".into()),
            RecState::Recording => match st.recording_since {
                Some(since) => (
                    ACCENT,
                    format!("Aufnahme · {}", format_duration(since.elapsed().as_secs_f64())),
                    "Clips gehen nebenbei weiter".into(),
                ),
                None if st.buffered_secs >= clip => {
                    (GREEN, "Bereit".into(), format!("Die letzten {} sind gesichert", format_duration(clip as f64)))
                }
                None => (
                    GREEN,
                    "Bereit".into(),
                    format!(
                        "Puffer {} von {}",
                        format_duration(st.buffered_secs as f64),
                        format_duration(clip as f64)
                    ),
                ),
            },
        }
    }

    // ---------- Startseite ----------

    fn home_page(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, st: &Status) {
        page_title(
            ui,
            "Start",
            "RustClip nimmt im Hintergrund auf. Drück deinen Hotkey, und die letzten Sekunden landen als Clip in deinem Ordner.",
        );
        self.hero(ui, st);
        ui.add_space(26.0);

        let mut open_gallery = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Letzte Clips").font(bold(20.0)).color(Color32::WHITE));
            if !self.items.is_empty() {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.link(RichText::new("Alle anzeigen →").size(14.0)).clicked() {
                        open_gallery = true;
                    }
                });
            }
        });
        if open_gallery {
            self.library.rescan(&self.draft.output_dir);
            self.page = Page::Clips;
        }
        ui.add_space(4.0);
        if self.items.is_empty() {
            let key = self.key_label(Action::Clip).unwrap_or_else(|| "deinen Hotkey".into());
            empty_state(ui, &format!("Noch keine Clips. Drück {key} im Spiel, dann erscheint der Clip hier."));
        } else {
            let cols = grid_columns(ui.available_width());
            let recent: Vec<&Item> = self.items.iter().take(cols).collect();
            if let Some(a) = card_grid(ui, ctx, &mut self.thumbs, &recent) {
                self.run_card_action(a, ctx);
            }
        }
        ui.add_space(20.0);
        ui.label(RichText::new("Schnell-Einstellungen").font(bold(20.0)).color(Color32::WHITE));
        ui.add_space(4.0);
        self.quick_settings(ui, st);
    }

    fn hero(&mut self, ui: &mut egui::Ui, st: &Status) {
        theme::card().inner_margin(Margin::same(26)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let right_w = 300.0;
            let gap = 30.0;
            let left_w = (ui.available_width() - right_w - gap).max(240.0);
            ui.horizontal_top(|ui| {
                ui.allocate_ui_with_layout(vec2(left_w, 0.0), Layout::top_down(Align::Min), |ui| {
                    ui.set_width(left_w);
                    self.hero_status(ui, st);
                });
                ui.add_space(gap - ui.spacing().item_spacing.x * 2.0);
                ui.allocate_ui_with_layout(vec2(right_w, 0.0), Layout::top_down(Align::Min), |ui| {
                    ui.set_width(right_w);
                    self.hero_buttons(ui, st);
                });
            });
        });
    }

    fn hero_status(&mut self, ui: &mut egui::Ui, st: &Status) {
        ui.spacing_mut().item_spacing.y = 8.0;
        let clip = self.draft.clip_seconds;
        let clip_key = self.key_label(Action::Clip);
        let plan = engine::plan_video(&self.draft);
        let (color, caps, title, detail): (Color32, &str, String, String) = match &st.state {
            RecState::Initializing => (
                MUTED,
                "STARTET",
                "RustClip startet …".into(),
                "Suche FFmpeg und teste, welche Grafikkarte die Videos kodieren kann.".into(),
            ),
            RecState::Starting => (YELLOW, "STARTET", "Aufnahme startet …".into(), "Gleich geht's los.".into()),
            RecState::Restarting(why) => (YELLOW, "STARTET NEU", "Aufnahme startet neu …".into(), why.clone()),
            RecState::Paused => (
                MUTED,
                "PAUSIERT",
                "Aufnahme pausiert".into(),
                "Es wird nichts aufgenommen, RustClip braucht gerade keine Leistung.".into(),
            ),
            RecState::Error(e) => (RED, "FEHLER", "Die Aufnahme läuft nicht".into(), e.clone()),
            RecState::Recording => match st.recording_since {
                Some(since) => (
                    ACCENT,
                    "AUFNAHME LÄUFT",
                    format_duration(since.elapsed().as_secs_f64()),
                    "Wird beim Stoppen als „Aufnahme_…mp4“ gespeichert. Clips kannst du nebenbei trotzdem speichern."
                        .into(),
                ),
                None if st.buffered_secs >= clip => (
                    GREEN,
                    "BEREIT",
                    format!("Die letzten {} sind gesichert", long_duration(clip)),
                    match &clip_key {
                        Some(k) => format!("Drück {k}, um sie als Clip zu speichern."),
                        None => "Leg in den Einstellungen einen Hotkey fest oder klick auf „Clip speichern“.".into(),
                    },
                ),
                None => (
                    GREEN,
                    "BEREIT",
                    format!(
                        "Puffer füllt sich: {} von {}",
                        format_duration(st.buffered_secs as f64),
                        format_duration(clip as f64)
                    ),
                    "Du kannst schon jetzt clippen, der Clip ist dann eben kürzer.".into(),
                ),
            },
        };
        ui.horizontal(|ui| {
            theme::status_dot(ui, color);
            ui.label(RichText::new(caps).font(bold(13.0)).color(color));
        });
        ui.add(egui::Label::new(RichText::new(title).font(bold(30.0)).color(Color32::WHITE)).wrap());
        if st.state == RecState::Recording && st.recording_since.is_none() {
            theme::progress(ui, st.buffered_secs as f32 / clip.max(1) as f32, GREEN);
        }
        ui.add(egui::Label::new(muted(detail)).wrap());
        if let Some(note) = &st.audio_note {
            ui.add(egui::Label::new(RichText::new(format!("⚠  {note}")).color(YELLOW)).wrap());
        }
        ui.add_space(4.0);
        let kbps = if st.video_kbps > 0 { st.video_kbps } else { plan.kbps };
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
            if let Some(enc) = st.encoder {
                theme::info_chip(ui, enc.label());
            }
            theme::info_chip(ui, &format!("{}p", plan.height));
            theme::info_chip(ui, &format!("{} FPS", self.draft.fps));
            theme::info_chip(ui, &fmt_mbit(kbps));
            theme::info_chip(
                ui,
                match (self.draft.record_audio, self.draft.audio_source) {
                    (false, _) => "Ton aus",
                    (true, AudioSource::All) => "Ton an",
                    (true, AudioSource::Game) => "Nur Spielton",
                },
            );
        });
    }

    fn hero_buttons(&mut self, ui: &mut egui::Ui, st: &Status) {
        ui.spacing_mut().item_spacing.y = 12.0;
        let ready = st.state == RecState::Recording;
        let clip_key = self.key_label(Action::Clip);
        let rec_key = self.key_label(Action::Record);
        let sub = format!("die letzten {}", format_duration(self.draft.clip_seconds as f64));
        if theme::action_button(ui, ready, Glyph::Clip, "Clip speichern", &sub, clip_key.as_deref(), ACCENT).clicked() {
            self.engine.request_clip();
        }
        if let Some(since) = st.recording_since {
            let stop_fill = Color32::from_rgb(150, 30, 42);
            if theme::action_button(ui, true, Glyph::Stop, "Aufnahme stoppen", "und speichern", rec_key.as_deref(), stop_fill)
                .clicked()
            {
                self.confirm_discard = None;
                self.engine.stop_recording(true);
            }
            ui.horizontal(|ui| {
                // Nur für diese Aufnahme: Endete sie anders (Hotkey, Pause, Neustart), fragt die
                // nächste wieder von vorn.
                if self.confirm_discard == Some(since) {
                    ui.label(RichText::new("Wirklich verwerfen?").color(MUTED));
                    if ui.button(RichText::new("Ja, verwerfen").color(RED)).clicked() {
                        self.confirm_discard = None;
                        self.engine.stop_recording(false);
                    }
                    if ui.button("Nein").clicked() {
                        self.confirm_discard = None;
                    }
                } else if ui.button(RichText::new("✕  Aufnahme verwerfen").color(MUTED)).clicked() {
                    self.confirm_discard = Some(since);
                }
            });
        } else {
            self.confirm_discard = None;
            let fill = Color32::from_rgb(46, 53, 71);
            if theme::action_button(ui, ready, Glyph::Record, "Aufnahme starten", "läuft, bis du stoppst", rec_key.as_deref(), fill)
                .clicked()
            {
                self.engine.toggle_recording();
            }
        }
        if st.saving {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(muted("Speichere …"));
            });
        }
    }

    fn quick_settings(&mut self, ui: &mut egui::Ui, st: &Status) {
        let locked = st.recording_since.is_some();
        ui.columns(3, |cols| {
            quick_tile(&mut cols[0], "⏱  Clip-Länge", true, |ui| {
                for secs in [30, 60, 120, 300] {
                    if theme::pill(ui, self.draft.clip_seconds == secs, &preset_label(secs)).clicked() {
                        self.draft.clip_seconds = secs;
                    }
                }
            });
            quick_tile(&mut cols[1], "🎞  Bildrate", !locked, |ui| {
                for fps in [60, 120, 144, 240] {
                    if theme::pill(ui, self.draft.fps == fps, &format!("{fps}")).clicked() {
                        self.draft.fps = fps;
                    }
                }
            });
            quick_tile(&mut cols[2], "✨  Qualität", !locked, |ui| {
                for q in [Quality::Medium, Quality::High, Quality::Ultra] {
                    if theme::pill(ui, self.draft.quality == q, q.label()).clicked() {
                        self.draft.quality = q;
                    }
                }
            });
        });
    }

    // ---------- Clip-Galerie ----------

    fn clips_page(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, st: &Status) {
        if let Some(editor) = self.editor.as_mut() {
            if let Some(outcome) = editor.ui(ui, trim_encoder(st)) {
                self.editor_outcome(outcome, ctx);
            }
            return;
        }
        let clips = self.items.iter().filter(|i| i.kind == Kind::Clip).count();
        let recordings = self.items.len() - clips;
        // Die Liste hält nur die neuesten Videos. Stehen nicht alle drin, sagt die Seite das.
        let capped = (self.items_total > self.items.len()).then_some(self.items.len());
        let mut rescan = false;
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new("Clips").font(bold(30.0)).color(Color32::WHITE));
                ui.label(muted(gallery_count_label(self.items.len(), self.items_total, &self.draft.output_dir)));
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("↻  Aktualisieren").clicked() {
                    rescan = true;
                }
                if ui.button("📂  Ordner öffnen").clicked() {
                    let _ = std::fs::create_dir_all(&self.draft.output_dir);
                    open_path(&self.draft.output_dir);
                }
            });
        });
        if rescan {
            self.library.rescan(&self.draft.output_dir);
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let tabs = [
                (Filter::All, format!("Alle  {}", self.items.len())),
                (Filter::Clips, format!("Clips  {clips}")),
                (Filter::Recordings, format!("Aufnahmen  {recordings}")),
            ];
            for (f, label) in tabs {
                if theme::pill(ui, self.filter == f, &label).clicked() {
                    self.filter = f;
                }
            }
        });
        ui.add_space(14.0);
        let filter = self.filter;
        let shown: Vec<&Item> = self
            .items
            .iter()
            .filter(|i| match filter {
                Filter::All => true,
                Filter::Clips => i.kind == Kind::Clip,
                Filter::Recordings => i.kind == Kind::Recording,
            })
            .collect();
        if shown.is_empty() {
            empty_state(ui, &gallery_empty_text(filter, capped));
            return;
        }
        if let Some(a) = card_grid(ui, ctx, &mut self.thumbs, &shown) {
            self.run_card_action(a, ctx);
        }
    }

    fn run_card_action(&mut self, action: CardAction, ctx: &egui::Context) {
        match action {
            CardAction::Play(p) => open_path(&p),
            CardAction::Reveal(p) => reveal(&p),
            CardAction::Delete(p) => self.confirm_delete = Some(p),
            CardAction::Trim(item) => {
                if self.page != Page::Clips {
                    self.next_page = Some(Page::Clips);
                }
                // Ein laufendes Speichern nicht wegwerfen: Der Editor bleibt, wie er ist.
                if self.editor.as_ref().is_some_and(Editor::busy) {
                    self.note(false, "Erst das laufende Speichern abwarten oder abbrechen.");
                    return;
                }
                self.editor = Some(Editor::open(&item, self.engine.ffmpeg_path(), ctx));
            }
        }
    }

    /// Wird gerade ein gekürzter Clip gespeichert oder sein Original in den Papierkorb verschoben?
    fn trimming(&self) -> bool {
        self.editor.as_ref().is_some_and(Editor::busy) || !self.recycles.is_empty()
    }

    /// Ergebnisse des Editors abholen, auch wenn gerade eine andere Seite offen ist.
    fn poll_editor(&mut self, ctx: &egui::Context) {
        if let Some(outcome) = self.editor.as_mut().and_then(|e| e.poll()) {
            self.editor_outcome(outcome, ctx);
        }
    }

    /// Gekürzt gespeichert: Editor schließen, Bescheid geben und auf Wunsch das Original in den
    /// Papierkorb verschieben. Ging es schief, bleibt der Editor offen (mit dem Grund).
    fn editor_outcome(&mut self, outcome: Outcome, ctx: &egui::Context) {
        let (new, original, remove_original) = match outcome {
            Outcome::Close => {
                self.editor = None;
                return;
            }
            Outcome::Failed(e) => {
                // Für den Dialog, falls RustClip gerade aufs Beenden wartet.
                self.trim_failure = Some((Instant::now(), e.clone()));
                // Im Editor steht es schon. Ist er gerade nicht zu sehen: als Meldung.
                if self.page != Page::Clips {
                    self.note(false, format!("Kürzen ging nicht: {e}"));
                }
                return;
            }
            Outcome::Saved { new, original, remove_original } => (new, original, remove_original),
        };
        // Das Schließen wartet, bis kein FFmpeg das Original mehr geöffnet hat (Filmstreifen,
        // Vorschaubilder): Sonst ließe es sich nicht in den Papierkorb verschieben.
        self.editor = None;
        let name = new.file_name().unwrap_or_default().to_string_lossy().to_string();
        crate::log::log(&format!("Gekürzt gespeichert: {name}"));
        self.library.rescan(&self.draft.output_dir);
        if !remove_original {
            self.note(true, format!("Gekürzt gespeichert als „{name}“."));
            return;
        }
        // Wandert es schon (nach einem früheren Kürzen, Windows fragt vielleicht noch): nicht doppelt.
        if self.recycles.iter().any(|r| r.original == original) {
            self.note(true, format!("Gekürzt gespeichert als „{name}“."));
            return;
        }
        // Im Hintergrund: Fragt Windows nach (passt nicht in den Papierkorb), hinge sonst bis zur
        // Antwort das Fenster. Die Frage gehört trotzdem zum RustClip-Fenster (hier ermittelt, im
        // Fenster-Thread): Sie bleibt vor ihm und kommt mit ihm nach vorn.
        let (tx, rx) = std::sync::mpsc::channel();
        let (path, c, owner) = (original.clone(), ctx.clone(), winutil::main_window());
        let spawned = std::thread::Builder::new().name("trim-recycle".into()).spawn(move || {
            let _ = tx.send(winutil::move_to_recycle_bin(&path, owner));
            c.request_repaint();
        });
        match spawned {
            Ok(_) => self.recycles.push(Recycle { name, original, rx }),
            Err(e) => self.note(false, format!("Gekürzt gespeichert als „{name}“. Das Original blieb: {e}")),
        }
    }

    /// Ergebnisse des Verschiebens in den Papierkorb abholen.
    fn poll_recycle(&mut self) {
        let mut i = 0;
        while i < self.recycles.len() {
            let result = match self.recycles[i].rx.try_recv() {
                Ok(result) => result,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    i += 1;
                    continue;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Err("unbekannter Fehler".to_string()),
            };
            let Recycle { name, original, .. } = self.recycles.remove(i);
            let old = original.file_name().unwrap_or_default().to_string_lossy().to_string();
            match result {
                Ok(()) => {
                    crate::log::log(&format!("Original gelöscht (Papierkorb): {old}"));
                    self.library.forget(&original);
                    self.library.rescan(&self.draft.output_dir);
                    self.note(true, format!("Gekürzt gespeichert als „{name}“, das Original ist gelöscht."));
                }
                Err(e) => {
                    crate::log::log(&format!("Original blieb ({old}): {e}"));
                    // Für den Dialog, falls RustClip gerade aufs Beenden wartet: Die Meldung käme
                    // dann nicht mehr zu sehen. Lehnte der Nutzer ab, war es seine Wahl.
                    if !winutil::recycle_cancelled(&e) {
                        self.recycle_failures.retain(|(at, _)| at.elapsed() < Duration::from_secs(3600));
                        self.recycle_failures.push((Instant::now(), e.clone()));
                    }
                    self.note(false, format!("Gekürzt gespeichert als „{name}“. Das Original blieb: {e}"));
                }
            }
        }
    }

    fn delete_dialog(&mut self, ctx: &egui::Context) {
        let Some(path) = self.confirm_delete.clone() else { return };
        let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::unique("delete-confirm")).frame(theme::dialog_frame()).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.label(RichText::new("In den Papierkorb verschieben?").font(bold(19.0)).color(Color32::WHITE));
            ui.label(RichText::new(&name).font(FontId::monospace(13.0)).color(TEXT));
            ui.add(
                egui::Label::new(muted(
                    "Die Datei kommt in den Papierkorb. Passt sie dort nicht hinein, fragt Windows vorher, \
                     ob sie endgültig gelöscht werden soll.",
                ))
                .wrap(),
            );
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if theme::color_button(ui, "🗑  In den Papierkorb", ACCENT).clicked() {
                    match winutil::move_to_recycle_bin(&path, winutil::main_window()) {
                        Ok(()) => {
                            self.library.forget(&path);
                            self.library.rescan(&self.draft.output_dir);
                            // Nicht „im Papierkorb“: Nach Rückfrage kann Windows sie auch endgültig gelöscht haben.
                            self.note(true, format!("„{name}“ gelöscht."));
                        }
                        Err(e) => self.note(false, e),
                    }
                    close = true;
                }
                if ui.button("Abbrechen").clicked() {
                    close = true;
                }
            });
        });
        if close || modal.should_close() {
            self.confirm_delete = None;
        }
    }

    // ---------- Einstellungen ----------

    fn settings_page(&mut self, ui: &mut egui::Ui, st: &Status) {
        page_title(ui, "Einstellungen", "Alles wird sofort übernommen und gespeichert.");
        let locked = st.recording_since.is_some();
        ui.set_max_width(900.0);
        self.settings_hotkeys(ui);
        ui.add_space(14.0);
        self.settings_clip_length(ui);
        ui.add_space(14.0);
        self.settings_video(ui, st, locked);
        ui.add_space(14.0);
        self.settings_audio(ui, locked);
        ui.add_space(14.0);
        self.settings_output(ui);
    }

    fn settings_hotkeys(&mut self, ui: &mut egui::Ui) {
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            theme::section_title(ui, "⌨  Hotkeys");
            ui.add(
                egui::Label::new(muted(
                    "Jede Taste geht, auch zusammen mit Strg, Alt oder Umschalt, und jede Maustaste außer links und \
                     rechts: Mausrad-Klick und die Seitentasten (Maus 4 / Maus 5). Die Hotkeys gehen überall, auch im Spiel.",
                ))
                .wrap(),
            );
            ui.add_space(6.0);
            for action in [Action::Clip, Action::Record] {
                self.hotkey_row(ui, action);
                ui.add_space(4.0);
            }
            if let Some((ok, msg)) = &self.hotkey_note {
                ui.label(RichText::new(msg).color(if *ok { GREEN } else { RED }));
            }
        });
    }

    fn hotkey_row(&mut self, ui: &mut egui::Ui, action: Action) {
        let capturing = self.capture.as_ref().is_some_and(|(a, _)| *a == action);
        let binding = self.binding(action);
        let mut start = false;
        let mut cancel = false;
        let mut remove = false;
        ui.horizontal(|ui| {
            ui.allocate_ui_with_layout(vec2(300.0, 0.0), Layout::top_down(Align::Min), |ui| {
                ui.set_width(300.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(RichText::new(action_title(action)).font(bold(15.0)).color(Color32::WHITE));
                ui.label(RichText::new(action_hint(action)).size(13.0).color(MUTED));
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if capturing {
                    cancel = ui.button("Abbrechen").clicked();
                } else {
                    if binding.is_some() {
                        remove = ui.button("Entfernen").clicked();
                    }
                    start = ui.button("Ändern").clicked();
                }
                let text = if capturing {
                    "Drück jetzt eine Taste oder Maustaste …  (Esc = Abbrechen)".to_string()
                } else {
                    binding.map(|b| b.display()).unwrap_or_else(|| "kein Hotkey".into())
                };
                theme::key_chip(ui, &text, capturing);
            });
        });
        if cancel {
            self.cancel_capture();
        }
        if remove {
            self.set_hotkey(action, None);
        }
        if start {
            self.start_capture(action);
        }
        if let (Some(b), false) = (binding, capturing) {
            if b.is_typing_key() {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "⚠  „{}“ ist eine normale Schreib-Taste und löst auch beim Chatten und Tippen aus. \
                             Besser: eine F-Taste, eine Maus-Seitentaste oder Strg/Alt + Taste.",
                            b.display()
                        ))
                        .size(13.0)
                        .color(YELLOW),
                    )
                    .wrap(),
                );
            } else if b.is_mouse() {
                ui.label(
                    RichText::new("🖱  Die Maustaste behält zusätzlich ihre normale Funktion (z. B. „Zurück“ im Browser).")
                        .size(13.0)
                        .color(MUTED),
                );
            }
        }
    }

    fn settings_clip_length(&mut self, ui: &mut egui::Ui) {
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            theme::section_title(ui, "⏱  Clip-Länge");
            ui.label(muted("So viel Zeit vor dem Tastendruck landet im Clip."));
            // Ein Klick auf einen der Knöpfe gilt, auch wenn im Feld darunter noch ein getippter Wert
            // offen ist (der übernimmt sich beim selben Klick, weil das Feld den Fokus verliert).
            let mut preset = false;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                for secs in CLIP_PRESETS {
                    if theme::pill(ui, self.draft.clip_seconds == secs, &preset_label(secs)).clicked() {
                        self.draft.clip_seconds = secs;
                        preset = true;
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label("Eigene Länge:");
                // Erst übernehmen, wenn die Eingabe fertig ist: Schon beim Tippen von „15“ würde
                // sonst kurz 1 Minute gelten, und der Puffer würde darauf gekürzt.
                let secs = self.draft.clip_seconds;
                let mut min = self.held(NumField::ClipMinutes, secs).unwrap_or(secs / 60);
                let mut sec = self.held(NumField::ClipSeconds, secs).unwrap_or(secs % 60);
                let a = ui.add(egui::DragValue::new(&mut min).range(0..=60).suffix(" min").update_while_editing(false));
                let b = ui.add(egui::DragValue::new(&mut sec).range(0..=59).suffix(" s").update_while_editing(false));
                let min = self.settle(NumField::ClipMinutes, &a, secs, min);
                let sec = self.settle(NumField::ClipSeconds, &b, secs, sec);
                if !preset && (min.is_some() || sec.is_some()) {
                    let min = min.unwrap_or(secs / 60);
                    let sec = sec.unwrap_or(secs % 60);
                    self.draft.clip_seconds = (min * 60 + sec).clamp(MIN_CLIP_SECS, MAX_CLIP_SECS);
                }
                ui.label(muted("(5 Sekunden bis 60 Minuten)"));
            });
            let plan = engine::plan_video(&self.draft);
            let mb = (plan.kbps as f64 + 160.0) * self.draft.clip_seconds as f64 / 8.0 / 1000.0;
            ui.add(
                egui::Label::new(muted(format!(
                    "Längere Clips kosten keine Leistung, nur Platz: Der Puffer belegt bei diesen Einstellungen etwa {} \
                     auf der Festplatte (im Temp-Ordner, nicht im Arbeitsspeicher).",
                    fmt_mb(mb)
                )))
                .wrap(),
            );
        });
    }

    fn settings_video(&mut self, ui: &mut egui::Ui, st: &Status, locked: bool) {
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            theme::section_title(ui, "🎞  Video");
            if locked {
                ui.label(
                    RichText::new("🔒  Während einer Aufnahme gesperrt, weil eine Änderung die Aufnahme neu starten würde.")
                        .color(YELLOW),
                );
            }
            ui.add_enabled_ui(!locked, |ui| {
                ui.label(RichText::new("Bildrate").font(bold(15.0)).color(Color32::WHITE));
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                    // Wie bei der Clip-Länge: Ein Klick auf einen Knopf gilt vor einem offenen Wert im Feld.
                    let mut preset = false;
                    for fps in FPS_PRESETS {
                        if theme::pill(ui, self.draft.fps == fps, &format!("{fps} FPS")).clicked() {
                            self.draft.fps = fps;
                            preset = true;
                        }
                    }
                    ui.add_space(10.0);
                    ui.label("Eigene:");
                    // Erst übernehmen, wenn die Eingabe fertig ist: Jeder Zwischenwert würde FFmpeg neu starten.
                    let setting = self.draft.fps;
                    let mut fps = self.held(NumField::Fps, setting).unwrap_or(setting);
                    let field = egui::DragValue::new(&mut fps).range(MIN_FPS..=MAX_FPS).suffix(" FPS");
                    let r = ui.add(field.update_while_editing(false));
                    if let Some(fps) = self.settle(NumField::Fps, &r, setting, fps).filter(|_| !preset) {
                        self.draft.fps = fps;
                    }
                });
                if let Some(hz) = self.refresh_hz {
                    let text = if self.draft.fps > hz + 1 {
                        format!("Dein Bildschirm zeigt nur {hz} Bilder pro Sekunde. Mehr FPS bringen nichts, nur größere Dateien.")
                    } else {
                        format!(
                            "Dein Bildschirm läuft mit {hz} Hz. Mehr FPS = flüssigere Clips und größere Dateien; \
                             die Arbeit macht die Grafikkarte."
                        )
                    };
                    ui.add(egui::Label::new(muted(text)).wrap());
                }
                ui.add_space(6.0);
                ui.label(RichText::new("Qualität").font(bold(15.0)).color(Color32::WHITE));
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                    for q in Quality::ALL {
                        if theme::pill(ui, self.draft.quality == q, q.label()).clicked() {
                            self.draft.quality = q;
                        }
                    }
                });
                let plan = engine::plan_video(&self.draft);
                let mb_min = (plan.kbps as f64 + 160.0) * 60.0 / 8.0 / 1000.0;
                ui.label(muted(format!(
                    "≈ {} bei {}p und {} FPS, also etwa {} pro Minute Video.",
                    fmt_mbit(plan.kbps),
                    plan.height,
                    self.draft.fps,
                    fmt_mb(mb_min)
                )));
                ui.add_space(6.0);
                let available = &st.available;
                egui::Grid::new("video-grid").num_columns(2).spacing([16.0, 10.0]).show(ui, |ui| {
                    ui.label("Auflösung");
                    egui::ComboBox::from_id_salt("resolution")
                        .selected_text(self.draft.resolution.label())
                        .width(360.0)
                        .show_ui(ui, |ui| {
                            for r in Resolution::ALL {
                                ui.selectable_value(&mut self.draft.resolution, r, r.label());
                            }
                        });
                    ui.end_row();
                    ui.label("Encoder");
                    egui::ComboBox::from_id_salt("encoder")
                        .selected_text(self.draft.encoder.label())
                        .width(360.0)
                        .show_ui(ui, |ui| {
                            for c in EncoderChoice::ALL {
                                let usable = match Encoder::from_choice(c) {
                                    None => true,
                                    Some(e) => available.contains(&e),
                                };
                                let text = if usable {
                                    c.label().to_string()
                                } else {
                                    format!("{} (nicht verfügbar)", c.label())
                                };
                                ui.add_enabled_ui(usable, |ui| {
                                    ui.selectable_value(&mut self.draft.encoder, c, text);
                                });
                            }
                        });
                    ui.end_row();
                });
            });
        });
    }

    fn settings_audio(&mut self, ui: &mut egui::Ui, locked: bool) {
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            theme::section_title(ui, "🔊  Ton und Signale");
            ui.add_enabled_ui(!locked, |ui| {
                ui.checkbox(&mut self.draft.record_audio, "PC-Sound mit aufnehmen");
                ui.add_enabled_ui(self.draft.record_audio, |ui| {
                    ui.indent("audio-source", |ui| {
                        for s in AudioSource::ALL {
                            ui.radio_value(&mut self.draft.audio_source, s, s.label());
                        }
                        let hint = match self.draft.audio_source {
                            AudioSource::All => "Spiel, Discord, Musik und alles andere, was aus deinen Lautsprechern kommt.",
                            AudioSource::Game => {
                                "Nur das Programm, das vorn ist. Ein Spiel im Vollbild bleibt es, auch wenn du \
                                 kurz mit Alt+Tab zu Discord oder in den Browser wechselst. Spielst du im Fenster, \
                                 zählt immer das Programm, das gerade vorn ist."
                            }
                        };
                        ui.label(theme::muted(hint));
                    });
                });
            });
            ui.checkbox(&mut self.draft.beep, "Töne beim Speichern, beim Start einer Aufnahme und bei Fehlern");
            ui.add_enabled_ui(self.draft.beep, |ui| {
                egui::Grid::new("sound-grid").num_columns(2).spacing([16.0, 10.0]).show(ui, |ui| {
                    ui.label("Clip-Sound");
                    ui.horizontal(|ui| {
                        egui::ComboBox::from_id_salt("clip-sound")
                            .selected_text(self.draft.clip_sound.label())
                            .width(220.0)
                            .show_ui(ui, |ui| {
                                for c in ClipSound::ALL {
                                    ui.selectable_value(&mut self.draft.clip_sound, c, c.label());
                                }
                            });
                        // Den eigenen Sound nicht, solange ein neuer umgewandelt wird: Der ersetzt
                        // gleich die Datei.
                        let replacing = self.sound_job.is_some() && sound::effective(&self.draft) == ClipSound::Custom;
                        let listen = ui.add_enabled(!replacing, egui::Button::new("🔊  Anhören"));
                        // Der Hinweis nur, wenn das der Grund ist: Ausgegraut ist der Knopf auch, wenn
                        // die Töne aus sind (dann bleibt er es auch nach dem Umwandeln).
                        let listen = if replacing && self.draft.beep {
                            listen.on_disabled_hover_text("Der neue Sound wird gerade umgewandelt …")
                        } else {
                            listen
                        };
                        if listen.clicked() {
                            sound::play_choice(Cue::Saved, sound::effective(&self.draft));
                        }
                    });
                    ui.end_row();
                    // Auch, solange ein neuer Sound umgewandelt wird (sonst verschwände die Anzeige,
                    // wenn man währenddessen einen anderen Ton wählt).
                    if self.draft.clip_sound == ClipSound::Custom || self.sound_job.is_some() {
                        ui.label("Datei");
                        ui.horizontal(|ui| {
                            // Knopf zuerst: Ein langer Dateiname soll ihn nicht aus dem Bild schieben.
                            if let Some((converting, _)) = &self.sound_job
                                && self.draft.clip_sound != ClipSound::Custom
                            {
                                // Nur noch zu sehen, weil gerade umgewandelt wird: ohne die Hinweise
                                // zum RustClip-Sound, die gelten nur bei „Eigener Sound“.
                                ui.spinner();
                                let text = format!("wird umgewandelt: {converting}");
                                ui.add(egui::Label::new(RichText::new(text).color(TEXT)).truncate());
                                return;
                            }
                            if self.sound_job.is_some() {
                                ui.spinner();
                                ui.label("wird umgewandelt …");
                            } else if ui.button("Datei wählen …").clicked() {
                                self.pick_custom_sound(&ui.ctx().clone());
                            }
                            let name = if self.draft.custom_sound_name.is_empty() {
                                "noch keine gewählt (bis dahin kommt der RustClip-Sound)".to_string()
                            } else if !config::custom_sound_path().is_file() {
                                format!("Datei fehlt, bis zur neuen Wahl kommt der RustClip-Sound: {}", self.draft.custom_sound_name)
                            } else {
                                self.draft.custom_sound_name.clone()
                            };
                            ui.add(egui::Label::new(RichText::new(name).color(TEXT)).truncate());
                        });
                        ui.end_row();
                    }
                });
            });
            ui.label(muted(format!(
                "Eigener Sound: MP3, WAV, OGG, M4A … (die ersten {} Sekunden). Der Ton kommt, sobald \
                 der Clip gespeichert ist.",
                sound::MAX_CUSTOM_SECS
            )));
        });
    }

    /// Eigenen Clip-Sound auswählen. Die Datei wird gleich in eine kurze WAV-Kopie umgewandelt:
    /// Die spielt später sofort, auch wenn das Original verschoben oder gelöscht wird. Das
    /// Umwandeln läuft im Hintergrund: Bei einer Datei aus dem Netz oder aus OneDrive kann es
    /// dauern, das Fenster soll so lange nicht einfrieren.
    fn pick_custom_sound(&mut self, ctx: &egui::Context) {
        let Some(file) = rfd::FileDialog::new()
            .set_title("Eigenen Clip-Sound wählen")
            .add_filter("Sounddateien", &["mp3", "wav", "ogg", "opus", "m4a", "aac", "flac", "wma"])
            .add_filter("Alle Dateien", &["*"])
            .pick_file()
        else {
            return;
        };
        let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let Some(ff) = self.engine.ffmpeg_path() else {
            let e = "FFmpeg fehlt, ohne FFmpeg lässt sich der Sound nicht umwandeln.";
            self.note(false, format!("Sound nicht übernommen: {e}"));
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new().name("clip-sound".into()).spawn(move || {
            // Erst in eine neue Datei: Die alte ersetzt poll_sound_job, wenn alles geklappt hat.
            let _ = tx.send(crate::ffmpeg::convert_sound(&ff, &file, &new_sound_path(), sound::MAX_CUSTOM_SECS));
            ctx.request_repaint();
        });
        match spawned {
            Ok(_) => self.sound_job = Some((name, rx)),
            Err(e) => self.note(false, format!("Sound nicht übernommen: {e}")),
        }
    }

    /// Ergebnis des Umwandelns eines eigenen Clip-Sounds abholen und die neue Kopie an die Stelle
    /// der alten setzen. Läuft in `logic`, auch bei minimiertem Fenster: Die Einstellung wird
    /// darum gleich übernommen (sonst erst beim nächsten Zeichnen, und beim Beenden ginge sie
    /// verloren).
    fn poll_sound_job(&mut self, ctx: &egui::Context) {
        let Some((name, rx)) = &self.sound_job else { return };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err("Umwandeln abgebrochen.".to_string()),
        };
        let name = name.clone();
        self.sound_job = None;
        match result.and_then(|()| install_custom_sound()) {
            Ok(()) => {
                crate::log::log(&format!("Eigener Clip-Sound: {name}"));
                self.draft.custom_sound_name = name.clone();
                self.apply_draft(ctx);
                // Zur Probe gleich anspielen, wenn er gewählt ist und Töne an sind.
                if self.draft.beep && self.draft.clip_sound == ClipSound::Custom {
                    sound::play_choice(Cue::Saved, ClipSound::Custom);
                }
                let text = if self.draft.clip_sound == ClipSound::Custom {
                    format!("Clip-Sound: {name}")
                } else {
                    format!("Eigener Sound übernommen: {name} (gilt, sobald „Eigener Sound“ gewählt ist)")
                };
                self.note(true, text);
            }
            Err(e) => {
                crate::log::log(&format!("Eigener Clip-Sound nicht übernommen ({name}): {e}"));
                self.note(false, format!("Sound nicht übernommen: {e}"));
            }
        }
    }

    fn settings_output(&mut self, ui: &mut egui::Ui) {
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            theme::section_title(ui, "📁  Speicherort");
            ui.add(
                egui::Label::new(RichText::new(self.draft.output_dir.display().to_string()).font(FontId::monospace(14.0)))
                    .wrap(),
            );
            ui.horizontal(|ui| {
                if ui.button("Ändern …").clicked() {
                    if let Some(dir) = rfd::FileDialog::new().set_directory(&self.draft.output_dir).pick_folder() {
                        self.draft.output_dir = dir;
                    }
                }
                if ui.button("Downloads").clicked() {
                    self.draft.output_dir = config::default_output_dir();
                }
                if ui.button("📂  Ordner öffnen").clicked() {
                    let _ = std::fs::create_dir_all(&self.draft.output_dir);
                    open_path(&self.draft.output_dir);
                }
            });
            ui.label(muted("Clips heißen „Clip_Datum_Uhrzeit.mp4“, normale Aufnahmen „Aufnahme_Datum_Uhrzeit.mp4“."));
        });
    }

    // ---------- Meldungen ----------

    fn toast(&mut self, ctx: &egui::Context, st: &Status) {
        let engine_msg = match (&st.message, st.message_at) {
            (Some((ok, text)), Some(at)) => Some((*ok, text.clone(), at)),
            _ => None,
        };
        let newest = match (engine_msg, self.local_msg.clone()) {
            (Some(a), Some(b)) => Some(if b.2 > a.2 { b } else { a }),
            (a, b) => a.or(b),
        };
        // Der neueste Fehler, von der Engine oder von hier. Diese Funktion läuft nur, wenn das
        // Fenster gezeichnet wird; ob es vorn ist, weiß egui.
        let error = match (st.last_error.clone(), self.local_error.clone()) {
            (Some(a), Some(b)) => Some(if b.0 > a.0 { b } else { a }),
            (a, b) => a.or(b),
        };
        let (now, focused) = (Instant::now(), ctx.input(|i| i.focused));
        let error = error.map(|(at, text)| (at, text, error_since(&mut self.error_seen, at, focused, now)));
        let (items, wake) = toast_items(newest, error, now);
        if let Some(wake) = wake {
            ctx.request_repaint_after(wake);
        }
        if items.is_empty() {
            return;
        }
        egui::Area::new(egui::Id::unique("toast"))
            .anchor(Align2::RIGHT_BOTTOM, vec2(-24.0, -24.0))
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 10.0;
                for (ok, text) in items {
                    let accent = if ok { GREEN } else { RED };
                    egui::Frame::new()
                        .fill(Color32::from_rgb(28, 33, 44))
                        .stroke(Stroke::new(1.0, accent))
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(Margin::symmetric(16, 12))
                        .shadow(egui::Shadow { offset: [0, 6], blur: 18, spread: 0, color: Color32::from_black_alpha(120) })
                        .show(ui, |ui| {
                            ui.set_max_width(460.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(if ok { "✔" } else { "⚠" }).size(18.0).color(accent));
                                ui.add(egui::Label::new(RichText::new(text).color(Color32::WHITE)).wrap());
                            });
                        });
                }
            });
    }
}

impl eframe::App for App {
    /// Läuft vor jedem `ui` und auch, wenn das Fenster minimiert ist (dann ruft eframe `ui` gar
    /// nicht auf): Festlegen eines Hotkeys abbrechen, Schließen abfangen, Einstellungen speichern.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_capture(ctx);
        self.poll_sound_job(ctx);
        self.poll_editor(ctx);
        self.poll_recycle();
        self.handle_close(ctx);
        self.save_settings_when_due(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let st = self.engine.status();
        self.thumbs.begin_frame();
        self.sync_library(&st);

        egui::Panel::left("nav")
            .resizable(false)
            .show_separator_line(false)
            .exact_size(240.0)
            .frame(egui::Frame::new().fill(theme::SIDEBAR).inner_margin(Margin::symmetric(16, 20)))
            .show(ui, |ui| self.sidebar(ui, &st));

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::BG).inner_margin(Margin { left: 34, right: 34, top: 28, bottom: 8 }))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt(("page", self.page as u8, self.editor.is_some()))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        match self.page {
                            Page::Home => self.home_page(ui, &ctx, &st),
                            Page::Clips => self.clips_page(ui, &ctx, &st),
                            Page::Settings => self.settings_page(ui, &st),
                        }
                        ui.add_space(24.0);
                    });
            });
        if let Some(page) = self.next_page.take() {
            self.held_numbers = [None; 3];
            self.page = page;
            ctx.request_repaint();
        }

        self.toast(&ctx, &st);
        self.delete_dialog(&ctx);
        self.exit_dialog(&ctx);
        self.apply_draft(&ctx);
        // Während einer normalen Aufnahme läuft die Zeitanzeige: einmal pro Sekunde neu zeichnen.
        if st.recording_since.is_some() {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if let Some(t) = self.test_input.as_mut() {
            t.inject(raw_input);
            if t.click_file.is_some() {
                // Test-Klicks kommen über eine Datei: regelmäßig nachsehen.
                ctx.request_repaint_after(Duration::from_millis(250));
            }
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Nur Änderungen speichern, die noch ausstehen. Sonst würde eine von Hand bearbeitete
        // config.toml (z. B. `monitor`) beim Beenden mit dem Stand vom Programmstart überschrieben.
        // Fehlt die Datei noch, wird sie angelegt: Die Anleitung schickt einen zum Bearbeiten dorthin.
        if self.dirty_since.is_some() || !config::config_path().exists() {
            self.save_settings();
        }
        self.engine.shutdown();
    }
}

// ---------- Bausteine ----------

/// Hierhin schreibt das Umwandeln eines eigenen Clip-Sounds, bevor die Kopie die alte ersetzt.
fn new_sound_path() -> PathBuf {
    config::custom_sound_path().with_extension("neu.wav")
}

/// Setzt die frisch umgewandelte Kopie an die Stelle der alten. Die alte könnte gerade spielen:
/// erst anhalten, dann ersetzen (ein paar Versuche, falls Windows sie noch kurz offen hält).
fn install_custom_sound() -> Result<(), String> {
    let (new, target) = (new_sound_path(), config::custom_sound_path());
    sound::stop();
    let mut result = std::fs::rename(&new, &target);
    for _ in 0..5 {
        if result.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
        result = std::fs::rename(&new, &target);
    }
    result.map_err(|e| {
        let _ = std::fs::remove_file(&new);
        format!("Die Datei ließ sich nicht ersetzen ({e}).")
    })
}

fn action_title(a: Action) -> &'static str {
    match a {
        Action::Clip => "Clip speichern",
        Action::Record => "Aufnahme starten / stoppen",
    }
}

fn action_hint(a: Action) -> &'static str {
    match a {
        Action::Clip => "Speichert die letzten Sekunden als Clip",
        Action::Record => "Normale Aufnahme, so lange du willst",
    }
}

/// Holt das Fenster nach vorn, auch aus der Taskleiste: Ein Dialog soll zu sehen sein.
fn bring_to_front(ctx: &egui::Context) {
    if ctx.input(|i| i.viewport().minimized == Some(true)) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    }
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
}

fn videos(n: usize) -> String {
    if n == 1 { "1 Video".into() } else { format!("{n} Videos") }
}

/// Unter der Überschrift der Galerie, z. B. „Die neuesten 300 von 450 Videos in D:\Clips“.
fn gallery_count_label(listed: usize, total: usize, dir: &Path) -> String {
    if total > listed {
        format!("Die neuesten {listed} von {} in {}", videos(total), dir.display())
    } else {
        format!("{} in {}", videos(listed), dir.display())
    }
}

/// Text für eine leere Galerie. `capped`: Die Liste hält nur die neuesten so vielen Videos.
fn gallery_empty_text(filter: Filter, capped: Option<usize>) -> String {
    match (filter, capped) {
        (Filter::Clips, Some(n)) => {
            format!("Keine Clips unter den neuesten {}. Ältere findest du mit „Ordner öffnen“.", videos(n))
        }
        (Filter::Recordings, Some(n)) => {
            format!("Keine Aufnahmen unter den neuesten {}. Ältere findest du mit „Ordner öffnen“.", videos(n))
        }
        (Filter::Recordings, None) => {
            "Noch keine normalen Aufnahmen. Starte eine auf der Startseite oder mit deinem Aufnahme-Hotkey.".into()
        }
        _ => "Noch keine Clips in diesem Ordner.".into(),
    }
}

fn page_title(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    ui.label(RichText::new(title).font(bold(30.0)).color(Color32::WHITE));
    ui.add(egui::Label::new(muted(subtitle)).wrap());
    ui.add_space(12.0);
}

fn empty_state(ui: &mut egui::Ui, text: &str) {
    egui::Frame::new()
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(28))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("🎬").size(34.0).color(MUTED));
                ui.label(muted(text));
            });
        });
}

fn quick_tile(ui: &mut egui::Ui, title: &str, enabled: bool, add: impl FnOnce(&mut egui::Ui)) {
    theme::card().inner_margin(Margin::same(18)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(title).font(bold(16.0)).color(Color32::WHITE));
        ui.add_enabled_ui(enabled, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                add(ui);
            });
        });
    });
}

fn grid_columns(width: f32) -> usize {
    (((width + CARD_GAP) / (CARD_MIN_W + CARD_GAP)).floor() as usize).clamp(1, 8)
}

fn card_grid(ui: &mut egui::Ui, ctx: &egui::Context, thumbs: &mut Thumbs, items: &[&Item]) -> Option<CardAction> {
    let avail = ui.available_width();
    let cols = grid_columns(avail);
    let w = ((avail - CARD_GAP * (cols as f32 - 1.0)) / cols as f32).floor();
    let mut action = None;
    for row in items.chunks(cols) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = CARD_GAP;
            for item in row {
                if let Some(a) = clip_card(ui, ctx, thumbs, item, w) {
                    action = Some(a);
                }
            }
        });
        ui.add_space(CARD_GAP - ui.spacing().item_spacing.y);
    }
    action
}

fn clip_card(ui: &mut egui::Ui, ctx: &egui::Context, thumbs: &mut Thumbs, item: &Item, width: f32) -> Option<CardAction> {
    let thumb_h = (width * 9.0 / 16.0).round();
    let info_h = 64.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(width, thumb_h + info_h), Sense::click());
    if !ui.is_rect_visible(rect) {
        return None;
    }
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let hovered = resp.contains_pointer();
    let painter = ui.painter().clone();
    let border = if hovered { theme::mix(BORDER, ACCENT, 0.55) } else { BORDER };
    painter.rect(rect, 12, if hovered { CARD_HOVER } else { CARD }, Stroke::new(1.0, border), StrokeKind::Inside);

    // Vorschaubild (füllt die Fläche, Ränder werden bei Bedarf abgeschnitten)
    let thumb_rect = Rect::from_min_size(rect.min, vec2(width, thumb_h)).shrink(1.0);
    let top = CornerRadius { nw: 11, ne: 11, sw: 0, se: 0 };
    match item.thumb.as_deref().and_then(|p| thumbs.get(ctx, p)) {
        Some(tex) => {
            let uv = cover_uv(tex.resolution_vec2(), thumb_rect.size());
            painter.add(egui::epaint::RectShape::filled(thumb_rect, top, Color32::WHITE).with_texture(tex.id(), uv));
        }
        None => {
            painter.rect_filled(thumb_rect, top, Color32::from_rgb(15, 18, 25));
            let icon = if item.probed { "🎬" } else { "…" };
            painter.text(thumb_rect.center(), Align2::CENTER_CENTER, icon, FontId::proportional(28.0), MUTED);
        }
    }
    let mut action = None;
    if hovered {
        painter.rect_filled(thumb_rect, top, Color32::from_black_alpha(70));
        painter.circle_filled(thumb_rect.center(), 26.0, Color32::from_white_alpha(235));
        theme::paint_play(&painter, thumb_rect.center() + vec2(2.0, 0.0), 18.0, Color32::from_rgb(20, 22, 28));
        let corner = thumb_rect.right_top() + vec2(-10.0, 10.0);
        if trim_chip(ui, &painter, corner, ui.make_persistent_id(("cut", &item.path))).clicked() {
            action = Some(CardAction::Trim(item.clone()));
        }
    }
    let (badge, bg, fg) = match item.kind {
        Kind::Clip => ("CLIP", ACCENT, Color32::WHITE),
        Kind::Recording => ("AUFNAHME", GOLD, Color32::from_rgb(38, 26, 0)),
    };
    theme::paint_badge(&painter, thumb_rect.left_top() + vec2(10.0, 10.0), Align2::LEFT_TOP, badge, bg, fg);
    if let Some(d) = item.duration {
        theme::paint_badge(
            &painter,
            thumb_rect.right_bottom() - vec2(10.0, 10.0),
            Align2::RIGHT_BOTTOM,
            &format_duration(d),
            Color32::from_black_alpha(190),
            Color32::WHITE,
        );
    }

    // Text unter dem Bild
    let info_top = thumb_rect.bottom();
    let title = if item.when.is_empty() { short_name(&item.path) } else { item.when.clone() };
    painter.text(pos2(rect.left() + 14.0, info_top + 22.0), Align2::LEFT_CENTER, title, bold(15.0), Color32::WHITE);
    let kind = match item.kind {
        Kind::Clip => "Clip",
        Kind::Recording => "Aufnahme",
    };
    painter.text(
        pos2(rect.left() + 14.0, info_top + 44.0),
        Align2::LEFT_CENTER,
        format!("{kind}{} · {}", if crate::trim::is_trimmed(&item.path) { " · gekürzt" } else { "" }, format_size(item.bytes)),
        FontId::proportional(13.0),
        MUTED,
    );

    let del_rect = Rect::from_center_size(pos2(rect.right() - 26.0, info_top + 32.0), vec2(32.0, 32.0));
    let dir_rect = del_rect.translate(vec2(-38.0, 0.0));
    if icon_button(ui, dir_rect, ui.make_persistent_id(("dir", &item.path)), "📂", "Im Ordner zeigen").clicked() {
        action = Some(CardAction::Reveal(item.path.clone()));
    }
    if icon_button(ui, del_rect, ui.make_persistent_id(("del", &item.path)), "🗑", "In den Papierkorb").clicked() {
        action = Some(CardAction::Delete(item.path.clone()));
    }
    // Beim Doppelklick meldet egui auch den zweiten Klick als Klick: nur einmal abspielen.
    if action.is_none() && resp.clicked() && !resp.double_clicked() {
        action = Some(CardAction::Play(item.path.clone()));
    }
    resp.context_menu(|ui| {
        if ui.button("▶  Abspielen").clicked() {
            action = Some(CardAction::Play(item.path.clone()));
            ui.close();
        }
        if ui.button("✂  Kürzen …").clicked() {
            action = Some(CardAction::Trim(item.clone()));
            ui.close();
        }
        if ui.button("📂  Im Ordner zeigen").clicked() {
            action = Some(CardAction::Reveal(item.path.clone()));
            ui.close();
        }
        ui.separator();
        if ui.button(RichText::new("🗑  In den Papierkorb …").color(RED)).clicked() {
            action = Some(CardAction::Delete(item.path.clone()));
            ui.close();
        }
    });
    action
}

/// Knopf „✂ Kürzen“ oben rechts auf dem Vorschaubild (nur beim Darüberfahren da).
fn trim_chip(ui: &egui::Ui, painter: &egui::Painter, corner: egui::Pos2, id: egui::Id) -> egui::Response {
    let galley = painter.layout_no_wrap("✂  Kürzen".to_owned(), bold(13.0), Color32::WHITE);
    let size = galley.size() + vec2(22.0, 12.0);
    let rect = Rect::from_min_size(corner - vec2(size.x, 0.0), size);
    let resp = ui.interact(rect, id, Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
    painter.rect_filled(rect, 8, if resp.hovered() { ACCENT } else { Color32::from_black_alpha(205) });
    painter.galley(rect.min + vec2(11.0, 6.0), galley, Color32::WHITE);
    resp
}

/// Womit „Bildgenau“ neu berechnet: der Encoder der laufenden Aufnahme, sonst der beste, der
/// funktioniert, sonst x264 (Prozessor, entscheidet der Editor).
fn trim_encoder(st: &Status) -> Option<Encoder> {
    st.encoder.or_else(|| st.available.first().copied())
}

fn icon_button(ui: &egui::Ui, rect: Rect, id: egui::Id, glyph: &str, tip: &str) -> egui::Response {
    let resp = ui.interact(rect, id, Sense::click()).on_hover_cursor(CursorIcon::PointingHand).on_hover_text(tip);
    let hovered = resp.hovered();
    let p = ui.painter();
    p.rect_filled(rect, 8, if hovered { Color32::from_rgb(52, 60, 78) } else { Color32::from_rgb(30, 35, 46) });
    let color = if hovered { Color32::WHITE } else { MUTED };
    p.text(rect.center(), Align2::CENTER_CENTER, glyph, FontId::proportional(15.0), color);
    resp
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

fn preset_label(secs: u32) -> String {
    if secs < 60 {
        format!("{secs} s")
    } else if secs % 60 == 0 {
        format!("{} min", secs / 60)
    } else {
        format!("{}:{:02} min", secs / 60, secs % 60)
    }
}

fn long_duration(secs: u32) -> String {
    match (secs / 60, secs % 60) {
        (0, s) => format!("{s} Sekunden"),
        (1, 0) => "60 Sekunden".into(),
        (m, 0) => format!("{m} Minuten"),
        (m, s) => format!("{m}:{s:02} Minuten"),
    }
}

fn fmt_mb(mb: f64) -> String {
    if mb >= 1000.0 {
        format!("{:.1} GB", mb / 1000.0).replace('.', ",")
    } else {
        format!("{:.0} MB", mb.max(1.0))
    }
}

fn fmt_mbit(kbps: u32) -> String {
    let m = kbps as f64 / 1000.0;
    if (m - m.round()).abs() < 0.05 {
        format!("{:.0} Mbit/s", m)
    } else {
        format!("{:.1} Mbit/s", m).replace('.', ",")
    }
}

fn short_name(path: &Path) -> String {
    let s = path.file_stem().unwrap_or_default().to_string_lossy().to_string();
    if s.chars().count() > 28 { format!("{}…", s.chars().take(27).collect::<String>()) } else { s }
}

/// Öffnet eine Datei (mit dem passenden Programm) oder einen Ordner. Der Pfad steht immer in
/// Anführungszeichen: Explorer trennt seine Argumente auch an Kommas (z. B. „D:\Clips,2026“).
fn open_path(path: &Path) {
    if simulated_clicks("Öffnen", path) {
        return;
    }
    let _ = std::process::Command::new("explorer").raw_arg(format!("\"{}\"", path.display())).spawn();
}

fn reveal(path: &Path) {
    if simulated_clicks("Im Ordner zeigen", path) {
        return;
    }
    let _ = std::process::Command::new("explorer").raw_arg(format!("/select,\"{}\"", path.display())).spawn();
}

/// Automatische Oberflächen-Tests (Testmodus mit RUSTCLIP_TEST_CLICKS) öffnen nie andere Programme:
/// Ein Klick auf einen Clip würde sonst den Videoplayer starten. Stattdessen steht es im Log.
fn simulated_clicks(what: &str, path: &Path) -> bool {
    let test = config::dev_home().is_some() && std::env::var_os("RUSTCLIP_TEST_CLICKS").is_some();
    if test {
        crate::log::log(&format!("Test: {what} übersprungen ({})", path.display()));
    }
    test
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(preset_label(15), "15 s");
        assert_eq!(preset_label(120), "2 min");
        assert_eq!(preset_label(90), "1:30 min");
        assert_eq!(long_duration(120), "2 Minuten");
        assert_eq!(long_duration(45), "45 Sekunden");
        assert_eq!(fmt_mbit(20_000), "20 Mbit/s");
        assert_eq!(fmt_mbit(28_284), "28,3 Mbit/s");
        assert_eq!(fmt_mb(300.0), "300 MB");
        assert_eq!(fmt_mb(10_500.0), "10,5 GB");
    }

    #[test]
    fn cover_crops_the_longer_side() {
        let uv = cover_uv(egui::vec2(400.0, 100.0), egui::vec2(200.0, 100.0));
        assert!((uv.min.x - 0.25).abs() < 1e-4 && (uv.max.x - 0.75).abs() < 1e-4);
        assert_eq!((uv.min.y, uv.max.y), (0.0, 1.0));
    }

    #[test]
    fn grid_never_has_zero_columns() {
        assert_eq!(grid_columns(0.0), 1);
        assert_eq!(grid_columns(1100.0), 4);
    }

    fn steps(cancel: bool, show: bool, close: bool, poll: bool) -> CloseSteps {
        CloseSteps { cancel, show, close, poll }
    }

    /// exit_step ohne Fehler beim Speichern.
    fn step(state: &ExitState, close: bool, recording: bool, saving: bool) -> (Option<ExitState>, CloseSteps) {
        exit_step(state, close, recording, saving, Instant::now(), |_| None)
    }

    #[test]
    fn closing_during_a_recording_asks_first() {
        let (next, s) = step(&ExitState::Running, true, true, false);
        assert_eq!(next, Some(ExitState::Asking));
        assert_eq!(s, steps(true, true, false, false));
        // Auch wenn nebenbei gespeichert wird: Die Aufnahme geht vor.
        assert_eq!(step(&ExitState::Running, true, true, true).0, Some(ExitState::Asking));
        // Ein weiterer Schließen-Wunsch (z. B. aus der Taskleiste) holt den Dialog nach vorn.
        assert_eq!(step(&ExitState::Asking, true, true, false), (None, steps(true, true, false, false)));
        assert_eq!(step(&ExitState::Asking, false, true, false), (None, steps(false, false, false, false)));
    }

    #[test]
    fn closing_while_saving_waits_for_the_save() {
        let now = Instant::now();
        let (next, s) = exit_step(&ExitState::Running, true, false, true, now, |_| None);
        assert_eq!(next, Some(ExitState::Saving { since: now }));
        assert_eq!(s, steps(true, true, false, false));
        let saving = ExitState::Saving { since: now };
        // Solange gespeichert wird (oder noch eine Aufnahme läuft): abfangen und weiter nachsehen.
        assert_eq!(step(&saving, false, false, true), (None, steps(false, false, false, true)));
        assert_eq!(step(&saving, true, true, false), (None, steps(true, true, false, true)));
        // Fertig und gut gegangen: schließen, und ab dann nichts mehr abfangen.
        assert_eq!(step(&saving, false, false, false), (Some(ExitState::Closing), steps(false, false, true, false)));
        assert_eq!(step(&ExitState::Closing, true, false, true), (None, steps(false, false, false, false)));
    }

    #[test]
    fn closing_when_idle_just_closes() {
        assert_eq!(step(&ExitState::Running, true, false, false), (None, steps(false, false, false, false)));
        assert_eq!(step(&ExitState::Running, false, true, true), (None, steps(false, false, false, false)));
    }

    #[test]
    fn a_failed_save_before_exit_is_shown_instead_of_closing() {
        let since = Instant::now();
        let saving = ExitState::Saving { since };
        let fail = |at: Instant| (at == since).then(|| "kaputt".to_string());
        let (next, s) = exit_step(&saving, false, false, false, Instant::now(), fail);
        assert_eq!(next, Some(ExitState::Failed("kaputt".into())));
        assert_eq!(s, steps(false, true, false, false));
        // Kommt im selben Moment ein Schließen-Wunsch, wird er abgefangen.
        let (_, s) = exit_step(&saving, true, false, false, Instant::now(), fail);
        assert_eq!(s, steps(true, true, false, false));
        let failed = ExitState::Failed("kaputt".into());
        assert_eq!(step(&failed, true, false, false), (None, steps(true, true, false, false)));
    }

    #[test]
    fn every_exit_failure_is_shown_also_a_kept_original() {
        let since = Instant::now();
        let at = since + Duration::from_millis(5);
        let trim = (at, "FFmpeg: No space left on device".to_string());
        let recycle = (at, r"Konnte C:\Clips\a.mp4 nicht in den Papierkorb legen (Fehler 0x20).".to_string());
        let recording = Status { save_failure: Some((at, "Aufnahme nicht gespeichert: Platte voll".into())), ..Status::default() };
        // Aufnahme und Kürzen gingen schief: beides steht da.
        let text = joined([exit_failure(&recording, since), trim_exit_failure(Some(&trim), since), None]).unwrap();
        assert_eq!(
            text,
            "Die Aufnahme konnte nicht gespeichert werden: Platte voll.\n\n\
             Der gekürzte Clip konnte nicht gespeichert werden: FFmpeg: No space left on device"
        );
        assert_eq!(failed_title(&text), "Speichern fehlgeschlagen");
        // Nur das Original blieb liegen: eigener Titel, und das Fenster geht nicht einfach zu.
        let saving = ExitState::Saving { since };
        let (next, _) =
            exit_step(&saving, false, false, false, Instant::now(), |s| joined([None, None, recycle_exit_failure(&[recycle.clone()], s)]));
        let Some(ExitState::Failed(text)) = next else { panic!("{next:?}") };
        assert!(text.starts_with("Der gekürzte Clip ist gespeichert, aber das Original blieb: Konnte"), "{text}");
        assert_eq!(failed_title(&text), "Original nicht gelöscht");
        // Was vor dem Beenden schiefging, zählt nicht; ohne Fehler schließt es.
        assert_eq!(recycle_exit_failure(&[(since - Duration::from_millis(5), "alt".into())], since), None);
        // Blieben zwei Originale liegen, stehen beide da (das alte von vor dem Beenden nicht).
        let two = [
            (since - Duration::from_millis(5), "alt".to_string()),
            (at, "a.mp4 gesperrt".to_string()),
            (at, "b.mp4 gesperrt".to_string()),
        ];
        assert_eq!(
            recycle_exit_failure(&two, since).unwrap(),
            format!("{ORIGINAL_KEPT}: a.mp4 gesperrt\n\n{ORIGINAL_KEPT}: b.mp4 gesperrt")
        );
        assert_eq!(joined([None, None, None]), None);
        // Lehnt der Nutzer die Nachfrage von Windows ab, ist das kein Fehler.
        assert!(winutil::recycle_cancelled("Abgebrochen: a.mp4 wurde nicht gelöscht."));
        assert!(!winutil::recycle_cancelled(&recycle.1));
    }

    #[test]
    fn an_error_nobody_saw_is_not_hidden_by_a_later_success() {
        let (t0, s) = (Instant::now(), Duration::from_secs);
        // Kürzen schlug fehl, während gespielt wurde, eine Sekunde später kam „Clip gespeichert“.
        // Erst eine Minute später ist das Fenster wieder vorn.
        let saved = Some((true, "Clip gespeichert: a.mp4".to_string(), t0 + s(1)));
        let failed = "Kürzen ging nicht: kaputt".to_string();
        let mut seen = None;
        assert_eq!(error_since(&mut seen, t0, false, t0 + s(30)), None, "nicht vorn: zählt noch nicht");
        let since = error_since(&mut seen, t0, true, t0 + s(60));
        assert_eq!(since, Some(t0 + s(60)));
        let (items, wake) = toast_items(saved.clone(), Some((t0, failed.clone(), since)), t0 + s(60));
        assert_eq!(items, vec![(false, failed.clone())]);
        assert_eq!(wake, Some(s(8)));
        // Nicht vorn gewesen: Er bleibt stehen, und nichts muss nachsehen.
        let (items, wake) = toast_items(None, Some((t0, failed.clone(), None)), t0 + s(600));
        assert_eq!((items.len(), wake), (1, None));
        // Gleich nach dem Speichern vorn: beide, das Ältere oben.
        let (items, wake) = toast_items(saved.clone(), Some((t0, failed.clone(), Some(t0 + s(2)))), t0 + s(2));
        assert_eq!(items, vec![(false, failed.clone()), (true, "Clip gespeichert: a.mp4".to_string())]);
        assert_eq!(wake, Some(s(3)));
        // Acht Sekunden, nachdem er zu sehen war, ist er weg, und es bleibt dabei.
        assert_eq!(error_since(&mut seen, t0, true, t0 + s(90)), Some(t0 + s(60)));
        let (items, wake) = toast_items(saved, Some((t0, failed, since)), t0 + s(68));
        assert!(items.is_empty() && wake.is_none(), "{items:?} {wake:?}");
        // Ein neuer Fehler beginnt von vorn.
        assert_eq!(error_since(&mut seen, t0 + s(100), false, t0 + s(101)), None);
    }

    #[test]
    fn a_trim_failing_while_waiting_to_exit_is_shown() {
        let since = Instant::now();
        let after = (since + Duration::from_millis(5), "Das Ergebnis ist fehlerhaft und wurde verworfen.".to_string());
        let before = (since - Duration::from_millis(5), "alt".to_string());
        assert_eq!(
            trim_exit_failure(Some(&after), since).as_deref(),
            Some("Der gekürzte Clip konnte nicht gespeichert werden: Das Ergebnis ist fehlerhaft und wurde verworfen.")
        );
        assert_eq!(trim_exit_failure(Some(&before), since), None);
        assert_eq!(trim_exit_failure(None, since), None);
        // Wartete das Fenster nur noch aufs Kürzen und ging es schief: Dialog statt Schließen.
        let saving = ExitState::Saving { since };
        let (next, s) = exit_step(&saving, false, false, false, Instant::now(), |at| trim_exit_failure(Some(&after), at));
        assert!(matches!(next, Some(ExitState::Failed(ref t)) if t.starts_with("Der gekürzte Clip")), "{next:?}");
        assert_eq!(s, steps(false, true, false, false));
    }

    #[test]
    fn only_a_new_error_counts_as_failed_exit_save() {
        let before = Instant::now();
        let since = before + Duration::from_millis(5);
        let after = since + Duration::from_millis(5);
        let status = |at: Instant, text: &str| Status { save_failure: Some((at, text.into())), ..Status::default() };
        let failed = "Aufnahme nicht gespeichert: Auf dem Datenträger ist kein Platz.";
        assert_eq!(
            exit_failure(&status(after, failed), since).as_deref(),
            Some("Die Aufnahme konnte nicht gespeichert werden: Auf dem Datenträger ist kein Platz.")
        );
        assert_eq!(exit_failure(&status(before, failed), since), None); // alter Fehler
        assert_eq!(exit_failure(&Status::default(), since), None);
        // Eine spätere andere Meldung (z. B. ein gespeicherter Clip) verdeckt den Fehler nicht.
        let later = Status {
            message: Some((true, "Clip gespeichert: a.mp4".into())),
            message_at: Some(after + Duration::from_millis(5)),
            ..status(after, failed)
        };
        assert!(exit_failure(&later, since).is_some());
        // Andere Fehler, z. B. ein abgelehnter Start, halten das Beenden nicht auf.
        let other = Status {
            message: Some((false, "Die Aufnahme startet noch.".into())),
            message_at: Some(after),
            ..Status::default()
        };
        assert_eq!(exit_failure(&other, since), None);
    }

    #[test]
    fn exit_failure_texts() {
        let text = exit_failure_text(": Zusammenfügen fehlgeschlagen.");
        assert_eq!(text, "Die Aufnahme konnte nicht gespeichert werden: Zusammenfügen fehlgeschlagen.");
        assert_eq!(exit_failure_text(""), "Die Aufnahme konnte nicht gespeichert werden.");
        // Eine leere Aufnahme hat keine Rohdaten: nichts versprechen, was nicht stimmt.
        let text = exit_failure_text(": Die Aufnahme ist leer.");
        assert_eq!(text, "Die Aufnahme konnte nicht gespeichert werden: Die Aufnahme ist leer.");
        // Schreibt die Engine selbst dazu, dass die Rohdaten bleiben, steht das genau einmal da.
        let text = exit_failure_text(
            ": Kein Platz.\nDie Rohdaten bleiben erhalten, RustClip versucht es beim nächsten Start erneut.",
        );
        assert_eq!(text.matches("Rohdaten").count(), 1, "{text}");
        assert!(text.ends_with("beim nächsten Start erneut."), "{text}");
    }

    #[test]
    fn numbers_apply_only_when_editing_ends() {
        let mut held = None;
        // Ziehen (Einstellung steht auf 60): Zwischenwerte nur anzeigen, beim Loslassen den letzten übernehmen.
        assert_eq!(settle_number(&mut held, 60, 61, true, true, true), None);
        assert_eq!(held_value(&mut held, 60), Some(61));
        assert_eq!(settle_number(&mut held, 60, 75, true, true, true), None);
        assert_eq!(held_value(&mut held, 60), Some(75));
        assert_eq!(settle_number(&mut held, 60, 75, false, false, true), Some(75));
        assert_eq!(held, None);
        // Danach ändert sich nichts mehr von selbst.
        assert_eq!(settle_number(&mut held, 75, 75, false, false, true), None);
        // Getippt (übernommen mit Enter oder beim Verlassen des Felds): sofort übernehmen.
        assert_eq!(settle_number(&mut held, 75, 144, false, true, true), Some(144));
    }

    #[test]
    fn a_button_beats_an_unfinished_number() {
        // Ins Feld geklickt (Einstellung 60), dann einen der Knöpfe daneben gedrückt (120): Der
        // Knopf gilt, der gehaltene alte Wert darf ihn beim Verlassen des Felds nicht zurückdrehen.
        let mut held = None;
        assert_eq!(settle_number(&mut held, 60, 60, true, false, true), None);
        assert_eq!(held_value(&mut held, 120), None);
        assert_eq!(held, None);
        assert_eq!(settle_number(&mut held, 120, 120, false, false, true), None);
    }

    #[test]
    fn a_locked_number_field_applies_nothing() {
        // Während des Bearbeitens beginnt eine Aufnahme und sperrt das Feld: nichts übernehmen.
        let mut held = None;
        assert_eq!(settle_number(&mut held, 60, 90, true, true, true), None);
        assert_eq!(settle_number(&mut held, 60, 90, false, true, false), None);
        assert_eq!(held, None);
    }

    /// Ein Minutenfeld wie bei der Clip-Länge, mit echtem egui (ohne Fenster), daneben ein Knopf.
    struct MinutesField {
        ctx: egui::Context,
        setting: u32,
        held: Option<Held>,
        field: Rect,
        elsewhere: Rect,
    }

    impl MinutesField {
        fn new(setting: u32) -> MinutesField {
            MinutesField { ctx: egui::Context::default(), setting, held: None, field: Rect::NOTHING, elsewhere: Rect::NOTHING }
        }

        /// Ein Bild mit diesen Eingaben.
        fn frame(&mut self, events: Vec<egui::Event>) {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
                events,
                ..Default::default()
            };
            let ctx = self.ctx.clone();
            let output = ctx.run_ui(raw, |ui| {
                self.elsewhere = ui.button("Woanders").rect;
                let secs = self.setting;
                let mut min = held_value(&mut self.held, secs).unwrap_or(secs / 60);
                let r = ui.add(egui::DragValue::new(&mut min).range(0..=60).suffix(" min").update_while_editing(false));
                self.field = r.rect;
                let editing = r.dragged() || r.has_focus();
                if let Some(min) = settle_number(&mut self.held, secs, min, editing, r.changed(), r.enabled()) {
                    self.setting = min * 60;
                }
            });
            output.drop_without_applying_deltas();
        }

        fn click(&mut self, pos: egui::Pos2) {
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            self.frame(vec![egui::Event::PointerMoved(pos), button(true), button(false)]);
        }
    }

    #[test]
    fn a_typed_number_applies_only_when_the_field_is_left() {
        let mut f = MinutesField::new(60);
        f.frame(Vec::new());
        f.click(f.field.center());
        f.frame(Vec::new());
        f.frame(vec![egui::Event::Text("15".into())]);
        f.frame(Vec::new());
        // Beim Tippen gilt noch nichts (sonst hätte nach der „1“ kurz 1 Minute gegolten).
        assert_eq!(f.setting, 60);
        // Ein Klick woanders übernimmt den Wert, solange das Feld in diesem Bild noch gezeichnet
        // wird (darum wechselt die Seitenleiste die Seite erst am Ende des Bilds).
        f.click(f.elsewhere.center());
        assert_eq!(f.setting, 15 * 60);
        f.frame(Vec::new());
        assert_eq!(f.setting, 15 * 60);
    }

    #[test]
    fn visible_thumbnails_are_never_evicted() {
        let entries = |v: &[(u32, u64)]| v.to_vec().into_iter();
        // Zu viele: die am längsten nicht gezeigten raus.
        assert_eq!(thumbs_to_evict(entries(&[(1, 5), (2, 3), (3, 9), (4, 4)]), 2, 9), vec![2, 4]);
        // Alle sind gerade zu sehen (Bild 9): keins raus, der Speicher wächst vorübergehend.
        assert!(thumbs_to_evict(entries(&[(1, 9), (2, 9), (3, 9)]), 2, 9).is_empty());
        // Nur so viele raus wie nötig, und nur alte.
        assert_eq!(thumbs_to_evict(entries(&[(1, 9), (2, 9), (3, 1)]), 1, 9), vec![3]);
        assert!(thumbs_to_evict(entries(&[(1, 1), (2, 2)]), 2, 9).is_empty());
    }

    #[test]
    fn loading_a_thumbnail_keeps_those_shown_in_the_last_frame() {
        // Über 80 Karten zu sehen, dann nach oben gescrollt: Oben wird ein neues Bild geladen,
        // bevor die schon geladenen weiter unten in diesem Bild dran sind. Die dürfen nicht
        // rausfliegen, sonst lädt die Galerie bei jedem Bild neu und zeichnet ohne Ende.
        let ctx = egui::Context::default();
        let tex = |n: usize| {
            ctx.load_texture(format!("t{n}"), egui::ColorImage::filled([1, 1], Color32::BLACK), texture_options())
        };
        let mut thumbs = Thumbs::default();
        thumbs.begin_frame();
        for n in 0..100 {
            thumbs.insert(PathBuf::from(format!("{n}.png")), tex(n));
        }
        thumbs.begin_frame();
        assert_eq!(thumbs.map.len(), 100);
        thumbs.insert(PathBuf::from("neu.png"), tex(100));
        assert_eq!(thumbs.map.len(), 101);
        // Was danach nicht mehr zu sehen war, fliegt beim nächsten Bild raus, bis 80 übrig sind.
        thumbs.begin_frame();
        assert_eq!(thumbs.map.len(), THUMB_CACHE_MAX);
        assert!(thumbs.map.contains_key(Path::new("neu.png")));
    }

    #[test]
    fn gallery_labels_mention_the_cap() {
        let dir = Path::new(r"D:\Clips");
        assert_eq!(gallery_count_label(12, 12, dir), r"12 Videos in D:\Clips");
        assert_eq!(gallery_count_label(1, 1, dir), r"1 Video in D:\Clips");
        assert_eq!(gallery_count_label(300, 450, dir), r"Die neuesten 300 von 450 Videos in D:\Clips");
        assert_eq!(
            gallery_empty_text(Filter::Recordings, Some(300)),
            "Keine Aufnahmen unter den neuesten 300 Videos. Ältere findest du mit „Ordner öffnen“."
        );
        assert!(gallery_empty_text(Filter::Clips, Some(300)).starts_with("Keine Clips unter den neuesten 300 Videos."));
        assert!(gallery_empty_text(Filter::Recordings, None).starts_with("Noch keine normalen Aufnahmen."));
        assert_eq!(gallery_empty_text(Filter::All, None), "Noch keine Clips in diesem Ordner.");
    }
}
