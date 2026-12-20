//! Globale Hotkeys für Tastatur und Maus (auch die Seitentasten).
//!
//! Statt RegisterHotKey fragt ein kleiner Thread alle 10 ms den Tastenzustand ab
//! (GetAsyncKeyState, so macht es auch OBS). Vorteile: jede Taste und jede Maustaste
//! funktioniert, es gibt keine Konflikte mit anderen Programmen, und die Taste wird nicht
//! "geschluckt": Spiel oder Chat bekommen sie weiterhin. Kosten: ein paar Mikrosekunden alle 10 ms.

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, MAPVK_VK_TO_CHAR, MapVirtualKeyW};

const POLL: Duration = Duration::from_millis(10);

const VK_LBUTTON: u16 = 0x01;
const VK_RBUTTON: u16 = 0x02;
const VK_MBUTTON: u16 = 0x04;
const VK_XBUTTON1: u16 = 0x05;
const VK_XBUTTON2: u16 = 0x06;
const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_MENU: u16 = 0x12;
const VK_ESCAPE: u16 = 0x1B;
const VK_LWIN: u16 = 0x5B;
const VK_RWIN: u16 = 0x5C;

/// Eine Taste oder Maustaste, optional zusammen mit Strg/Alt/Umschalt/Win.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Binding {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    /// Windows-"Virtual-Key"-Code der Haupttaste.
    pub vk: u16,
}

/// Feste Namen: (Code, Name in der config.toml, Anzeige-Name).
const NAMED: &[(u16, &str, &str)] = &[
    (VK_MBUTTON, "Mouse3", "Mausrad-Klick"),
    (VK_XBUTTON1, "Mouse4", "Maus 4 (Seitentaste hinten)"),
    (VK_XBUTTON2, "Mouse5", "Maus 5 (Seitentaste vorn)"),
    (0x08, "Backspace", "Rücktaste"),
    (0x09, "Tab", "Tab"),
    (0x0D, "Enter", "Enter"),
    (0x13, "Pause", "Pause"),
    (0x14, "CapsLock", "Feststelltaste"),
    (VK_ESCAPE, "Escape", "Esc"),
    (0x20, "Space", "Leertaste"),
    (0x21, "PageUp", "Bild auf"),
    (0x22, "PageDown", "Bild ab"),
    (0x23, "End", "Ende"),
    (0x24, "Home", "Pos1"),
    (0x25, "Left", "Pfeil links"),
    (0x26, "Up", "Pfeil hoch"),
    (0x27, "Right", "Pfeil rechts"),
    (0x28, "Down", "Pfeil runter"),
    (0x2C, "PrintScreen", "Druck"),
    (0x2D, "Insert", "Einfg"),
    (0x2E, "Delete", "Entf"),
    (0x5D, "Menu", "Menütaste"),
    (0x6A, "NumMultiply", "Num *"),
    (0x6B, "NumAdd", "Num +"),
    (0x6D, "NumSubtract", "Num -"),
    (0x6E, "NumDecimal", "Num ,"),
    (0x6F, "NumDivide", "Num /"),
    (0x90, "NumLock", "Num-Taste"),
    (0x91, "ScrollLock", "Rollen"),
    (0xAD, "VolumeMute", "Stumm"),
    (0xAE, "VolumeDown", "Leiser"),
    (0xAF, "VolumeUp", "Lauter"),
    (0xB0, "MediaNext", "Nächster Titel"),
    (0xB1, "MediaPrev", "Vorheriger Titel"),
    (0xB2, "MediaStop", "Medien-Stopp"),
    (0xB3, "MediaPlayPause", "Play/Pause"),
];

