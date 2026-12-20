//! Welches Programm ist „das Spiel“? Für „Nur das Spiel“ beim PC-Sound (siehe audio.rs).
//!
//! Regeln, absichtlich einfach und vorhersehbar:
//! 1. Ein Programm, dessen Fenster vorn ist und den ganzen Bildschirm bedeckt (Vollbild oder
//!    randloses Vollbild), wird das Spiel. Es bleibt es, auch wenn man kurz mit Alt+Tab zu Discord
//!    oder in den Browser wechselt, bis ein anderes Vollbild-Programm vorn ist oder es endet.
//! 2. Ohne ein solches Programm zählt das Programm im Vordergrund (Spiele im Fenster).
//! 3. Programme, die nie das Spiel sind, zählen nie: Klickt man sie an, bleibt das bisherige
//!    Spiel. Das sind Teile von Windows (Desktop, Taskleiste, Startmenü, Game Bar …), RustClip
//!    selbst, Sprachchats und Musik (Discord, Claude, Spotify, Teams …) und Spiele-Launcher.
//! 4. Browser und Videoplayer zählen im Fenster wie jedes Programm, werden im Vollbild aber nicht
//!    zum festen Spiel: Ein Video im Vollbild ist kein Spiel.
//!
//! Das Spiel wird für die ganze Laufzeit gemerkt (nicht pro Aufnahme), damit ein Neustart der
//! Aufnahme, während man in Discord ist, das Spiel nicht vergisst.

use std::os::windows::ffi::OsStringExt;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT, WAIT_OBJECT_0};
use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromWindow};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
    WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GWL_STYLE, GetForegroundWindow, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId,
    IsIconic, IsZoomed, WS_CAPTION,
};
use windows_sys::core::BOOL;

/// Das Fenster im Vordergrund, wie es für die Auswahl zählt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Foreground {
    pub pid: u32,
    /// Dateiname des Programms in Kleinbuchstaben (z. B. "cyberpunk2077.exe"), leer wenn unbekannt.
    pub exe: String,
    /// Das Fenster bedeckt seinen ganzen Bildschirm.
    pub fullscreen: bool,
}

/// Programme, die nie das Spiel sind: Wer sie anklickt, hat das Spiel nicht gewechselt.
const NEVER_THE_GAME: &[&str] = &[
    // Teile von Windows
    "explorer.exe",
    "shellexperiencehost.exe",
    "startmenuexperiencehost.exe",
    "searchhost.exe",
    "searchapp.exe",
    "searchui.exe",
    "lockapp.exe",
    "textinputhost.exe",
    "shellhost.exe",
    "applicationframehost.exe",
    "dwm.exe",
    "taskmgr.exe",
    "systemsettings.exe",
    "screenclippinghost.exe",
    "snippingtool.exe",
    // Overlays (decken den Bildschirm ab, sind aber kein Spiel)
    "gamebar.exe",
    "gamebarftserver.exe",
    "nvidia overlay.exe",
    "nvidia app.exe",
    // Sprachchats und Musik: genau die sollen nicht in den Clip
    "discord.exe",
    "discordptb.exe",
    "discordcanary.exe",
    "claude.exe",
    "spotify.exe",
    "teams.exe",
    "ms-teams.exe",
    "zoom.exe",
    "slack.exe",
    "skype.exe",
    "ts3client_win64.exe",
    "ts3client_win32.exe",
    "teamspeak.exe",
    "mumble.exe",
    "whatsapp.exe",
    "whatsapp.root.exe",
    "telegram.exe",
    "signal.exe",
    "element.exe",
    "guilded.exe",
    // Spiele-Launcher (deren Ton samt Kindprozessen wäre Chat und Store, nicht das Spiel)
    "steam.exe",
    "steamwebhelper.exe",
    "epicgameslauncher.exe",
    "battle.net.exe",
    "eadesktop.exe",
    "galaxyclient.exe",
    "ubisoftconnect.exe",
    "upc.exe",
    "riotclientservices.exe",
    "riotclientux.exe",
    // andere Aufnahme-Programme
    "obs64.exe",
    "medal.exe",
];

