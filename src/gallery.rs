//! Clip-Galerie: findet die gespeicherten Clips und Aufnahmen im Zielordner und erzeugt im
//! Hintergrund kleine Vorschaubilder (mit FFmpeg, niedrige Priorität, mit Zwischenspeicher:
//! jedes Video wird nur einmal angefasst, nach einem Fehlschlag höchstens einmal am Tag).
//!
//! Im Zwischenspeicher liegen je Video `<schlüssel>.png` (das Vorschaubild) und `<schlüssel>.txt`
//! (die Länge in Sekunden, nach einem Fehlschlag `-:<Unix-Zeit>` bzw. `-:<Unix-Zeit>:<Länge>`).
//! Der Schlüssel hängt an Name, Größe und Änderungszeit des Videos. Wird ein Video in RustClip
//! gelöscht, verschwinden seine Dateien gleich mit; sonstige verwaiste Dateien, sobald sie älter
//! als 30 Tage sind.

use crate::ffmpeg;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const THUMB_WIDTH: u32 = 384;
const MAX_ITEMS: usize = 300;
/// Schlug ein Vorschaubild fehl (Video gerade nicht lesbar, FFmpeg startet nicht …), wird es
/// nach dieser Zeit erneut versucht, statt für immer ohne Bild zu bleiben.
const RETRY_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
/// So lange (gezählt ab ihrem Erzeugen) bleiben Vorschaubilder liegen, die zu keinem Video im
/// Zielordner mehr gehören. Wer zu einem kürzlich benutzten anderen Ordner zurückwechselt, findet
/// dessen Bilder aus dieser Zeit also noch vor; ältere werden dann neu erzeugt.
const KEEP_UNUSED: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Clip,
    Recording,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub path: PathBuf,
    pub kind: Kind,
    pub bytes: u64,
    /// z. B. "18.12.2026 · 00:31" (aus dem Dateinamen)
    pub when: String,
    pub duration: Option<f64>,
    pub thumb: Option<PathBuf>,
    /// Vorschau ist fertig (mit oder ohne Bild).
    pub probed: bool,
    key: String,
}

#[derive(Default)]
struct State {
    items: Vec<Item>,
    /// Wie viele RustClip-Videos der Ordner insgesamt hat (`items` hält höchstens MAX_ITEMS davon).
    total: usize,
    version: u64,
}

impl State {
    /// Nimmt das Video aus der Liste und zählt es nicht mehr mit.
    fn forget(&mut self, path: &Path) -> Option<Item> {
        let item = self.items.iter().position(|i| i.path == path).map(|i| self.items.remove(i));
        if item.is_some() {
            self.total = self.total.saturating_sub(1);
        }
        self.version += 1;
        item
    }
}

pub struct Library {
    state: Arc<Mutex<State>>,
    tx: Sender<PathBuf>,
    thumbs_dir: PathBuf,
}

impl Library {
    pub fn new(thumbs_dir: PathBuf, notify: impl Fn() + Send + 'static) -> Library {
        let state = Arc::new(Mutex::new(State::default()));
        let (tx, rx) = mpsc::channel::<PathBuf>();
        let (st, dir) = (state.clone(), thumbs_dir.clone());
        let _ = thread::Builder::new()
            .name("gallery".into())
            .spawn(move || worker(rx, st, dir, notify));
        Library { state, tx, thumbs_dir }
    }

    /// Ordner (neu) einlesen. Mehrere Anfragen kurz hintereinander werden zusammengefasst.
    pub fn rescan(&self, dir: &Path) {
        let _ = self.tx.send(dir.to_path_buf());
    }

    /// (Versionsnummer, Einträge). Die Nummer steigt bei jeder Änderung.
    pub fn snapshot(&self) -> (u64, Vec<Item>) {
        let s = self.state.lock().unwrap();
        (s.version, s.items.clone())
    }

    pub fn version(&self) -> u64 {
        self.state.lock().unwrap().version
    }

    /// Anzahl aller RustClip-Videos im Ordner, auch der, die wegen der Obergrenze nicht in der Liste stehen.
    pub fn total(&self) -> usize {
        let s = self.state.lock().unwrap();
        s.total.max(s.items.len())
    }