/// Weitere Schreibweisen beim Einlesen (klein geschrieben, ohne Leerzeichen).
const ALIASES: &[(&str, u16)] = &[
    ("esc", VK_ESCAPE),
    ("return", 0x0D),
    ("spacebar", 0x20),
    ("leertaste", 0x20),
    ("arrowleft", 0x25),
    ("arrowup", 0x26),
    ("arrowright", 0x27),
    ("arrowdown", 0x28),
    ("pgup", 0x21),
    ("pgdn", 0x22),
    ("pgdown", 0x22),
    ("del", 0x2E),
    ("entf", 0x2E),
    ("ins", 0x2D),
    ("einfg", 0x2D),
    ("pos1", 0x24),
    ("ende", 0x23),
    ("prtsc", 0x2C),
    ("druck", 0x2C),
    ("mousemiddle", VK_MBUTTON),
    ("middlemouse", VK_MBUTTON),
    ("maus3", VK_MBUTTON),
    ("xbutton1", VK_XBUTTON1),
    ("mouseback", VK_XBUTTON1),
    ("maus4", VK_XBUTTON1),
    ("xbutton2", VK_XBUTTON2),
    ("mouseforward", VK_XBUTTON2),
    ("maus5", VK_XBUTTON2),
];

impl Binding {
    /// Liest z. B. "F8", "Ctrl+Shift+C", "Alt + Mouse4", "Strg+Num5".
    /// Leer (oder "keine") heißt: kein Hotkey, also `Ok(None)`.
    pub fn parse(text: &str) -> Result<Option<Binding>, String> {
        let t = text.trim();
        if t.is_empty() || t.eq_ignore_ascii_case("keine") || t.eq_ignore_ascii_case("none") {
            return Ok(None);
        }
        let mut b = Binding::default();
        let mut key: Option<u16> = None;
        for raw in t.split('+') {
            let part: String = raw.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_lowercase();
            match part.as_str() {
                "" => return Err(format!("\"{text}\" ist kein gültiger Hotkey.")),
                "ctrl" | "control" | "strg" | "ctl" => b.ctrl = true,
                "alt" => b.alt = true,
                "shift" | "umschalt" => b.shift = true,
                "win" | "windows" | "super" | "meta" | "cmd" => b.win = true,
                name => {
                    if key.is_some() {
                        return Err(format!("\"{text}\": nur eine Haupttaste ist erlaubt."));
                    }
                    key = Some(vk_from_name(name).ok_or_else(|| format!("\"{}\" ist keine bekannte Taste.", raw.trim()))?);
                }
            }
        }
        b.vk = key.ok_or_else(|| format!("\"{text}\": es fehlt die eigentliche Taste."))?;
        Ok(Some(b))
    }

    /// Schreibweise für die config.toml, z. B. "Ctrl+Shift+F8" oder "Mouse4".
    pub fn config_text(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.ctrl {
            parts.push("Ctrl".into());
        }
        if self.alt {
            parts.push("Alt".into());
        }
        if self.shift {
            parts.push("Shift".into());
        }
        if self.win {
            parts.push("Win".into());
        }
        parts.push(key_config_name(self.vk));
        parts.join("+")
    }

    /// Anzeige im Fenster, z. B. "Strg + Umschalt + F8" oder "Maus 4 (Seitentaste hinten)".
    pub fn display(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.ctrl {
            parts.push("Strg".into());
        }
        if self.alt {
            parts.push("Alt".into());
        }
        if self.shift {
            parts.push("Umschalt".into());
        }
        if self.win {
            parts.push("Win".into());
        }
        parts.push(key_display_name(self.vk));
        parts.join(" + ")
    }

    /// Kurzform für kleine Tasten-Schilder, z. B. "Strg + Maus 4" statt "… (Seitentaste hinten)".
    pub fn short_display(&self) -> String {
        let full = self.display();
        match full.find(" (") {
            Some(i) => full[..i].to_string(),
            None => full,
        }
    }

    pub fn modifier_count(&self) -> u32 {
        self.ctrl as u32 + self.alt as u32 + self.shift as u32 + self.win as u32
    }

    pub fn is_mouse(&self) -> bool {
        matches!(self.vk, VK_MBUTTON | VK_XBUTTON1 | VK_XBUTTON2)
    }

