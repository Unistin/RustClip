//! Minimales Logfile (rustclip.log im Puffer-Ordner) zur Fehlersuche.
//!
//! Wächst das Log über 1 MB, wird es zu rustclip.old.log umbenannt (ein älteres .old.log fällt
//! dabei weg) und neu begonnen, beim Start ebenso wie im laufenden Betrieb. So bleibt der Platz
//! begrenzt, und das Ende der vorigen Sitzung ist zur Fehlersuche trotzdem noch da.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Ab dieser Größe wird das Log umbenannt und neu begonnen.
const MAX_BYTES: u64 = 1_000_000;

/// Das Logfile und seine Größe (im Speicher mitgezählt, nicht bei jeder Zeile nachgefragt).
struct LogFile {
    path: PathBuf,
    bytes: u64,
}

static LOG: OnceLock<Mutex<Option<LogFile>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<LogFile>> {
    LOG.get_or_init(|| Mutex::new(None))
}

/// rustclip.log -> rustclip.old.log
fn old_path(path: &Path) -> PathBuf {
    path.with_extension("old.log")
}

impl LogFile {
    fn open(path: PathBuf) -> LogFile {
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let mut file = LogFile { path, bytes };
        file.rotate_if_full();
        file
    }

    fn rotate_if_full(&mut self) {
        // Klappt das Umbenennen nicht (z. B. hält ein anderes Programm die Datei offen), wird
        // weiter angehängt und bei der nächsten Zeile erneut versucht.
        if self.bytes > MAX_BYTES && fs::rename(&self.path, old_path(&self.path)).is_ok() {
            self.bytes = 0;
        }
    }

    fn write(&mut self, line: &str) {
        self.rotate_if_full();
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&self.path) {
            if f.write_all(line.as_bytes()).is_ok() {
                self.bytes += line.len() as u64;
            }
        }
    }
}

/// Legt das Logfile fest. Ist ein altes Log schon über 1 MB, wird es vorher zu *.old.log.
pub fn init(path: PathBuf) {
    let file = LogFile::open(path);
    *slot().lock().unwrap() = Some(file);
}

pub fn log(msg: &str) {
    let mut guard = slot().lock().unwrap();
    let Some(file) = guard.as_mut() else { return };
    file.write(&format!("{} {}\n", crate::winutil::local_time_string(), msg));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_wird_ab_1_mb_umbenannt_statt_geloescht() {
        assert_eq!(old_path(Path::new(r"C:\x\rustclip.log")), PathBuf::from(r"C:\x\rustclip.old.log"));
        let dir = std::env::temp_dir().join(format!("rustclip_test_{}_log", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (path, old) = (dir.join("test.log"), dir.join("test.old.log"));

        // Ein kleines altes Log bleibt beim Start stehen, gezählt wird ab seiner Größe.
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, "alt\n").unwrap();
        let mut log = LogFile::open(path.clone());
        assert_eq!(log.bytes, 4);

        // Im laufenden Betrieb: Erst wenn 1 MB überschritten ist, kommt das Log nach .old.log.
        let block = format!("{}\n", "x".repeat(99_999));
        for _ in 0..10 {
            log.write(&block);
        }
        assert_eq!((log.bytes, fs::metadata(&path).unwrap().len()), (1_000_004, 1_000_004));
        assert!(!old.exists());
        log.write("neu\n");
        assert_eq!(fs::metadata(&old).unwrap().len(), 1_000_004);
        assert_eq!(fs::read_to_string(&path).unwrap(), "neu\n");
        assert_eq!(log.bytes, 4);

        // Beim Start: Ein Log über 1 MB wird umbenannt und ersetzt das vorige .old.log.
        fs::write(&path, vec![b'y'; 1_000_001]).unwrap();
        let mut log = LogFile::open(path.clone());
        assert_eq!(log.bytes, 0);
        assert!(!path.exists());
        assert_eq!(fs::metadata(&old).unwrap().len(), 1_000_001);
        log.write("erste Zeile\n");
        assert_eq!(fs::read_to_string(&path).unwrap(), "erste Zeile\n");
        let _ = fs::remove_dir_all(&dir);
    }
}