    /// Nach dem Löschen sofort aus der Liste nehmen, samt Vorschaubild im Zwischenspeicher.
    pub fn forget(&self, path: &Path) {
        let item = self.state.lock().unwrap().forget(path);
        if let Some(item) = item {
            remove_cached(&self.thumbs_dir, &item.key);
        }
    }
}

fn worker(rx: Receiver<PathBuf>, state: Arc<Mutex<State>>, thumbs_dir: PathBuf, notify: impl Fn()) {
    let _ = fs::create_dir_all(&thumbs_dir);
    let mut next: Option<PathBuf> = None;
    loop {
        let dir = match next.take() {
            Some(d) => d,
            None => match rx.recv() {
                Ok(d) => d,
                Err(_) => return,
            },
        };
        // Nur die neueste Anfrage zählt.
        let mut dir = dir;
        while let Ok(d) = rx.try_recv() {
            dir = d;
        }
        let found = scan(&dir, &thumbs_dir);
        let items = found.as_ref().map(|f| f.items.clone()).unwrap_or_default();
        {
            let mut s = state.lock().unwrap();
            s.items = items.clone();
            s.total = found.as_ref().map_or(0, |f| f.total);
            s.version += 1;
        }
        notify();
        // Nur nach vollständigem Einlesen aufräumen: Ist der Ordner gerade nicht erreichbar
        // (z. B. ein Netzlaufwerk), gehört sonst scheinbar kein Vorschaubild mehr zu einem Video.
        if let Some(found) = &found {
            remove_unused(&thumbs_dir, &found.keys, SystemTime::now());
        }

        // Fehlende Vorschaubilder nacheinander erzeugen (neueste zuerst).
        let Some(ff) = ffmpeg::find_ffmpeg() else { continue };
        for item in items.iter().filter(|i| !i.probed) {
            match rx.try_recv() {
                Ok(d) => {
                    next = Some(d);
                    break;
                }
                Err(TryRecvError::Disconnected) => return,
                Err(TryRecvError::Empty) => {}
            }
            let png = thumbs_dir.join(format!("{}.png", item.key));
            let duration = ffmpeg::make_thumbnail(&ff, &item.path, &png, THUMB_WIDTH);
            let mut thumb = png.is_file().then_some(png);
            if item.path.is_file() {
                let meta = meta_text(thumb.is_some(), duration, unix_secs(SystemTime::now()));
                let _ = fs::write(thumbs_dir.join(format!("{}.txt", item.key)), meta);
            } else if let Some(png) = thumb.take() {
                // Video inzwischen gelöscht oder (Netzlaufwerk) nicht erreichbar: nichts merken,
                // beim nächsten Einlesen wird es, falls wieder da, neu versucht.
                let _ = fs::remove_file(png);
            }
            {
                let mut s = state.lock().unwrap();
                if let Some(it) = s.items.iter_mut().find(|i| i.path == item.path) {
                    it.duration = duration;
                    it.thumb = thumb;
                    it.probed = true;
                }
                s.version += 1;
            }
            notify();
        }
    }
}

/// Ergebnis des Einlesens eines Ordners.
struct Scan {
    /// Die neuesten Videos (neueste zuerst), höchstens MAX_ITEMS.
    items: Vec<Item>,
    /// Anzahl aller RustClip-Videos im Ordner.
    total: usize,
    /// Zwischenspeicher-Schlüssel aller dieser Videos, auch der nicht gelisteten.
    keys: HashSet<String>,
}