    /// Eine Taste, die man beim normalen Tippen drückt (ohne Strg/Alt/Win): löst dann auch
    /// beim Chatten aus. Das Fenster warnt davor.
    pub fn is_typing_key(&self) -> bool {
        if self.ctrl || self.alt || self.win {
            return false;
        }
        matches!(self.vk,
            0x08 | 0x09 | 0x0D | 0x20                  // Rücktaste, Tab, Enter, Leertaste
            | 0x30..=0x39 | 0x41..=0x5A                // Ziffern, Buchstaben
            | 0x60..=0x6F                              // Ziffernblock
            | 0xBA..=0xC0 | 0xDB..=0xDF | 0xE2)        // Satzzeichen, Umlaute, <>
    }
}

fn vk_from_name(n: &str) -> Option<u16> {
    if let Some(&(vk, _, _)) = NAMED.iter().find(|(_, name, _)| name.eq_ignore_ascii_case(n)) {
        return Some(vk);
    }
    if let Some(&(_, vk)) = ALIASES.iter().find(|(alias, _)| *alias == n) {
        return Some(vk);
    }
    // Schreibweisen anderer Programme: "KeyM", "Digit1".
    let n = n.strip_prefix("key").filter(|r| r.len() == 1).unwrap_or(n);
    let n = n.strip_prefix("digit").filter(|r| r.len() == 1).unwrap_or(n);
    if n.len() == 1 {
        let c = n.as_bytes()[0];
        if c.is_ascii_lowercase() {
            return Some(c.to_ascii_uppercase() as u16);
        }
        if c.is_ascii_digit() {
            return Some(c as u16);
        }
    }
    if let Some(num) = n.strip_prefix('f').and_then(|r| r.parse::<u16>().ok()) {
        return (1..=24).contains(&num).then_some(0x70 + num - 1);
    }
    for prefix in ["numpad", "num"] {
        if let Some(d) = n.strip_prefix(prefix).and_then(|r| r.parse::<u16>().ok()) {
            return (d <= 9).then_some(0x60 + d);
        }
    }
    // Rohe Codes: "VK_BA", "0xBA".
    let hex = n.strip_prefix("vk_").or_else(|| n.strip_prefix("0x"))?;
    u16::from_str_radix(hex, 16).ok().filter(|&v| v > 0 && v < 0xFF)
}

fn key_config_name(vk: u16) -> String {
    if let Some((_, name, _)) = NAMED.iter().find(|(v, _, _)| *v == vk) {
        return name.to_string();
    }
    match vk {
        0x30..=0x39 | 0x41..=0x5A => (vk as u8 as char).to_string(),
        0x70..=0x87 => format!("F{}", vk - 0x70 + 1),
        0x60..=0x69 => format!("Num{}", vk - 0x60),
        _ => format!("VK_{vk:02X}"),
    }
}

fn key_display_name(vk: u16) -> String {
    if let Some((_, _, shown)) = NAMED.iter().find(|(v, _, _)| *v == vk) {
        return shown.to_string();
    }
    match vk {
        0x30..=0x39 | 0x41..=0x5A => (vk as u8 as char).to_string(),
        0x70..=0x87 => format!("F{}", vk - 0x70 + 1),
        0x60..=0x69 => format!("Num {}", vk - 0x60),
        _ => {
            // Zeichen laut Tastaturlayout, z. B. "Ü" oder "#" auf einer deutschen Tastatur.
            let mapped = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_CHAR) } & 0xFFFF;
            match char::from_u32(mapped).filter(|c| !c.is_control() && !c.is_whitespace() && mapped != 0) {
                Some(c) => c.to_uppercase().to_string(),
                None => format!("Taste {vk:#04X}"),
            }
        }
    }
}

fn key_down(vk: u16) -> bool {
    (unsafe { GetAsyncKeyState(vk as i32) } as u16) & 0x8000 != 0
}

fn modifiers_held(b: &Binding) -> bool {
    (!b.ctrl || key_down(VK_CONTROL))
        && (!b.alt || key_down(VK_MENU))
        && (!b.shift || key_down(VK_SHIFT))
        && (!b.win || key_down(VK_LWIN) || key_down(VK_RWIN))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Die letzten X Sekunden als Clip speichern.
    Clip,
    /// Normale Aufnahme starten bzw. stoppen.
    Record,
}

