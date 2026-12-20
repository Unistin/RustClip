//! Kleine Windows-Helfer: Kindprozesse ans Programm binden, Einzelinstanz, Uhrzeit.

use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::os::windows::process::{ChildExt, CommandExt};
use std::process::{Child, Command};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_CANCELLED, GetLastError, HANDLE, HWND, LPARAM, SYSTEMTIME,
};
use windows_sys::core::BOOL;
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows_sys::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAndIoAccountingInformation, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateMutexW, GetCurrentThreadId, ResumeThread,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput};
use windows_sys::Win32::UI::Shell::{
    FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOF_WANTNUKEWARNING, SHFILEOPSTRUCTW,
    SHFileOperationW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumThreadWindows, GW_OWNER, GWL_STYLE, GetWindow, GetWindowLongPtrW, IsWindowVisible, MB_ICONINFORMATION, MB_OK, MessageBoxW,
    WS_CAPTION,
};

/// Job-Objekt mit KILL_ON_JOB_CLOSE: Stürzt RustClip ab oder wird es beendet,
/// beendet Windows automatisch auch alle FFmpeg-Prozesse. So bleibt nie ein
/// verwaister Aufnahmeprozess im Hintergrund hängen.
struct Job(isize);

static JOB: OnceLock<Option<Job>> = OnceLock::new();

fn job_handle() -> Option<HANDLE> {
    JOB.get_or_init(|| unsafe {
        let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if h.is_null() {
            return None;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            h,
            JobObjectExtendedLimitInformation,
            &info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok == 0 {
            CloseHandle(h);
            return None;
        }
        Some(Job(h as isize))
    })
    .as_ref()
    .map(|j| j.0 as HANDLE)
}

pub fn bind_to_app_lifetime(child: &Child) {
    if let Some(job) = job_handle() {
        unsafe {
            AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE);
        }
    }
}

/// Ein eigenes Job-Objekt für einen Prozess und alles, was er selbst startet (siehe [`spawn_tree`]).
pub struct ProcessTree(isize);

impl ProcessTree {
    /// Wie viele Bytes alle Prozesse des Baums bisher gelesen haben (auch die schon beendeten).
    pub fn read_bytes(&self) -> Option<u64> {
        let mut info = JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION::default();
        let ok = unsafe {
            QueryInformationJobObject(
                self.0 as HANDLE,
                JobObjectBasicAndIoAccountingInformation,
                &mut info as *mut JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION as *mut core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        } != 0;
        ok.then_some(info.IoInfo.ReadTransferCount)
    }

    /// Beendet alle Prozesse des Baums.
    pub fn kill(&self) {
        unsafe {
            TerminateJobObject(self.0 as HANDLE, 1);
        }
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0 as HANDLE);
        }
    }
}

/// Startet `cmd` ohne Fenster, mit `low_priority` unter normaler Priorität (läuft nebenbei ein
/// Spiel, bleibt es flüssig). Der Prozess endet mit RustClip ([`bind_to_app_lifetime`]) und läuft
/// in einem eigenen Job ([`ProcessTree`]), zu dem auch alles gehört, was er selbst startet: Ist
/// ffmpeg.exe nur ein Starter (etwa von Scoop oder Chocolatey), läuft das echte FFmpeg als sein
/// Kind. Damit es keinem der beiden Jobs entkommt, startet der Prozess angehalten und läuft erst
/// los, wenn er in beiden ist. Ohne eigenen Job (älteres Windows) ist der Baum `None`.
pub fn spawn_tree(cmd: &mut Command, low_priority: bool) -> std::io::Result<(Child, Option<ProcessTree>)> {
    let priority = if low_priority { BELOW_NORMAL_PRIORITY_CLASS } else { 0 };
    let mut child = cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED | priority).spawn()?;
    // Erst in RustClips Job, dann in den eigenen: Ein Prozess, der schon in einem Job ist, kommt
    // nur in einen leeren dazu, der dann unter dem ersten hängt (verschachtelte Jobs).
    bind_to_app_lifetime(&child);
    let tree = unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            None
        } else if AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) == 0 {
            CloseHandle(job);
            None
        } else {
            Some(ProcessTree(job as isize))
        }
    };
    // Jetzt laufen lassen. Angehalten gestartet hat der Prozess nur seinen Haupt-Thread, und den
    // kennt `Child` schon (kein Suchen in allen Threads des Systems, das kostete je Start ~40 ms).
    if unsafe { ResumeThread(child.main_thread_handle().as_raw_handle() as HANDLE) } == u32::MAX {
        let _ = child.kill();
        let _ = child.wait();
        return Err(std::io::Error::other("Fortsetzen ging nicht"));
    }
    Ok((child, tree))
}