/// Alle RustClip-Videos im Ordner, neueste zuerst. `None`, wenn sich der Ordner nicht lesen lässt.
fn scan(dir: &Path, thumbs_dir: &Path) -> Option<Scan> {
    struct Found {
        modified: SystemTime,
        path: PathBuf,
        name: String,
        kind: Kind,
        bytes: u64,
        when: String,
    }
    let entries = fs::read_dir(dir).ok()?;
    let mut found: Vec<Found> = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let lower = name.to_ascii_lowercase();
        if !lower.ends_with(".mp4") || lower.ends_with(".part.mp4") {
            continue;
        }
        let (kind, rest) = if let Some(r) = name.strip_prefix("Clip_") {
            (Kind::Clip, r)
        } else if let Some(r) = name.strip_prefix("Aufnahme_") {
            (Kind::Recording, r)
        } else {
            continue;
        };
        let Ok(meta) = e.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let when = when_from_name(rest);
        let modified = meta.modified().unwrap_or(UNIX_EPOCH);
        found.push(Found { modified, path: e.path(), name, kind, bytes: meta.len(), when });
    }
    found.sort_by(|a, b| b.modified.cmp(&a.modified));
    let total = found.len();
    let now = unix_secs(SystemTime::now());
    let mut keys = HashSet::with_capacity(total);
    let mut items = Vec::with_capacity(total.min(MAX_ITEMS));
    for f in found {
        let key = cache_key(&f.name, f.bytes, f.modified);
        keys.insert(key.clone());
        if items.len() == MAX_ITEMS {
            continue;
        }
        let (duration, probed) = match fs::read_to_string(thumbs_dir.join(format!("{key}.txt"))) {
            Ok(t) => parse_meta(&t, now),
            Err(_) => (None, false),
        };
        let png = thumbs_dir.join(format!("{key}.png"));
        items.push(Item {
            path: f.path,
            kind: f.kind,
            bytes: f.bytes,
            when: f.when,
            duration,
            thumb: (probed && png.is_file()).then_some(png),
            probed,
            key,
        });
    }
    Some(Scan { items, total, keys })
}

/// Inhalt der .txt zu einem Video: die Länge in Sekunden, wenn ein Vorschaubild entstand. Sonst
/// ein Fehlschlag mit Zeitpunkt (und Länge, falls FFmpeg sie fand), siehe [`parse_meta`].
fn meta_text(thumb_ok: bool, duration: Option<f64>, now: u64) -> String {
    match (thumb_ok, duration) {
        (true, d) => format!("{}", d.unwrap_or(0.0)),
        (false, Some(d)) => format!("-:{now}:{d}"),
        (false, None) => format!("-:{now}"),
    }
}

/// Liest die .txt zu einem Video: (Länge, fertig). Ein Fehlschlag zählt nur [`RETRY_AFTER`] lang
/// als fertig, danach wird das Vorschaubild erneut versucht. Unbekannter Inhalt (auch das „-“
/// älterer Versionen) gilt als nicht fertig.
fn parse_meta(text: &str, now: u64) -> (Option<f64>, bool) {
    let text = text.trim();
    if let Ok(d) = text.parse::<f64>() {
        return (Some(d), true);
    }
    let Some(rest) = text.strip_prefix("-:") else { return (None, false) };
    let (when, duration) = match rest.split_once(':') {
        Some((when, d)) => (when, d.parse::<f64>().ok()),
        None => (rest, None),
    };
    let Ok(when) = when.parse::<u64>() else { return (None, false) };
    // Liegt der Zeitpunkt in der Zukunft (Uhr verstellt), lieber gleich neu versuchen.
    let fresh = now.checked_sub(when).is_some_and(|age| age < RETRY_AFTER.as_secs());
    (duration, fresh)
}

fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Löscht Vorschaubild und .txt eines Videos aus dem Zwischenspeicher.
fn remove_cached(thumbs_dir: &Path, key: &str) {
    for ext in ["png", "txt"] {
        let _ = fs::remove_file(thumbs_dir.join(format!("{key}.{ext}")));
    }
}