/// Was Fenster und Hotkey-Thread teilen. Der Thread liest alles auf einmal unter derselben
/// Sperre, sieht also nie eine neue Belegung mit einem alten Pausen-Zustand (oder umgekehrt).
#[derive(Clone, Copy)]
struct Shared {
    bindings: [Option<Binding>; 2],
    /// Steigt bei jeder neuen Belegung und wenn die Hotkeys wieder angehen.
    version: u64,
    /// Hotkeys lösen gerade nicht aus (eine Taste wird festgelegt, oder RustClip beendet sich).
    suspended: bool,
}

impl Shared {
    fn set_suspended(&mut self, on: bool) {
        if self.suspended && !on {
            // Wieder an: Der Thread übernimmt erst den aktuellen Tastenzustand, ohne auszulösen.
            // Sonst würde eine Taste feuern, die gerade noch zum Festlegen gedrückt ist, z. B. eine
            // abgelehnte, weil sie schon für die andere Aktion gilt.
            self.version += 1;
        }
        self.suspended = on;
    }
}

/// Merkt sich, welche Hotkey-Tasten beim letzten Abfragen gedrückt waren, und entscheidet, was
/// auslöst: nur ein neuer Druck, nie eine schon gehaltene Taste.
struct Detector {
    seen_version: u64,
    was_down: [bool; 2],
}

impl Detector {
    fn new() -> Detector {
        Detector { seen_version: u64::MAX, was_down: [false; 2] }
    }

    /// Ein Abfrage-Durchgang. `down` liefert den Zustand einer Taste, `modifiers` ob Strg, Alt usw.
    /// wie verlangt gehalten werden. Ergebnis: [Clip, Aufnahme], true = auslösen.
    fn poll(&mut self, s: &Shared, down: impl Fn(u16) -> bool, modifiers: impl Fn(&Binding) -> bool) -> [bool; 2] {
        if s.version != self.seen_version {
            // Neue Belegung oder Hotkeys wieder an: aktuellen Zustand übernehmen, ohne auszulösen
            // (sonst würde die gerade zum Festlegen gedrückte Taste sofort feuern).
            self.seen_version = s.version;
            for (i, b) in s.bindings.iter().enumerate() {
                self.was_down[i] = b.is_some_and(|b| down(b.vk));
            }
            return [false; 2];
        }
        let mut hits: [Option<u32>; 2] = [None, None];
        for (i, slot) in s.bindings.iter().enumerate() {
            let Some(b) = slot else {
                self.was_down[i] = false;
                continue;
            };
            let is_down = down(b.vk);
            if is_down && !self.was_down[i] && !s.suspended && modifiers(b) {
                hits[i] = Some(b.modifier_count());
            }
            self.was_down[i] = is_down;
        }
        // Teilen sich beide Hotkeys die Haupttaste (z. B. F8 und Strg+F8), gewinnt der genauere.
        if let (Some(a), Some(c), Some(ba), Some(bc)) = (hits[0], hits[1], s.bindings[0], s.bindings[1]) {
            if ba.vk == bc.vk {
                if a >= c {
                    hits[1] = None;
                } else {
                    hits[0] = None;
                }
            }
        }
        [hits[0].is_some(), hits[1].is_some()]
    }
}

/// Läuft im Hintergrund und meldet Tastendrücke. Hält das Programm nicht am Leben.
pub struct Hotkeys {
    shared: Arc<Mutex<Shared>>,
}

impl Hotkeys {
    pub fn start(clip: Option<Binding>, record: Option<Binding>, on_action: impl Fn(Action) + Send + 'static) -> Hotkeys {
        let shared = Arc::new(Mutex::new(Shared { bindings: [clip, record], version: 0, suspended: false }));
        let sh = shared.clone();
        let spawned = thread::Builder::new().name("hotkeys".into()).spawn(move || {
            let mut detector = Detector::new();
            loop {
                thread::sleep(POLL);
                let snapshot = *sh.lock().unwrap();
                let [clip, record] = detector.poll(&snapshot, key_down, modifiers_held);
                if clip {
                    on_action(Action::Clip);
                }
                if record {
                    on_action(Action::Record);
                }
            }
        });
        if let Err(e) = spawned {
            crate::log::log(&format!("Hotkey-Thread konnte nicht starten: {e}"));
        }
        Hotkeys { shared }
    }