/// Das Hauptfenster von RustClip: das sichtbare Fenster mit Titelleiste und ohne Besitzer, das der
/// aufrufende Thread angelegt hat (also im Fenster-Thread aufrufen). 0, wenn es keins gibt.
pub fn main_window() -> isize {
    unsafe extern "system" fn pick(h: HWND, found: LPARAM) -> BOOL {
        unsafe {
            let style = GetWindowLongPtrW(h, GWL_STYLE) as u32;
            if IsWindowVisible(h) != 0 && GetWindow(h, GW_OWNER).is_null() && style & WS_CAPTION == WS_CAPTION {
                *(found as *mut isize) = h as isize;
                return 0;
            }
        }
        1
    }
    let mut found: isize = 0;
    unsafe {
        EnumThreadWindows(GetCurrentThreadId(), Some(pick), &mut found as *mut isize as LPARAM);
    }
    found
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Griff auf den Mutex, an dem eine zweite Instanz erkennt, dass RustClip schon läuft (0: keiner).
static INSTANCE: AtomicUsize = AtomicUsize::new(0);

/// true, wenn dies die einzige laufende RustClip-Instanz ist. Endet gerade eine andere (ihr
/// Fenster ist schon zu), wird bis zu `wait` auf sie gewartet.
pub fn single_instance(wait: Duration) -> bool {
    let name = wide("Local\\RustClip.SingleInstance");
    let deadline = Instant::now() + wait;
    loop {
        unsafe {
            let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            let error = GetLastError();
            if h.is_null() {
                // "Zugriff verweigert" heißt: Den Mutex gibt es schon, angelegt von einer Instanz
                // mit anderen Rechten (z. B. als Administrator gestartet). Also läuft RustClip bereits.
                if error != ERROR_ACCESS_DENIED {
                    return true;
                }
            } else if error != ERROR_ALREADY_EXISTS {
                // Offen lassen, solange RustClip läuft (siehe release_single_instance).
                INSTANCE.store(h as usize, Ordering::SeqCst);
                return true;
            } else {
                // Er gehört einer anderen Instanz. Den eigenen Griff schließen, sonst hielte er
                // den Mutex am Leben, auch wenn die andere endet.
                CloseHandle(h);
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Gibt den Mutex frei, sobald das Fenster zu ist: Ein Neustart klappt dann sofort, auch wenn
/// RustClip noch kurz den letzten Ton ausklingen lässt.
pub fn release_single_instance() {
    let h = INSTANCE.swap(0, Ordering::SeqCst);
    if h != 0 {
        unsafe {
            CloseHandle(h as HANDLE);
        }
    }
}

/// Für den Selbsttest: Ausgaben in das Konsolenfenster schreiben, aus dem RustClip gestartet
/// wurde (die Release-Version hat sonst keine Konsole).
pub fn attach_parent_console() {
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

pub fn message_box(text: &str) {
    let text = wide(text);
    let title = wide("RustClip");
    unsafe {
        MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONINFORMATION);
    }
}

fn local_time() -> SYSTEMTIME {
    unsafe {
        let mut t: SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    }
}

/// Für Dateinamen: 2026-12-18_14-03-27
pub fn timestamp_for_filename() -> String {
    let t = local_time();
    format!(
        "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

/// Für das Logfile: 14:03:27.123
pub fn local_time_string() -> String {
    let t = local_time();
    format!("{:02}:{:02}:{:02}.{:03}", t.wHour, t.wMinute, t.wSecond, t.wMilliseconds)
}

/// Aktueller Anzeigemodus eines Bildschirms. `device` ist ein GDI-Gerätename wie
/// `\\.\DISPLAY2` (nullterminiert) oder null für den Hauptbildschirm.
fn display_mode(device: *const u16) -> Option<DEVMODEW> {
    unsafe {
        let mut dm: DEVMODEW = std::mem::zeroed();
        dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        (EnumDisplaySettingsW(device, ENUM_CURRENT_SETTINGS, &mut dm) != 0).then_some(dm)
    }
}

fn mode_size(dm: DEVMODEW) -> Option<(u32, u32)> {
    Some((dm.dmPelsWidth, dm.dmPelsHeight)).filter(|&(w, h)| w > 0 && h > 0)
}

/// Größe des Hauptbildschirms (Breite, Höhe) in echten Pixeln, unabhängig von der Windows-Skalierung.
pub fn primary_screen_size() -> Option<(u32, u32)> {
    display_mode(std::ptr::null()).and_then(mode_size)
}

/// Bildwiederholrate des Hauptbildschirms in Hz (z. B. 60, 144, 240).
pub fn primary_refresh_rate() -> Option<u32> {
    display_mode(std::ptr::null()).map(|dm| dm.dmDisplayFrequency).filter(|&hz| hz > 1)
}

/// Text aus einem Windows-Feld fester Länge, ohne die abschließende Null und alles danach.
fn until_nul(s: &[u16]) -> &[u16] {
    &s[..s.iter().position(|&c| c == 0).unwrap_or(s.len())]
}

/// Größe (Breite, Höhe) des Bildschirms Nr. `index` in echten Pixeln, gezählt wie FFmpegs
/// `ddagrab` (`output_idx`), soweit sich das mit GDI nachbilden lässt:
/// - 0 ist immer der Hauptbildschirm. ddagrab nimmt die erste DXGI-Grafikkarte, und das ist
///   die mit dem Hauptbildschirm; dort ist laut Microsoft der Hauptbildschirm der Ausgang 0.
/// - 1, 2, … sind die übrigen aktiven Bildschirme derselben Grafikkarte, in der Reihenfolge, in
///   der Windows sie meldet (`\\.\DISPLAY1`, `2`, …). Bildschirme an einer anderen Grafikkarte
///   erreicht ddagrab über `output_idx` nicht, sie zählen deshalb auch hier nicht mit.
///
/// Grenzen: Die Reihenfolge nach dem Hauptbildschirm legt DXGI nicht fest; sie folgt meist,
/// aber nicht garantiert der von Windows. Grafikkarten werden an Name und Hardware-Kennung
/// unterschieden, zwei baugleiche Karten hält diese Funktion also für eine. Bevorzugt Windows
/// für FFmpeg eine andere Grafikkarte (Grafikeinstellungen, Laptops mit zwei GPUs), kann DXGI
/// eine andere Karte zuerst melden. `None`, wenn es den Bildschirm so nicht gibt.
pub fn display_size(index: u32) -> Option<(u32, u32)> {
    use windows_sys::Win32::Graphics::Gdi::{
        DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_MIRRORING_DRIVER, DISPLAY_DEVICE_PRIMARY_DEVICE,
        DISPLAY_DEVICEW, EnumDisplayDevicesW,
    };
    if index == 0 {
        return primary_screen_size();
    }
    // Alle Bildschirme des Desktops (ohne Spiegel-Treiber) in der Reihenfolge, in der Windows sie meldet.
    let mut screens: Vec<DISPLAY_DEVICEW> = Vec::new();
    for dev in 0..64u32 {
        let mut dd = DISPLAY_DEVICEW { cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
        if unsafe { EnumDisplayDevicesW(std::ptr::null(), dev, &mut dd, 0) } == 0 {
            break;
        }
        let flags = dd.StateFlags;
        if flags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP != 0 && flags & DISPLAY_DEVICE_MIRRORING_DRIVER == 0 {
            screens.push(dd);
        }
    }
    let is_primary = |d: &DISPLAY_DEVICEW| d.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE != 0;
    let primary = *screens.iter().find(|d| is_primary(d))?;
    let same_card = |d: &DISPLAY_DEVICEW| {
        until_nul(&d.DeviceString) == until_nul(&primary.DeviceString)
            && until_nul(&d.DeviceID) == until_nul(&primary.DeviceID)
    };
    let dd = screens.iter().filter(|d| !is_primary(d) && same_card(d)).nth(index as usize - 1)?;
    display_mode(dd.DeviceName.as_ptr()).and_then(mode_size)
}

/// Name eines Desktops, z. B. „Default“ oder „Winlogon“.
fn desktop_name(desk: windows_sys::Win32::System::StationsAndDesktops::HDESK) -> Option<String> {
    use windows_sys::Win32::System::StationsAndDesktops::{GetUserObjectInformationW, UOI_NAME};
    let mut buf = [0u16; 256];
    let mut needed = 0u32;
    let size = std::mem::size_of_val(&buf) as u32;
    let ok = unsafe { GetUserObjectInformationW(desk, UOI_NAME, buf.as_mut_ptr().cast(), size, &mut needed) } != 0;
    ok.then(|| String::from_utf16_lossy(until_nul(&buf)))
}

/// Ist der normale Desktop gerade erreichbar? Während einer UAC-Abfrage, auf dem Sperrbildschirm
/// und bei der Anmeldung läuft der „sichere Desktop“. Dort kann kein Programm den Bildschirm
/// abgreifen, eine fehlschlagende Aufnahme ist dann also nicht die Schuld des Encoders.
/// Geprüft wird wie im Microsoft-Beispiel zur Desktop Duplication: Den sicheren Desktop darf ein
/// normales Programm nicht öffnen. Außerdem muss der Desktop, der gerade die Eingaben bekommt,
/// derselbe sein, auf dem RustClip und damit FFmpeg läuft; einen anderen sieht ddagrab nicht.
pub fn input_desktop_accessible() -> bool {
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_SWITCHDESKTOP, GetThreadDesktop, OpenInputDesktop,
    };
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    unsafe {
        let input = OpenInputDesktop(0, 0, DESKTOP_SWITCHDESKTOP);
        if input.is_null() {
            return false;
        }
        // Lässt sich ein Name nicht lesen, zählt nur, dass der Desktop offen war.
        let own = GetThreadDesktop(GetCurrentThreadId());
        let same = match (desktop_name(input), desktop_name(own)) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(&b),
            _ => true,
        };
        CloseDesktop(input);
        same
    }
}

/// Verschiebt eine Datei in den Papierkorb (lässt sich also wiederherstellen).
/// Geht das nicht (Netzlaufwerk, USB-Stick, Datei größer als der Papierkorb erlaubt), fragt
/// Windows, ob die Datei endgültig gelöscht werden soll (FOF_WANTNUKEWARNING; ohne das Flag
/// würde FOF_NOCONFIRMATION diese Frage stillschweigend mit „Ja“ beantworten). Sagt der Nutzer
/// „Nein“, bleibt die Datei liegen und das Ergebnis ist ein Fehler.
/// `owner` ([`main_window`], 0 für keins): Die Frage gehört zu diesem Fenster. Sie bleibt vor ihm
/// und sperrt es, solange sie offen ist; kommt das Fenster nach vorn, kommt sie mit. Läuft das
/// hier in einem Hilfs-Thread, zeichnet das Fenster währenddessen weiter.
pub fn move_to_recycle_bin(path: &Path, owner: isize) -> Result<(), String> {
    let mut from: Vec<u16> = path.as_os_str().encode_wide().collect();
    from.extend([0, 0]); // Liste mit doppelter Null am Ende
    let mut op = SHFILEOPSTRUCTW {
        hwnd: owner as HWND,
        wFunc: FO_DELETE,
        pFrom: from.as_ptr(),
        pTo: std::ptr::null(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING | FOF_NOERRORUI | FOF_SILENT) as u16,
        fAnyOperationsAborted: 0,
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: std::ptr::null(),
    };
    // Die Shell braucht COM. Im Fenster-Thread ist es schon eingerichtet (dann zählt das hier nur
    // mit), in einem Hilfs-Thread nicht.
    let com = unsafe { CoInitializeEx(std::ptr::null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32) };
    let code = unsafe { SHFileOperationW(&mut op) };
    if com >= 0 {
        unsafe { CoUninitialize() };
    }
    if code == ERROR_CANCELLED as i32 || (code == 0 && op.fAnyOperationsAborted != 0) {
        let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
        return Err(format!("{RECYCLE_CANCELLED}{name} wurde nicht gelöscht."));
    }
    if code != 0 || op.fAnyOperationsAborted != 0 {
        return Err(format!("Konnte {} nicht in den Papierkorb legen (Fehler {code:#x}).", path.display()));
    }
    Ok(())
}

/// So beginnt die Meldung von [`move_to_recycle_bin`], wenn der Nutzer die Nachfrage von Windows
/// abgelehnt hat.
const RECYCLE_CANCELLED: &str = "Abgebrochen: ";

/// Kam die Datei nicht in den Papierkorb, weil der Nutzer die Nachfrage von Windows abgelehnt hat
/// (siehe [`move_to_recycle_bin`])? Dann war es seine Wahl, kein Fehler.
pub fn recycle_cancelled(error: &str) -> bool {
    error.starts_with(RECYCLE_CANCELLED)
}

/// Nur für den Selbsttest: hält eine Taste (virtueller Tastencode) kurz gedrückt.
/// Kurz gedrückt halten, weil die Hotkeys den Tastenzustand alle 10 ms abfragen.
pub fn press_virtual_key(vk: u16) -> bool {
    let key = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: vk, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    };
    let size = std::mem::size_of::<INPUT>() as i32;
    let down = [key(0)];
    let up = [key(KEYEVENTF_KEYUP)];
    let ok_down = unsafe { SendInput(1, down.as_ptr(), size) } == 1;
    std::thread::sleep(std::time::Duration::from_millis(80));
    let ok_up = unsafe { SendInput(1, up.as_ptr(), size) } == 1;
    ok_down && ok_up
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bildschirm_nummern() {
        assert_eq!(until_nul(&[0x44, 0x45, 0, 0x46]), &[0x44, 0x45]);
        assert_eq!(until_nul(&[0x44, 0x45]), &[0x44, 0x45]);
        // Fragt nur die Anzeigemodi ab (ohne Bildschirm z. B. auf einem Server ist beides None).
        assert_eq!(display_size(0), primary_screen_size());
        assert_eq!(display_size(64), None);
        assert_eq!(display_size(u32::MAX), None);
    }
}