/// Zählen im Fenster wie jedes Programm, werden im Vollbild aber nicht zum festen Spiel.
const NEVER_PINNED: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
    "arc.exe",
    "vlc.exe",
    "mpv.exe",
    "mpc-hc64.exe",
    "potplayermini64.exe",
    "wmplayer.exe",
    "microsoft.media.player.exe",
    "video.ui.exe",
];

fn counts(fg: &Foreground, own_pid: u32) -> bool {
    fg.pid != 0 && fg.pid != own_pid && !NEVER_THE_GAME.contains(&fg.exe.as_str())
}

/// Das Spiel, gemerkt für die ganze Laufzeit von RustClip.
pub static TRACKER: std::sync::Mutex<Tracker> = std::sync::Mutex::new(Tracker::new());

/// Merkt sich das Spiel zwischen zwei Abfragen.
#[derive(Debug, Default)]
pub struct Tracker {
    /// Das letzte Vollbild-Programm (hat Vorrang, solange es läuft).
    fullscreen: Option<u32>,
    /// Das zuletzt gewählte Programm.
    current: Option<u32>,
}

impl Tracker {
    pub const fn new() -> Tracker {
        Tracker { fullscreen: None, current: None }
    }

    /// Welches Programm jetzt das Spiel ist. `alive` sagt, ob ein Prozess noch läuft.
    pub fn update(&mut self, fg: Option<&Foreground>, own_pid: u32, alive: impl Fn(u32) -> bool) -> Option<u32> {
        if self.fullscreen.is_some_and(|p| !alive(p)) {
            self.fullscreen = None;
        }
        if self.current.is_some_and(|p| !alive(p)) {
            self.current = None;
        }
        let pick = match fg.filter(|f| counts(f, own_pid)) {
            Some(f) if f.fullscreen && !NEVER_PINNED.contains(&f.exe.as_str()) => {
                self.fullscreen = Some(f.pid);
                Some(f.pid)
            }
            Some(f) => self.fullscreen.or(Some(f.pid)),
            // Desktop, Taskleiste, RustClip, kein Fenster: beim bisherigen bleiben.
            None => self.fullscreen.or(self.current),
        };
        self.current = pick;
        pick
    }
}

/// Das Fenster im Vordergrund. Bei Store-Apps gehört das Fenster dem ApplicationFrameHost; dann
/// zählt das Programm, dem der Inhalt gehört.
pub fn foreground() -> Option<Foreground> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 {
            return None;
        }
        let mut exe = exe_name(pid);
        if exe == "applicationframehost.exe" {
            if let Some(inner) = content_process(hwnd, pid) {
                pid = inner;
                exe = exe_name(pid);
            }
        }
        Some(Foreground { pid, exe, fullscreen: covers_monitor(hwnd) })
    }
}

/// Der Prozess eines Kindfensters, das nicht `frame_pid` gehört (Inhalt einer Store-App).
unsafe fn content_process(hwnd: HWND, frame_pid: u32) -> Option<u32> {
    struct Search {
        frame: u32,
        found: u32,
    }
    unsafe extern "system" fn visit(child: HWND, data: LPARAM) -> BOOL {
        let search = unsafe { &mut *(data as *mut Search) };
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(child, &mut pid) };
        if pid != 0 && pid != search.frame {
            search.found = pid;
            return 0; // gefunden, aufhören
        }
        1
    }
    let mut search = Search { frame: frame_pid, found: 0 };
    unsafe { EnumChildWindows(hwnd, Some(visit), &mut search as *mut Search as LPARAM) };
    (search.found != 0).then_some(search.found)
}

/// Bedeckt das Fenster seinen ganzen Bildschirm (Vollbild oder randloses Vollbild)?
unsafe fn covers_monitor(hwnd: HWND) -> bool {
    unsafe {
        if IsIconic(hwnd) != 0 {
            return false;
        }
        // Ein normales maximiertes Fenster (mit Titelleiste) ist kein Vollbild, auch wenn es auf
        // einem Bildschirm ohne Taskleiste alles bedeckt. Spiele im Vollbild haben keine.
        if maximized_with_title_bar(IsZoomed(hwnd) != 0, GetWindowLongW(hwnd, GWL_STYLE) as u32) {
            return false;
        }
        let mut rect: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return false;
        }
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL);
        if monitor.is_null() {
            return false;
        }
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return false;
        }
        covers(&rect, &info.rcMonitor)
    }
}