    pub fn set(&self, action: Action, binding: Option<Binding>) {
        let mut s = self.shared.lock().unwrap();
        s.bindings[action as usize] = binding;
        s.version += 1;
    }

    /// Während im Fenster eine neue Taste festgelegt wird (und wenn RustClip sich beendet),
    /// lösen die Hotkeys nicht aus. Gehen sie wieder an, löst eine noch gedrückte Taste nicht aus.
    pub fn set_suspended(&self, on: bool) {
        self.shared.lock().unwrap().set_suspended(on);
    }
}

/// Ergebnis beim Festlegen einer neuen Taste.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureResult {
    Waiting,
    Cancelled,
    Captured(Binding),
}

/// Wartet auf die nächste neu gedrückte Taste oder Maustaste (außer linker/rechter Maustaste,
/// mit denen man ja klickt). Esc bricht ab.
pub struct Capture {
    prev: [bool; 256],
}

impl Capture {
    pub fn start() -> Capture {
        let mut prev = [false; 256];
        for vk in 1..255u16 {
            prev[vk as usize] = key_down(vk);
        }
        Capture { prev }
    }

    pub fn poll(&mut self) -> CaptureResult {
        let mut result = CaptureResult::Waiting;
        for vk in 1..255u16 {
            let down = key_down(vk);
            let was = std::mem::replace(&mut self.prev[vk as usize], down);
            if !down || was || result != CaptureResult::Waiting {
                continue;
            }
            if vk == VK_ESCAPE {
                result = CaptureResult::Cancelled;
            } else if capturable(vk) {
                result = CaptureResult::Captured(Binding {
                    ctrl: key_down(VK_CONTROL),
                    alt: key_down(VK_MENU),
                    shift: key_down(VK_SHIFT),
                    win: key_down(VK_LWIN) || key_down(VK_RWIN),
                    vk,
                });
            }
        }
        result
    }
}