/// Räumt den Zwischenspeicher auf: löscht .png- und .txt-Dateien, die zu keinem der Videos in
/// `keys` gehören und älter als [`KEEP_UNUSED`] sind. Andere Dateien bleiben unberührt.
fn remove_unused(thumbs_dir: &Path, keys: &HashSet<String>, now: SystemTime) {
    let Ok(entries) = fs::read_dir(thumbs_dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some((stem, ext)) = name.to_str().and_then(|n| n.rsplit_once('.')) else { continue };
        if !matches!(ext, "png" | "txt") || !is_cache_key(stem) || keys.contains(stem) {
            continue;
        }
        let unused_long = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > KEEP_UNUSED);
        if unused_long {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// Sieht der Dateiname (ohne Endung) aus wie ein Schlüssel von [`cache_key`]?
fn is_cache_key(stem: &str) -> bool {
    stem.len() == 16 && stem.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Schlüssel für den Zwischenspeicher: FNV-1a (64 Bit) über Name, Größe und Änderungszeit (ganze
/// Sekunden). Bewusst selbst gerechnet: `DefaultHasher` darf sich mit jeder Rust-Version ändern,
/// dann würden alle Vorschaubilder neu erzeugt und die alten blieben als Müll liegen.
fn cache_key(name: &str, size: u64, modified: SystemTime) -> String {
    let bytes = name.bytes().chain(size.to_le_bytes()).chain(unix_secs(modified).to_le_bytes());
    format!("{:016x}", fnv1a(bytes))
}

fn fnv1a(bytes: impl IntoIterator<Item = u8>) -> u64 {
    bytes.into_iter().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3))
}

/// "2026-12-18_00-31-00.mp4" -> "18.12.2026 · 00:31"
fn when_from_name(rest: &str) -> String {
    let b = rest.as_bytes();
    if b.len() < 16 || !b[..16].is_ascii() || b[4] != b'-' || b[7] != b'-' || b[10] != b'_' || b[13] != b'-' {
        return String::new();
    }
    format!("{}.{}.{} · {}:{}", &rest[8..10], &rest[5..7], &rest[0..4], &rest[11..13], &rest[14..16])
}

#[cfg(test)]
impl Item {
    /// Ein Eintrag für Tests anderer Teile.
    pub fn for_test(path: PathBuf, kind: Kind, duration: Option<f64>) -> Item {
        Item { path, kind, bytes: 1, when: String::new(), duration, thumb: None, probed: true, key: String::new() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frischer, leerer Ordner im Temp-Verzeichnis.
    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rustclip_test_{}_{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn set_age(path: &Path, age: Duration) {
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
    }

    #[test]
    fn date_from_file_name() {
        assert_eq!(super::when_from_name("2026-12-18_00-31-00.mp4"), "18.12.2026 · 00:31");
        assert_eq!(super::when_from_name("2026-12-18_00-31-00_2.mp4"), "18.12.2026 · 00:31");
        assert_eq!(super::when_from_name("kaputt.mp4"), "");
    }

    #[test]
    fn cache_key_ist_stabil() {
        // Bekannte FNV-1a-Prüfwerte: ändert sich hier etwas, wären alle Vorschaubilder verwaist.
        assert_eq!(fnv1a(*b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(*b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a(*b"foobar"), 0x8594_4171_f739_67e8);
        let at = UNIX_EPOCH + Duration::from_secs(1_766_014_260);
        assert_eq!(cache_key("Clip_2026-12-18_00-31-00.mp4", 12_345_678, at), "f2b834da27366284");
        assert_eq!(cache_key("Aufnahme_2026-12-18_00-31-00_2.mp4", 0, UNIX_EPOCH), "2b8c0985ed22b8c8");
        // Bruchteile von Sekunden zählen nicht, Größe und Name schon.
        let later = at + Duration::from_millis(400);
        assert_eq!(cache_key("a.mp4", 1, at), cache_key("a.mp4", 1, later));
        assert_ne!(cache_key("a.mp4", 1, at), cache_key("a.mp4", 2, at));
        assert_ne!(cache_key("a.mp4", 1, at), cache_key("b.mp4", 1, at));
        assert!(is_cache_key(&cache_key("a.mp4", 1, at)));
    }

    #[test]
    fn fehlschlaege_werden_nach_einem_tag_neu_versucht() {
        let now = 1_766_014_260;
        let day = RETRY_AFTER.as_secs();
        assert_eq!(parse_meta(&meta_text(true, Some(12.5), now), now + 10 * day), (Some(12.5), true));
        assert_eq!(parse_meta(&meta_text(true, None, now), now), (Some(0.0), true));
        // Ohne Bild: einen Tag lang fertig (mit Länge, falls bekannt), danach neu versuchen.
        assert_eq!(parse_meta(&meta_text(false, Some(7.0), now), now + 60), (Some(7.0), true));
        assert_eq!(parse_meta(&meta_text(false, None, now), now + day - 1), (None, true));
        assert_eq!(parse_meta(&meta_text(false, None, now), now + day), (None, false));
        assert_eq!(parse_meta(&meta_text(false, Some(7.0), now), now + day), (Some(7.0), false));
        // Zeitpunkt in der Zukunft, „-“ älterer Versionen und Unsinn: neu versuchen.
        assert_eq!(parse_meta(&meta_text(false, None, now + 100), now), (None, false));
        assert_eq!(parse_meta("-", now), (None, false));
        assert_eq!(parse_meta("-:gestern", now), (None, false));
        assert_eq!(parse_meta("", now), (None, false));
    }

    #[test]
    fn einlesen_zaehlt_alle_videos_und_haelt_die_liste_klein() {
        let root = test_dir("gallery_scan");
        let (dir, thumbs) = (root.join("clips"), root.join("thumbs"));
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&thumbs).unwrap();
        let count = MAX_ITEMS + 5;
        let name = |i: usize| {
            let kind = if i % 2 == 0 { "Clip" } else { "Aufnahme" };
            format!("{kind}_2026-12-18_00-31-00_{i}.mp4")
        };
        for i in 0..count {
            let path = dir.join(name(i));
            fs::write(&path, b"x").unwrap();
            // Je höher die Nummer, desto neuer.
            set_age(&path, Duration::from_secs((count - i) as u64 * 60));
        }
        for other in ["Clip_x.part.mp4", "fremd.mp4", "Clip_notiz.txt"] {
            fs::write(dir.join(other), b"x").unwrap();
        }
        let listed = scan(&dir, &thumbs).unwrap();
        assert_eq!(listed.total, count);
        assert_eq!(listed.keys.len(), count);
        assert_eq!(listed.items.len(), MAX_ITEMS);
        assert_eq!(listed.items[0].path, dir.join(name(count - 1)));
        assert_eq!(listed.items[MAX_ITEMS - 1].path, dir.join(name(count - MAX_ITEMS)));
        assert!(listed.items.iter().all(|i| !i.probed && i.thumb.is_none()));

        // Eine Vorschau im Zwischenspeicher wird gefunden.
        let first = &listed.items[0];
        fs::write(thumbs.join(format!("{}.txt", first.key)), "3.5").unwrap();
        fs::write(thumbs.join(format!("{}.png", first.key)), b"png").unwrap();
        let again = scan(&dir, &thumbs).unwrap();
        assert_eq!(again.items[0].duration, Some(3.5));
        assert!(again.items[0].probed && again.items[0].thumb.is_some());

        // Vergessen: aus der Liste, nicht mehr mitgezählt, Zwischenspeicher weg.
        let mut state = State { items: again.items.clone(), total: again.total, version: 0 };
        let gone = state.forget(&first.path).unwrap();
        remove_cached(&thumbs, &gone.key);
        assert_eq!((state.items.len(), state.total), (MAX_ITEMS - 1, count - 1));
        assert!(fs::read_dir(&thumbs).unwrap().next().is_none());
        assert!(state.forget(&dir.join("gibt_es_nicht.mp4")).is_none());
        assert_eq!(state.total, count - 1);

        // Ordner nicht lesbar: kein Ergebnis (dann wird auch nichts aufgeräumt).
        assert!(scan(&root.join("fehlt"), &thumbs).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn zwischenspeicher_wird_aufgeraeumt() {
        let thumbs = test_dir("gallery_cleanup");
        let keep = "00000000000000aa";
        let old_unused = "00000000000000bb";
        let new_unused = "00000000000000cc";
        let old = KEEP_UNUSED + Duration::from_secs(3600);
        for (stem, age) in [(keep, old), (old_unused, old), (new_unused, Duration::from_secs(3600))] {
            for ext in ["png", "txt"] {
                let path = thumbs.join(format!("{stem}.{ext}"));
                fs::write(&path, b"x").unwrap();
                set_age(&path, age);
            }
        }
        let foreign = thumbs.join("notiz.txt");
        fs::write(&foreign, b"x").unwrap();
        set_age(&foreign, old);

        remove_unused(&thumbs, &HashSet::from([keep.to_string()]), SystemTime::now());
        let mut left: Vec<String> =
            fs::read_dir(&thumbs).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        left.sort();
        let expected = [
            format!("{keep}.png"),
            format!("{keep}.txt"),
            format!("{new_unused}.png"),
            format!("{new_unused}.txt"),
            "notiz.txt".to_string(),
        ];
        assert_eq!(left, expected);
        let _ = fs::remove_dir_all(&thumbs);
    }
}