/// Ein normales maximiertes Fenster mit Titelleiste (kein Vollbild-Spiel).
fn maximized_with_title_bar(zoomed: bool, style: u32) -> bool {
    zoomed && style & WS_CAPTION == WS_CAPTION
}

fn covers(window: &RECT, monitor: &RECT) -> bool {
    window.left <= monitor.left
        && window.top <= monitor.top
        && window.right >= monitor.right
        && window.bottom >= monitor.bottom
}

/// Dateiname des Programms in Kleinbuchstaben, leer wenn Windows ihn nicht verrät.
pub fn exe_name(pid: u32) -> String {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(process);
        if !ok {
            return String::new();
        }
        let path = std::path::PathBuf::from(std::ffi::OsString::from_wide(&buf[..len as usize]));
        path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default()
    }
}

/// Läuft der Prozess noch? Unbekannt (kein Zugriff) zählt als ja.
pub fn alive(pid: u32) -> bool {
    unsafe {
        let process: HANDLE = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if process.is_null() {
            // Gibt es ihn nicht mehr, meldet Windows ERROR_INVALID_PARAMETER.
            return windows_sys::Win32::Foundation::GetLastError()
                != windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;
        }
        let gone = WaitForSingleObject(process, 0) == WAIT_OBJECT_0;
        CloseHandle(process);
        !gone
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: u32 = 1;

    fn fg(pid: u32, exe: &str, fullscreen: bool) -> Foreground {
        Foreground { pid, exe: exe.into(), fullscreen }
    }

    #[test]
    fn ein_vollbild_spiel_bleibt_beim_alt_tab_zu_discord() {
        let mut t = Tracker::new();
        let all = |_| true;
        assert_eq!(t.update(Some(&fg(10, "cyberpunk2077.exe", true)), OWN, all), Some(10));
        assert_eq!(t.update(Some(&fg(20, "discord.exe", false)), OWN, all), Some(10), "Discord im Fenster");
        assert_eq!(t.update(Some(&fg(30, "explorer.exe", true)), OWN, all), Some(10), "Desktop");
        assert_eq!(t.update(Some(&fg(OWN, "rustclip.exe", false)), OWN, all), Some(10), "RustClip");
        assert_eq!(t.update(None, OWN, all), Some(10), "kein Fenster");
        // Ein anderes Vollbild-Programm löst es ab.
        assert_eq!(t.update(Some(&fg(40, "eldenring.exe", true)), OWN, all), Some(40));
        assert_eq!(t.update(Some(&fg(20, "discord.exe", false)), OWN, all), Some(40));
    }

    #[test]
    fn endet_das_spiel_zaehlt_wieder_das_programm_vorn() {
        let mut t = Tracker::new();
        assert_eq!(t.update(Some(&fg(10, "game.exe", true)), OWN, |_| true), Some(10));
        assert_eq!(t.update(Some(&fg(20, "minecraft.exe", false)), OWN, |p| p != 10), Some(20));
        // Danach wieder nur auf den Desktop: beim zuletzt gewählten bleiben.
        assert_eq!(t.update(Some(&fg(30, "explorer.exe", true)), OWN, |p| p != 10), Some(20));
        // Endet auch das, gibt es kein Spiel mehr.
        assert_eq!(t.update(None, OWN, |p| p != 10 && p != 20), None);
    }

    #[test]
    fn spiele_im_fenster_folgen_dem_vordergrund() {
        let mut t = Tracker::new();
        let all = |_| true;
        assert_eq!(t.update(None, OWN, all), None, "noch nichts vorn gewesen");
        assert_eq!(t.update(Some(&fg(30, "explorer.exe", false)), OWN, all), None);
        assert_eq!(t.update(Some(&fg(10, "minecraft.exe", false)), OWN, all), Some(10));
        assert_eq!(t.update(Some(&fg(OWN, "rustclip.exe", false)), OWN, all), Some(10));
        assert_eq!(t.update(Some(&fg(20, "chrome.exe", false)), OWN, all), Some(20));
        assert_eq!(t.update(Some(&fg(0, "", false)), OWN, all), Some(20), "Prozess 0 zählt nicht");
    }

    /// Spiel im Fenster: Alt+Tab zu Claude, Discord, Spotify oder Steam nimmt nicht deren Ton,
    /// sondern bleibt beim Spiel.
    #[test]
    fn sprachchats_musik_und_launcher_sind_nie_das_spiel() {
        let mut t = Tracker::new();
        let all = |_| true;
        assert_eq!(t.update(Some(&fg(10, "game.exe", false)), OWN, all), Some(10));
        for (pid, exe) in [(20, "claude.exe"), (30, "discord.exe"), (40, "spotify.exe"), (50, "steam.exe")] {
            assert_eq!(t.update(Some(&fg(pid, exe, false)), OWN, all), Some(10), "{exe} im Fenster");
            assert_eq!(t.update(Some(&fg(pid, exe, true)), OWN, all), Some(10), "{exe} im Vollbild");
        }
        // Auch als erstes Programm vorn: kein Spiel.
        assert_eq!(Tracker::new().update(Some(&fg(20, "claude.exe", false)), OWN, all), None);
    }

    /// Ein Video im Vollbild (Browser, Player) oder die Game Bar wird nicht zum festen Spiel:
    /// Danach zählt das Spiel im Fenster wieder.
    #[test]
    fn video_im_vollbild_und_overlays_werden_nicht_das_feste_spiel() {
        let mut t = Tracker::new();
        let all = |_| true;
        assert_eq!(t.update(Some(&fg(10, "minecraft.exe", false)), OWN, all), Some(10));
        assert_eq!(t.update(Some(&fg(50, "gamebar.exe", true)), OWN, all), Some(10), "Game Bar");
        assert_eq!(t.update(Some(&fg(60, "chrome.exe", true)), OWN, all), Some(60), "Video vorn");
        assert_eq!(t.update(Some(&fg(10, "minecraft.exe", false)), OWN, all), Some(10), "wieder das Spiel");
        // Ein Vollbild-Spiel bleibt auch gegen ein Video im Vollbild das Spiel.
        assert_eq!(t.update(Some(&fg(70, "eldenring.exe", true)), OWN, all), Some(70));
        assert_eq!(t.update(Some(&fg(60, "chrome.exe", true)), OWN, all), Some(70));
    }

    #[test]
    fn vollbild_heisst_den_ganzen_bildschirm_bedecken() {
        let monitor = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert!(covers(&RECT { left: 0, top: 0, right: 1920, bottom: 1080 }, &monitor));
        assert!(covers(&RECT { left: -8, top: -8, right: 1928, bottom: 1088 }, &monitor), "maximiert mit Rahmen");
        assert!(!covers(&RECT { left: 0, top: 0, right: 1920, bottom: 1040 }, &monitor), "Taskleiste frei");
        let second = RECT { left: 1920, top: 0, right: 4480, bottom: 1440 };
        assert!(covers(&RECT { left: 1920, top: 0, right: 4480, bottom: 1440 }, &second));
        assert!(!covers(&monitor, &second));
    }

    /// Maximiertes Discord/Claude auf einem Bildschirm ohne Taskleiste ist kein Vollbild; ein
    /// Spiel im (randlosen) Vollbild hat keine Titelleiste. Werte von echten Fenstern.
    #[test]
    fn maximierte_fenster_mit_titelleiste_sind_kein_vollbild() {
        assert!(maximized_with_title_bar(true, 0x15C7_0000), "maximiertes Claude");
        assert!(!maximized_with_title_bar(false, 0x9600_0000), "Cyberpunk im Vollbild (WS_POPUP)");
        assert!(!maximized_with_title_bar(true, 0x9600_0000), "randlos, aber als maximiert markiert");
        assert!(!maximized_with_title_bar(false, 0x14CF_0000), "normales Fenster, nicht maximiert");
    }

    #[test]
    fn eigener_prozess_lebt_und_hat_einen_namen() {
        let own = std::process::id();
        assert!(alive(own));
        assert!(exe_name(own).ends_with(".exe"), "{}", exe_name(own));
        // Eine PID, die es nicht gibt (PIDs sind Vielfache von 4).
        assert!(!alive(0x7fff_fff1));
    }
}