fn capturable(vk: u16) -> bool {
    !matches!(
        vk,
        VK_LBUTTON | VK_RBUTTON | 0x03 | 0x07 | 0x0A | 0x0B
            | VK_SHIFT | VK_CONTROL | VK_MENU | VK_LWIN | VK_RWIN
            | 0xA0..=0xA5   // linke/rechte Umschalt-, Strg-, Alt-Taste
            | 0xE5 | 0xE7   // IME- und Unicode-Pakete
            | 0xFF
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Binding {
        Binding::parse(s).unwrap().unwrap()
    }

    #[test]
    fn parses_common_hotkeys() {
        assert_eq!(p("F8"), Binding { vk: 0x77, ..Default::default() });
        assert_eq!(p("M"), Binding { vk: 0x4D, ..Default::default() });
        assert_eq!(p("ctrl + shift + f8"), Binding { ctrl: true, shift: true, vk: 0x77, ..Default::default() });
        assert_eq!(p("Strg+Maus5").vk, VK_XBUTTON2);
        assert_eq!(p("Mouse4"), Binding { vk: VK_XBUTTON1, ..Default::default() });
        assert_eq!(p("KeyM").vk, 0x4D);
        assert_eq!(p("Digit1").vk, 0x31);
        assert_eq!(p("Num5").vk, 0x65);
        assert_eq!(p("F24").vk, 0x87);
        assert_eq!(p("VK_BA").vk, 0xBA);
        assert_eq!(Binding::parse("").unwrap(), None);
        assert!(Binding::parse("Ctrl").is_err());
        assert!(Binding::parse("Ctrl+").is_err());
        assert!(Binding::parse("F25").is_err());
        assert!(Binding::parse("A+B").is_err());
    }

    #[test]
    fn config_text_round_trips() {
        for s in ["F8", "Ctrl+Alt+F10", "Mouse4", "Shift+Mouse5", "Mouse3", "Num7", "Win+PrintScreen", "VK_BA", "Ctrl+Space"] {
            assert_eq!(p(s).config_text(), s, "{s}");
            assert_eq!(p(&p(s).config_text()), p(s));
        }
    }

    #[test]
    fn typing_keys_are_detected() {
        assert!(p("M").is_typing_key());
        assert!(p("Shift+M").is_typing_key());
        assert!(!p("Ctrl+M").is_typing_key());
        assert!(!p("F8").is_typing_key());
        assert!(!p("Mouse4").is_typing_key());
        assert!(p("Mouse4").is_mouse());
    }

    const F8: u16 = 0x77;
    const F9: u16 = 0x78;

    fn shared(clip: &str, record: &str) -> Shared {
        let bindings = [Binding::parse(clip).unwrap(), Binding::parse(record).unwrap()];
        Shared { bindings, version: 0, suspended: false }
    }

    /// Ein Abfrage-Durchgang, bei dem genau die Tasten in `held` gedrückt sind (Zusatztasten egal).
    fn poll(d: &mut Detector, s: &Shared, held: &[u16]) -> [bool; 2] {
        d.poll(s, |vk| held.contains(&vk), |_| true)
    }

    #[test]
    fn a_hotkey_fires_once_per_press() {
        let s = shared("F8", "F9");
        let mut d = Detector::new();
        assert_eq!(poll(&mut d, &s, &[]), [false, false]); // erster Durchgang: nur Zustand übernehmen
        assert_eq!(poll(&mut d, &s, &[F8]), [true, false]);
        assert_eq!(poll(&mut d, &s, &[F8]), [false, false]); // gehalten: nicht noch einmal
        assert_eq!(poll(&mut d, &s, &[]), [false, false]);
        assert_eq!(poll(&mut d, &s, &[F9]), [false, true]);
    }

    #[test]
    fn suspended_hotkeys_do_not_fire() {
        let mut s = shared("F8", "F9");
        let mut d = Detector::new();
        poll(&mut d, &s, &[]);
        s.set_suspended(true);
        assert_eq!(poll(&mut d, &s, &[F8]), [false, false]);
        assert_eq!(poll(&mut d, &s, &[]), [false, false]);
    }

    #[test]
    fn resuming_does_not_fire_a_key_that_is_still_held() {
        // Beim Festlegen von „Clip speichern“ wird F9 gedrückt, das schon für die Aufnahme gilt.
        // Das Fenster sieht F9 vor dem Hotkey-Thread, lehnt die Taste ab und schaltet die Hotkeys
        // wieder an, während F9 noch unten ist: Das darf keine Aufnahme starten.
        let mut s = shared("F8", "F9");
        let mut d = Detector::new();
        poll(&mut d, &s, &[]);
        s.set_suspended(true);
        let before_resume = s;
        s.set_suspended(false);
        // Gegenprobe: Ohne das Neu-Einlesen beim Wieder-Anschalten hätte F9 ausgelöst.
        let mut stale = Detector { seen_version: d.seen_version, was_down: d.was_down };
        let not_resynced = Shared { suspended: false, ..before_resume };
        assert_eq!(poll(&mut stale, &not_resynced, &[F9]), [false, true]);

        assert_eq!(poll(&mut d, &s, &[F9]), [false, false]);
        assert_eq!(poll(&mut d, &s, &[F9]), [false, false]);
        assert_eq!(poll(&mut d, &s, &[]), [false, false]);
        assert_eq!(poll(&mut d, &s, &[F9]), [false, true]); // ein neuer Druck geht wieder
    }

    #[test]
    fn only_resuming_counts_as_a_change() {
        let mut s = shared("F8", "F9");
        s.set_suspended(true);
        assert_eq!(s.version, 0);
        s.set_suspended(false);
        assert_eq!(s.version, 1);
        s.set_suspended(false);
        assert_eq!(s.version, 1);
    }

    #[test]
    fn the_more_specific_hotkey_wins_on_a_shared_key() {
        let s = shared("F8", "Ctrl+F8");
        let mut d = Detector::new();
        d.poll(&s, |_| false, |_| true);
        assert_eq!(d.poll(&s, |vk| vk == F8, |_| true), [false, true]); // Strg gehalten
        d.poll(&s, |_| false, |_| true);
        assert_eq!(d.poll(&s, |vk| vk == F8, |b| !b.ctrl), [true, false]); // ohne Strg
    }
}
