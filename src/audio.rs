//! PC-Sound per WASAPI-Loopback (alles, was aus den Lautsprechern kommt) aufnehmen
//! und als 48 kHz Stereo float an FFmpeg weitergeben.
//!
//! Drei Dinge machen das knifflig:
//! 1. Wenn Windows nichts abspielt, liefert Loopback gar keine Daten. Diese Lücken
//!    füllen wir mit Stille, sonst würde der Ton gegenüber dem Bild "vorlaufen".
//! 2. Die Soundkarten-Uhr läuft minimal anders als die Systemuhr. Wir richten die Zahl
//!    der geschriebenen Samples deshalb laufend an der Systemuhr aus (wie das Bild).
//! 3. Nach Standby oder einem eingefrorenen Prozess fehlen auf einen Schlag Stunden. Die füllen
//!    wir nicht mit Stille auf (das wären Gigabytes), sondern lassen die Aufnahme neu starten.
//!
//! Nullpunkt für den Ton ist der Moment, in dem FFmpeg "Stream mapping:" ausgibt
//! (festgehalten vom stderr-Thread in recorder.rs): Ab da holt ddagrab Bilder.

use crate::config::AudioSource;
use crate::ffmpeg::AUDIO_RATE;
use crate::{gametarget, procaudio};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::collections::VecDeque;
use std::io::{self, Write};
use std::process::ChildStdin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const RATE: i64 = AUDIO_RATE as i64;
/// Bytes pro geschriebenem Frame (Stereo, 2 × f32).
const FRAME_BYTES: usize = 8;
/// Takt des Ton-Threads.
const TICK: Duration = Duration::from_millis(10);
/// Typische Verzögerung zwischen Abspielen und Ankunft im Loopback (~10 ms).
const LATENCY: i64 = RATE / 100;
/// Messunschärfe: Loopback liefert Pakete im ~10-ms-Takt, genauer kennen wir die Lage eines
/// Blocks nicht.
const PHASE_TOL: i64 = RATE / 100;
/// So lange keine Daten = kurze Pause. Danach wird schon eine kleine Abweichung mit Stille
/// ausgeglichen; in der Pause fällt das nicht auf.
const QUIET: i64 = RATE * 25 / 1000;
/// So lange keine Daten = Windows spielt gerade nichts ab -> mit Stille auffüllen.
const GAP_HOLD: i64 = RATE * 6 / 100;
/// Ton läuft dem Bild voraus: Das fällt schon ab ~45 ms auf, deshalb ab 30 ms korrigieren.
const EARLY_LIMIT: i64 = RATE * 3 / 100;
/// Ton hinkt hinterher: Das fällt erst ab ~125 ms auf, deshalb erst ab 80 ms korrigieren.
const LATE_LIMIT: i64 = RATE * 8 / 100;
/// Eine laufende Korrektur ist fertig, wenn die Abweichung wieder so klein ist (5 ms).
const SETTLE: i64 = RATE / 200;
/// Größerer Rückstand wird nicht aufgefüllt: Dann war der PC im Standby oder RustClip
/// eingefroren, und die Aufnahme startet mit neuem Nullpunkt neu.
const MAX_CATCH_UP: i64 = RATE * 5;
/// Stille wird in Häppchen von höchstens 100 ms aus diesem festen Null-Puffer geschrieben.
const SILENCE_CHUNK: usize = (RATE / 10) as usize;
static ZEROS: [u8; SILENCE_CHUNK * FRAME_BYTES] = [0; SILENCE_CHUNK * FRAME_BYTES];
/// Länge der weichen Übergänge an Schnitt- und Einfügestellen (5 ms).
const DECLICK: usize = (RATE / 200) as usize;
/// Arbeitspuffer nach ungewöhnlich großen Blöcken wieder auf diese Größe verkleinern.
const KEEP_SAMPLES: usize = 1 << 18;
const KEEP_BYTES: usize = 1 << 20;
/// Abstand zwischen zwei Versuchen, ein verlorenes Gerät wieder zu öffnen.
const RETRY_OPEN: Duration = Duration::from_secs(3);
/// Dauert das Öffnen länger, zeigen wir einen Hinweis (der Ton-Thread liefert so lange Stille).
const SLOW_OPEN: Duration = Duration::from_secs(10);
/// Aussetzer (Pufferüberläufe) höchstens so oft ins Log schreiben.
const XRUN_LOG_EVERY: Duration = Duration::from_secs(30);
/// „Nur das Spiel“: so oft nachsehen, welches Programm vorn ist.
const LOOK_EVERY: Duration = Duration::from_millis(250);
/// „Nur das Spiel“: Ließ sich so oft hintereinander kein Programm-Ton öffnen, ohne dass es je
/// klappte, kann dieser PC das nicht (älter als Windows 10 Version 2004): ganzer PC-Sound.
const PROCESS_TRIES: u32 = 3;

/// Mutex sperren, auch wenn ein anderer Thread dabei abgestürzt ist: Der Ton soll weiterlaufen.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Puffer zwischen dem Aufnahme-Callback (cpal-Thread) und dem Ton-Thread.
struct Shared {
    buf: VecDeque<f32>,
    channels: usize,
    rate: u32,
    /// Nummer des Streams, dessen Daten gerade zählen; Daten eines älteren werden verworfen.
    generation: u64,
    /// Nummer des zuletzt angeforderten Streams. Nur ein Geräte-Thread mit genau dieser Nummer
    /// darf einen Stream beginnen: Ein überholter, der erst spät fertig wird, schaltet so nicht
    /// den Ton des aktuellen Programms stumm.
    wanted: u64,
    /// Lücke im Datenstrom (neues Gerät, Überlauf): den nächsten Block neu ausrichten.
    discontinuity: bool,
    /// Vom Treiber gemeldete Überläufe seit dem letzten Abholen.
    xruns: u32,
    /// Vom aktuellen Stream kam noch kein Paket.
    fresh: bool,
}

impl Shared {
    fn new() -> Shared {
        Shared {
            buf: VecDeque::new(),
            channels: 2,
            rate: AUDIO_RATE,
            generation: 0,
            wanted: 0,
            discontinuity: false,
            xruns: 0,
            fresh: true,
        }
    }
}

/// Ein offenes Loopback-Gerät. Der cpal-Stream selbst lebt im Geräte-Thread, der ihn auch
/// geöffnet hat; fällt diese Struktur weg, schließt der Geräte-Thread ihn.
struct Capture {
    broken: Arc<AtomicBool>,
    _keep_open: mpsc::Sender<()>,
}

/// Ergebnis eines Öffnungsversuchs: Gerät und Name, oder eine Fehlermeldung.
type Opened = Result<(Capture, String), String>;

fn push_samples(
    shared: &Mutex<Shared>,
    generation: u64,
    xrun: &AtomicBool,
    samples: impl Iterator<Item = f32>,
    max_len: usize,
) {
    let mut s = lock(shared);
    if s.generation != generation {
        return; // Rest eines alten Streams
    }
    // Der Treiber meldet einen Überlauf direkt vor dem ersten Paket danach: Die Markierung
    // gehört also zu genau diesen Daten.
    if xrun.swap(false, Ordering::SeqCst) {
        s.discontinuity = true;
        // Das erste Paket nach dem Start markiert WASAPI fast immer als Lücke: kein echter
        // Aussetzer, also nicht zählen (sonst stünde bei jedem Start einer im Log).
        if !s.fresh {
            s.xruns = s.xruns.saturating_add(1);
        }
    }
    s.fresh = false;
    s.buf.extend(samples);
    if s.buf.len() > max_len {
        let excess = s.buf.len() - max_len;
        s.buf.drain(..excess);
        s.discontinuity = true;
    }
}

/// Ein neuer Stream wird angefordert: Gibt seine Nummer zurück. Der bisherige zählt ab sofort
/// nicht mehr, seine Reste werden verworfen.
fn request_stream(shared: &Mutex<Shared>) -> u64 {
    let mut s = lock(shared);
    s.wanted += 1;
    s.generation = s.wanted;
    s.buf.clear();
    s.discontinuity = true;
    s.wanted
}

/// Der Stream `ticket` beginnt: Format merken, Reste verwerfen. `None`, wenn inzwischen ein
/// anderer angefordert wurde (dann soll dieser Geräte-Thread aufgeben).
fn begin_stream(shared: &Mutex<Shared>, ticket: u64, channels: usize, rate: u32) -> Option<u64> {
    let mut s = lock(shared);
    if s.wanted != ticket {
        return None;
    }
    s.generation = ticket;
    s.fresh = true;
    s.buf.clear();
    s.channels = channels;
    s.rate = rate;
    s.discontinuity = true;
    Some(ticket)
}

/// Meldung, wenn ein Geräte-Thread überholt wurde (kommt beim Ton-Thread nie an).
const SUPERSEDED: &str = "überholt";

/// Öffnet das aktuelle Standard-Ausgabegerät im Loopback-Modus (läuft im Geräte-Thread).
fn open_loopback(shared: &Arc<Mutex<Shared>>, ticket: u64) -> Result<(cpal::Stream, Arc<AtomicBool>, String), String> {
    let host = cpal::default_host();
    let device = host.default_output_device().ok_or("kein Audio-Ausgabegerät gefunden")?;
    let supported = device.default_output_config().map_err(|e| e.to_string())?;
    let format = supported.sample_format();
    let mut config: cpal::StreamConfig = supported.config();
    let channels = config.channels as usize;
    let generation = begin_stream(shared, ticket, channels, config.sample_rate).ok_or(SUPERSEDED)?;
    let max_len = config.sample_rate as usize * channels * 5; // höchstens 5 s puffern
    let broken = Arc::new(AtomicBool::new(false));
    // Großzügiger WASAPI-Puffer (200 ms statt ~10 ms): Kommt der Aufnahme-Thread unter Last
    // kurz nicht dran, gehen keine Daten verloren. cpal reicht die Größe an
    // IAudioClient::Initialize weiter; die Callbacks kommen trotzdem im Gerätetakt.
    // Lehnt ein Gerät das ab, nehmen wir die Standardgröße.
    config.buffer_size = cpal::BufferSize::Fixed((config.sample_rate / 5).max(1));
    let stream = match build_stream(&device, config, format, shared, generation, max_len, &broken) {
        Ok(stream) => stream,
        Err(e) => {
            crate::log::log(&format!("Loopback mit 200-ms-Puffer nicht möglich ({e}), nehme Standardpuffer"));
            config.buffer_size = cpal::BufferSize::Default;
            build_stream(&device, config, format, shared, generation, max_len, &broken)?
        }
    };
    stream.play().map_err(|e| e.to_string())?;
    let name = device.description().map(|d| d.name().to_string()).unwrap_or_default();
    Ok((stream, broken, name))
}

fn build_stream(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    format: cpal::SampleFormat,
    shared: &Arc<Mutex<Shared>>,
    generation: u64,
    max_len: usize,
    broken: &Arc<AtomicBool>,
) -> Result<cpal::Stream, String> {
    let xrun = Arc::new(AtomicBool::new(false));
    let on_error = {
        let broken = broken.clone();
        let xrun = xrun.clone();
        move |e: cpal::Error| match e.kind() {
            // Überlauf: Daten fehlen, der nächste Block wird neu ausgerichtet. Gezählt und
            // geloggt wird im Ton-Thread; hier nur merken, dieser Callback läuft im Audio-Thread.
            cpal::ErrorKind::Xrun => xrun.store(true, Ordering::SeqCst),
            // Harmlos, der Stream läuft weiter (DeviceChanged meldet WASAPI ohnehin nie).
            cpal::ErrorKind::RealtimeDenied | cpal::ErrorKind::DeviceChanged => {}
            _ => {
                // Nur den ersten Fehler loggen: Ein kaputtes Gerät meldet sich sonst evtl. pro Paket.
                if !broken.swap(true, Ordering::SeqCst) {
                    crate::log::log(&format!("Loopback-Fehler: {e}"));
                }
            }
        }
    };
    let sh = shared.clone();
    let stream = match format {
        cpal::SampleFormat::F32 => device.build_input_stream::<f32, _, _>(
            config,
            move |data: &[f32], _: &cpal::InputCallbackInfo| {
                push_samples(&sh, generation, &xrun, data.iter().copied(), max_len)
            },
            on_error,
            None,
        ),
        cpal::SampleFormat::I16 => device.build_input_stream::<i16, _, _>(
            config,
            move |data: &[i16], _: &cpal::InputCallbackInfo| {
                push_samples(&sh, generation, &xrun, data.iter().map(|&v| v as f32 / 32_768.0), max_len)
            },
            on_error,
            None,
        ),
        cpal::SampleFormat::I32 => device.build_input_stream::<i32, _, _>(
            config,
            move |data: &[i32], _: &cpal::InputCallbackInfo| {
                push_samples(&sh, generation, &xrun, data.iter().map(|&v| v as f32 / 2_147_483_648.0), max_len)
            },
            on_error,
            None,
        ),
        other => return Err(format!("Audioformat {other:?} wird nicht unterstützt")),
    };
    stream.map_err(|e| e.to_string())
}

/// Öffnet das Gerät in einem eigenen Thread und hält es dort offen, bis die zurückgegebene
/// `Capture` fallen gelassen wird. So hält ein langsames oder hängendes Gerät (Bluetooth,
/// Audiodienst) nie den Ton-Thread auf, und der Stream wird im selben Thread geschlossen,
/// der ihn geöffnet hat (COM). `program`: nur den Ton dieses Prozesses (und seiner Kinder)
/// aufnehmen, sonst alles, was aus den Lautsprechern kommt.
fn open_in_background(shared: Arc<Mutex<Shared>>, program: Option<u32>) -> Result<Receiver<Opened>, String> {
    let (tx, rx) = mpsc::channel::<Opened>();
    let ticket = request_stream(&shared);
    thread::Builder::new()
        .name("audio-device".into())
        .spawn(move || match program {
            Some(pid) => run_program(&shared, ticket, pid, &tx),
            None => match open_loopback(&shared, ticket) {
                Ok((stream, broken, name)) => {
                    let (keep_open, closed) = mpsc::channel::<()>();
                    if tx.send(Ok((Capture { broken, _keep_open: keep_open }, name))).is_ok() {
                        // Kehrt zurück, sobald der Ton-Thread die Capture fallen lässt.
                        let _ = closed.recv();
                    }
                    drop(stream);
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                }
            },
        })
        .map_err(|e| e.to_string())?;
    Ok(rx)
}

/// Geräte-Thread für „Nur das Spiel“: öffnet den Ton des Prozesses `pid` und holt Pakete ab,
/// bis der Ton-Thread die `Capture` fallen lässt.
fn run_program(shared: &Arc<Mutex<Shared>>, ticket: u64, pid: u32, tx: &mpsc::Sender<Opened>) {
    let capture = match procaudio::open(pid) {
        Ok(capture) => capture,
        Err(e) => {
            let _ = tx.send(Err(e));
            return;
        }
    };
    let Some(generation) = begin_stream(shared, ticket, procaudio::CHANNELS, procaudio::RATE) else {
        return; // Der Ton-Thread will inzwischen ein anderes Programm.
    };
    let broken = Arc::new(AtomicBool::new(false));
    let (keep_open, closed) = mpsc::channel::<()>();
    let name = match gametarget::exe_name(pid) {
        exe if exe.is_empty() => format!("Programm {pid}"),
        exe => format!("{exe} (Prozess {pid})"),
    };
    if tx.send(Ok((Capture { broken: broken.clone(), _keep_open: keep_open }, name))).is_err() {
        return; // Der Ton-Thread will inzwischen ein anderes Programm.
    }
    let xrun = AtomicBool::new(false);
    let max_len = procaudio::RATE as usize * procaudio::CHANNELS * 5; // höchstens 5 s puffern
    let result = capture.run(&closed, |packet| {
        if packet.discontinuity {
            xrun.store(true, Ordering::SeqCst);
        }
        match packet.samples {
            Some(s) => push_samples(shared, generation, &xrun, s.iter().map(|&v| v as f32 / 32_768.0), max_len),
            // Stille gehört zum Takt: als Nullen weitergeben, nicht weglassen.
            None => push_samples(
                shared,
                generation,
                &xrun,
                std::iter::repeat_n(0.0, packet.frames * procaudio::CHANNELS),
                max_len,
            ),
        }
    });
    if let Err(e) = result {
        crate::log::log(&format!("Spielton-Fehler: {e}"));
        broken.store(true, Ordering::SeqCst);
    }
}

/// Weicher Begrenzer: bis 0,9 unverändert, darüber tanh-förmig gegen 1,0 statt hart zu kappen.
fn soft_limit(x: f32) -> f32 {
    const KNEE: f32 = 0.9;
    let a = x.abs();
    if a <= KNEE { x } else { (KNEE + (1.0 - KNEE) * ((a - KNEE) / (1.0 - KNEE)).tanh()).copysign(x) }
}

/// Mischt einen Frame mit beliebig vielen Kanälen auf Stereo herunter.
fn downmix(f: &[f32]) -> [f32; 2] {
    const K: f32 = std::f32::consts::FRAC_1_SQRT_2;
    match f.len() {
        // Mono und Stereo bleiben unverändert. Nur Werte über Vollaussteuerung werden auf
        // ±1 begrenzt, so wie es die Soundkarte beim Abspielen auch tut.
        1 => {
            let m = f[0].clamp(-1.0, 1.0);
            [m, m]
        }
        2 => [f[0].clamp(-1.0, 1.0), f[1].clamp(-1.0, 1.0)],
        4 => [soft_limit(f[0] + K * f[2]), soft_limit(f[1] + K * f[3])], // Quadro: FL FR BL BR
        n => {
            // 5.1 / 7.1: FL FR FC LFE (BL BR) (SL SR); LFE wird weggelassen.
            let c = K * f[2];
            let (mut l, mut r) = (f[0] + c, f[1] + c);
            let mut gain = 1.0;
            if n >= 6 {
                l += K * f[4];
                r += K * f[5];
                // Teilweise normalisieren: Durch (1+K) statt durch die Summe aller Faktoren
                // (1+2K bzw. 1+3K). Sonst würde jeder normale Inhalt 7,7 dB (5.1) bzw. 9,9 dB
                // (7.1) leiser, obwohl volle Pegel auf drei Kanälen gleichzeitig selten sind.
                // Was dann noch übersteuert, fängt der weiche Begrenzer ab.
                gain = 1.0 / (1.0 + K);
            }
            if n >= 8 {
                l += K * f[6];
                r += K * f[7];
            }
            [soft_limit(l * gain), soft_limit(r * gain)]
        }
    }
}

/// Einfacher linearer Resampler auf 48 kHz (die meisten Geräte laufen ohnehin mit 48 kHz).
struct Resampler {
    rate: u32,
    step: f64,
    pos: f64,
    prev: [f32; 2],
}

impl Resampler {
    fn new(rate: u32) -> Self {
        Resampler { rate, step: rate as f64 / AUDIO_RATE as f64, pos: 0.0, prev: [0.0; 2] }
    }

    /// `raw`: verschachtelte Samples mit `ch` Kanälen -> hängt Stereo-48k an `out` an.
    fn process(&mut self, raw: &[f32], ch: usize, out: &mut Vec<f32>) {
        if ch == 0 || self.step <= 0.0 {
            return;
        }
        let n = raw.len() / ch;
        if n == 0 {
            return;
        }
        let frame = |i: usize| downmix(&raw[i * ch..(i + 1) * ch]);
        if self.rate == AUDIO_RATE {
            for i in 0..n {
                out.extend_from_slice(&frame(i));
            }
            return;
        }
        // Virtuelle Folge: Index 0 = letzter Frame des vorigen Blocks, Index k = frame(k-1).
        while self.pos < n as f64 {
            let i = self.pos as usize;
            let t = (self.pos - i as f64) as f32;
            let a = if i == 0 { self.prev } else { frame(i - 1) };
            let b = frame(i);
            out.push(a[0] + (b[0] - a[0]) * t);
            out.push(a[1] + (b[1] - a[1]) * t);
            self.pos += self.step;
        }
        self.pos -= n as f64;
        self.prev = frame(n - 1);
    }
}

/// Was mit dem Block eines Takts passiert.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Plan {
    /// Erst `pad` Frames Stille schreiben, dann den Block ohne seine ersten `drop` Frames.
    Write { pad: i64, drop: i64 },
    /// So weit hinter der Uhr (Standby, eingefrorener Prozess), dass neu gestartet werden muss.
    Restart { behind: i64 },
}

/// Hält den Ton an der Systemuhr ausgerichtet. Alle Werte in Frames (48 kHz).
struct Aligner {
    /// Nach Start, Pause oder Lücke im Datenstrom: den nächsten Block genau ausrichten.
    in_gap: bool,
    /// Eine Korrektur für zu späten Ton läuft (über mehrere Blöcke, bis wieder ~0).
    correcting: bool,
    /// Soll-Position beim letzten Block mit Daten.
    last_data: i64,
}

impl Aligner {
    fn new() -> Aligner {
        // Am Anfang wie nach einer Stille-Pause ausrichten.
        Aligner { in_gap: true, correcting: false, last_data: 0 }
    }

    /// `now`: Soll-Position jetzt (seit dem Nullpunkt, abzüglich Loopback-Verzögerung),
    /// `produced`: bisher geschrieben, `frames`: Länge des neuen Blocks,
    /// `realign`: der Datenstrom hatte eine Lücke (Überlauf, neues Gerät).
    fn plan(&mut self, now: i64, produced: i64, frames: i64, realign: bool) -> Plan {
        if realign {
            self.in_gap = true;
        }
        if frames <= 0 {
            let behind = now - produced;
            if behind > MAX_CATCH_UP {
                return Plan::Restart { behind };
            }
            if !self.in_gap && now - self.last_data < GAP_HOLD {
                return Plan::Write { pad: 0, drop: 0 }; // nur ein Paket verspätet
            }
            // Windows spielt nichts ab: mit Stille bis "jetzt" auffüllen. Lief der Ton zu spät,
            // wird so lange nichts geschrieben, bis die Uhr ihn eingeholt hat.
            self.in_gap = true;
            self.correcting = false;
            return Plan::Write { pad: behind.max(0), drop: 0 };
        }
        let quiet_for = now - self.last_data;
        self.last_data = now;
        // Abstand zwischen der Stelle, an die der Block laut Uhr gehört, und der Schreibposition:
        // > 0 heißt, der Ton käme zu früh; < 0 zu spät.
        let diff = (now - frames) - produced;
        if diff > MAX_CATCH_UP {
            return Plan::Restart { behind: diff };
        }
        let resync = std::mem::take(&mut self.in_gap);
        // Zu früh: sofort mit Stille zurechtrücken. Nach einer Lücke oder kurzen Pause schon bei
        // kleiner Abweichung (dort fällt die Stille nicht auf), sonst erst ab EARLY_LIMIT.
        let early_limit = if resync {
            0
        } else if quiet_for >= QUIET {
            PHASE_TOL
        } else {
            EARLY_LIMIT
        };
        if diff > early_limit {
            self.correcting = false;
            return Plan::Write { pad: diff, drop: 0 };
        }
        // Zu spät: Ab LATE_LIMIT Frames verwerfen, und zwar über mehrere Blöcke hinweg, bis die
        // Abweichung wieder bei ~0 ist. Kleinere Verspätungen sind harmlos (auch den Anfang eines
        // Geräuschs nach einer Pause schneiden wir deshalb nicht ab).
        if diff < -LATE_LIMIT {
            self.correcting = true;
        }
        if self.correcting {
            let drop = (-diff).clamp(0, frames);
            if diff + drop >= -SETTLE {
                self.correcting = false;
            }
            return Plan::Write { pad: 0, drop };
        }
        Plan::Write { pad: 0, drop: 0 }
    }
}

/// Macht den Übergang vom zuletzt geschriebenen Frame `last` zum Blockanfang weich: Über
/// DECLICK Frames wird linear von `last` auf den neuen Block übergeblendet, statt dass der
/// Sprung als Knacken hörbar ist. Als Mischung zweier Werte innerhalb ±1 kann das Ergebnis nie
/// über Vollaussteuerung gehen (ein aufaddierter Ausgleich des Sprungs könnte das bei lautem Ton).
fn declick(samples: &mut [f32], last: [f32; 2]) {
    let n = (samples.len() / 2).min(DECLICK);
    for i in 0..n {
        let g = (i + 1) as f32 / (n + 1) as f32;
        samples[2 * i] = last[0] + (samples[2 * i] - last[0]) * g;
        samples[2 * i + 1] = last[1] + (samples[2 * i + 1] - last[1]) * g;
    }
}

/// Schreibt Stereo-Frames (48 kHz, f32le) in FFmpegs stdin und zählt mit.
struct Output<W: Write> {
    sink: W,
    /// Bisher geschriebene Frames.
    produced: i64,
    /// Zuletzt geschriebener Frame, für weiche Übergänge.
    last: [f32; 2],
    /// Den nächsten Block weich anschließen (nach Schnitt, Stille oder Gerätewechsel).
    smooth_next: bool,
    bytes: Vec<u8>,
}

impl<W: Write> Output<W> {
    fn new(sink: W) -> Self {
        Output { sink, produced: 0, last: [0.0; 2], smooth_next: false, bytes: Vec::new() }
    }

    /// `frames` Frames Stille: erst kurz vom letzten Wert ausblenden, dann Nullen in Häppchen
    /// aus einem festen Puffer. Es liegen nie mehr als 100 ms Stille im Speicher.
    fn silence(&mut self, frames: i64) -> io::Result<()> {
        let mut left = frames.max(0) as usize;
        if left == 0 {
            return Ok(());
        }
        self.smooth_next = true;
        if self.last != [0.0; 2] {
            let n = left.min(DECLICK);
            self.bytes.clear();
            for i in 0..n {
                let g = (n - 1 - i) as f32 / n as f32;
                for v in self.last {
                    self.bytes.extend_from_slice(&(v * g).to_le_bytes());
                }
            }
            self.sink.write_all(&self.bytes)?;
            self.produced += n as i64;
            left -= n;
            self.last = [0.0; 2];
        }
        while left > 0 {
            let n = left.min(SILENCE_CHUNK);
            self.sink.write_all(&ZEROS[..n * FRAME_BYTES])?;
            self.produced += n as i64;
            left -= n;
        }
        Ok(())
    }

    /// Schreibt einen Block echter Daten (verschachteltes Stereo). `smooth`: Davor wurde
    /// geschnitten oder der Datenstrom hatte eine Lücke.
    fn block(&mut self, samples: &mut [f32], smooth: bool) -> io::Result<()> {
        self.smooth_next |= smooth;
        let whole = samples.len() / 2 * 2;
        let samples = &mut samples[..whole];
        if samples.is_empty() {
            return Ok(());
        }
        if self.smooth_next {
            declick(samples, self.last);
            self.smooth_next = false;
        }
        self.bytes.clear();
        self.bytes.reserve(samples.len() * 4);
        for s in samples.iter() {
            self.bytes.extend_from_slice(&s.to_le_bytes());
        }
        self.sink.write_all(&self.bytes)?;
        self.produced += (samples.len() / 2) as i64;
        self.last = [samples[samples.len() - 2], samples[samples.len() - 1]];
        Ok(())
    }

    /// Nach einem ungewöhnlich großen Block den Puffer nicht dauerhaft festhalten.
    fn trim(&mut self) {
        self.bytes.clear();
        self.bytes.shrink_to(KEEP_BYTES);
    }
}

/// "8 h", "15 min", "7 s": Länge einer Ton-Lücke für Meldungen.
fn describe_span(frames: i64) -> String {
    let secs = frames.max(0) / RATE;
    if secs >= 2 * 3600 {
        format!("{} h", (secs + 1800) / 3600)
    } else if secs >= 120 {
        format!("{} min", (secs + 30) / 60)
    } else {
        format!("{secs} s")
    }
}

/// Was der Ton-Thread pro Takt aus dem gemeinsamen Puffer holt.
struct Drained {
    channels: usize,
    rate: u32,
    realign: bool,
    xruns: u32,
}

/// Das Loopback-Gerät aus Sicht des Ton-Threads: öffnet im Hintergrund, öffnet nach Fehlern neu.
struct Source {
    shared: Arc<Mutex<Shared>>,
    capture: Option<Capture>,
    /// Laufender Öffnungsversuch und seit wann.
    opening: Option<(Receiver<Opened>, Instant)>,
    last_try: Option<Instant>,
    connected_before: bool,
    warned_slow: bool,
    last_error: Option<String>,
    /// Alles oder nur das Spiel. Wird zu `All`, wenn der PC „Nur das Spiel“ nicht kann.
    source: AudioSource,
    /// „Nur das Spiel“: welches Programm das Spiel ist (für die ganze Laufzeit gemerkt) ...
    tracker: &'static Mutex<gametarget::Tracker>,
    /// ... und dessen Ton gerade offen ist oder geöffnet wird.
    program: Option<u32>,
    next_look: Option<Instant>,
    /// Fehlschläge beim Öffnen eines Programm-Tons in Folge, und ob es je geklappt hat.
    program_failures: u32,
    program_worked: bool,
    /// Bleibender Hinweis (z. B. „Nur das Spiel“ geht hier nicht).
    note: Option<String>,
    /// Wer gerade vorn ist, und wer RustClip selbst ist (in Tests ersetzt).
    foreground: fn() -> Option<gametarget::Foreground>,
    own_pid: u32,
}

impl Source {
    fn new(source: AudioSource) -> Source {
        Source {
            shared: Arc::new(Mutex::new(Shared::new())),
            capture: None,
            opening: None,
            last_try: None,
            connected_before: false,
            warned_slow: false,
            last_error: None,
            source,
            tracker: &gametarget::TRACKER,
            program: None,
            next_look: None,
            program_failures: 0,
            program_worked: false,
            note: None,
            foreground: gametarget::foreground,
            own_pid: std::process::id(),
        }
    }

    /// „Nur das Spiel“: Ist ein anderes Programm das Spiel geworden, dessen Ton öffnen.
    fn follow_game(&mut self, status: &Mutex<Option<String>>) {
        if self.next_look.is_some_and(|t| t.elapsed() < LOOK_EVERY) {
            return;
        }
        self.next_look = Some(Instant::now());
        let fg = (self.foreground)();
        let want = lock(self.tracker).update(fg.as_ref(), self.own_pid, gametarget::alive);
        if want == self.program {
            return;
        }
        match want {
            Some(pid) => crate::log::log(&format!("Spielton von: {} (Prozess {pid})", gametarget::exe_name(pid))),
            None => crate::log::log("Spielton: kein Spiel mehr da, Ton ist still"),
        }
        self.program = want;
        // Altes Programm schließen (erledigt dessen Geräte-Thread), seine letzten Daten nicht
        // mehr annehmen, das neue sofort öffnen.
        self.capture = None;
        self.opening = None;
        request_stream(&self.shared);
        // Ein Fehler des vorigen Programms gilt nicht mehr.
        self.last_error = None;
        *lock(status) = self.note.clone();
        self.last_try = None;
        self.warned_slow = false;
    }

    /// „Nur das Spiel“ lässt sich nicht starten: ab jetzt der ganze PC-Sound.
    fn give_up_on_game(&mut self, e: &str, status: &Mutex<Option<String>>) {
        crate::log::log(&format!("Nur das Spiel geht hier nicht ({e}), nehme den ganzen PC-Sound"));
        let note = format!(
            "„Nur das Spiel“ ließ sich nicht starten ({e}; braucht Windows 10 Version 2004 oder neuer). \
             Es wird der ganze PC-Sound aufgenommen."
        );
        self.note = Some(note);
        *lock(status) = self.note.clone();
        self.source = AudioSource::All;
        self.program = None;
        self.capture = None;
        self.last_try = None;
    }

    /// Einmal pro Takt: Ergebnis eines laufenden Öffnens abholen, verlorenes Gerät neu öffnen.
    fn maintain(&mut self, status: &Mutex<Option<String>>) {
        if self.source == AudioSource::Game {
            self.follow_game(status);
        }
        let polled = match &self.opening {
            None => None,
            Some((rx, since)) => match rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => {
                    if !self.warned_slow && since.elapsed() >= SLOW_OPEN {
                        self.warned_slow = true;
                        crate::log::log("Loopback-Gerät reagiert nicht, es wird Stille aufgenommen");
                        *lock(status) =
                            Some("PC-Sound reagiert nicht (Audiodienst?). Es wird Stille aufgenommen.".into());
                    }
                    return;
                }
                Err(TryRecvError::Disconnected) => Some(Err("Audiogerät ließ sich nicht öffnen".to_string())),
            },
        };
        if let Some(result) = polled {
            self.opening = None;
            match result {
                Ok((capture, name)) => {
                    let how = if self.connected_before { "neu verbunden" } else { "von" };
                    crate::log::log(&format!("Loopback-Ton {how}: {name}"));
                    self.capture = Some(capture);
                    self.connected_before = true;
                    self.last_error = None;
                    if self.source == AudioSource::Game {
                        self.program_worked = true;
                        self.program_failures = 0;
                    }
                    *lock(status) = self.note.clone();
                }
                Err(e) if self.source == AudioSource::Game => {
                    // Neu versuchen bzw. dem nächsten Spiel folgen. Klappte es noch nie, kann der
                    // PC es vermutlich nicht: dann der ganze PC-Sound.
                    self.program_failures += 1;
                    if self.last_error.as_deref() != Some(e.as_str()) {
                        crate::log::log(&format!("Spielton nicht verfügbar: {e}"));
                    }
                    self.last_error = Some(e.clone());
                    *lock(status) = Some(format!("Spielton nicht verfügbar ({e}). Es wird Stille aufgenommen."));
                    if !self.program_worked && self.program_failures >= PROCESS_TRIES {
                        self.give_up_on_game(&e, status);
                    }
                }
                Err(e) => {
                    if self.last_error.as_deref() != Some(e.as_str()) {
                        crate::log::log(&format!("PC-Sound nicht verfügbar: {e}"));
                    }
                    let hint = if self.connected_before {
                        "Es wird Stille aufgenommen."
                    } else {
                        "Clips haben eine stille Tonspur."
                    };
                    *lock(status) = Some(format!("PC-Sound nicht verfügbar ({e}). {hint}"));
                    self.last_error = Some(e);
                }
            }
        }
        if self.opening.is_some() {
            return;
        }
        // Gerät weg (z. B. Headset abgesteckt)? Neues Standardgerät öffnen.
        let broken = self.capture.as_ref().is_none_or(|c| c.broken.load(Ordering::SeqCst));
        if !broken || self.last_try.is_some_and(|t| t.elapsed() < RETRY_OPEN) {
            return;
        }
        self.capture = None; // altes Gerät schließen (erledigt dessen Geräte-Thread)
        let program = match self.source {
            AudioSource::All => None,
            AudioSource::Game => match self.program {
                Some(pid) => Some(pid),
                // Noch kein Spiel da: nichts öffnen, der Ton-Thread schreibt Stille.
                None => return,
            },
        };
        self.last_try = Some(Instant::now());
        self.warned_slow = false;
        match open_in_background(self.shared.clone(), program) {
            Ok(rx) => self.opening = Some((rx, Instant::now())),
            Err(e) => *lock(status) = Some(format!("PC-Sound nicht verfügbar ({e}). Es wird Stille aufgenommen.")),
        }
    }

    /// Bisher Aufgenommenes verwerfen.
    fn discard(&self) {
        lock(&self.shared).buf.clear();
    }

    /// Holt alles Aufgenommene ab (hängt es an `raw` an).
    fn drain(&self, raw: &mut Vec<f32>) -> Drained {
        let mut s = lock(&self.shared);
        raw.extend(s.buf.drain(..));
        if s.buf.capacity() > KEEP_SAMPLES {
            s.buf.shrink_to(KEEP_SAMPLES);
        }
        let d = Drained { channels: s.channels, rate: s.rate, realign: s.discontinuity, xruns: s.xruns };
        s.discontinuity = false;
        s.xruns = 0;
        d
    }
}

/// Startet den Ton-Thread. Er wartet, bis FFmpeg wirklich aufnimmt (`origin` gesetzt), und
/// schreibt ab dann den PC-Sound in FFmpegs stdin. Muss die Aufnahme neu starten (Standby,
/// Absturz des Ton-Threads), setzt er `failure` und hört auf zu schreiben.
pub fn spawn_feeder(
    stdin: ChildStdin,
    source: AudioSource,
    origin: Arc<OnceLock<Instant>>,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<Option<String>>>,
    failure: Arc<OnceLock<String>>,
) -> Result<JoinHandle<()>, String> {
    thread::Builder::new()
        .name("audio-feeder".into())
        .spawn(move || {
            let run = std::panic::AssertUnwindSafe(|| feed(stdin, source, &origin, &stop, &status, &failure));
            if let Err(panic) = std::panic::catch_unwind(run) {
                // Ohne Ton-Thread bekäme FFmpeg EOF und liefe stumm weiter (das merkt sonst
                // niemand): lieber über poll_exit neu starten lassen. Erst die Markierung setzen,
                // dann loggen: Kam die Panik aus dem Log selbst, könnte das Loggen erneut abstürzen.
                let _ = failure.set("Ton-Thread ist abgestürzt, Aufnahme startet neu".into());
                let msg = panic
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_default();
                crate::log::log(&format!("Ton-Thread abgestürzt: {msg}"));
            }
        })
        .map_err(|e| format!("Ton-Thread konnte nicht gestartet werden: {e}"))
}

fn feed(
    stdin: ChildStdin,
    which: AudioSource,
    origin: &OnceLock<Instant>,
    stop: &AtomicBool,
    status: &Mutex<Option<String>>,
    failure: &OnceLock<String>,
) {
    // Das Gerät schon öffnen, während FFmpeg noch startet.
    let mut source = Source::new(which);
    source.maintain(status);

    // Ton von vor dem Aufnahmestart verwerfen, damit Bild und Ton gleich beginnen.
    let start = loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        if let Some(&t) = origin.get() {
            break t;
        }
        source.discard();
        source.maintain(status);
        thread::sleep(Duration::from_millis(2));
    };
    source.discard();

    let mut aligner = Aligner::new();
    let mut output = Output::new(stdin);
    let (mut ch, mut rate) = (0usize, 0u32);
    let mut resampler = Resampler::new(AUDIO_RATE);
    let mut raw: Vec<f32> = Vec::new();
    let mut block: Vec<f32> = Vec::new();
    let mut xruns_unlogged: u32 = 0;
    let mut xrun_logged: Option<Instant> = None;

    loop {
        thread::sleep(TICK);
        if stop.load(Ordering::SeqCst) {
            break;
        }
        source.maintain(status);

        raw.clear();
        raw.shrink_to(KEEP_SAMPLES);
        let d = source.drain(&mut raw);
        if d.channels != ch || d.rate != rate {
            ch = d.channels;
            rate = d.rate;
            resampler = Resampler::new(rate);
        }
        block.clear();
        block.shrink_to(KEEP_SAMPLES);
        resampler.process(&raw, ch, &mut block);
        let frames = (block.len() / 2) as i64;
        let now = (start.elapsed().as_secs_f64() * AUDIO_RATE as f64) as i64 - LATENCY;

        xruns_unlogged = xruns_unlogged.saturating_add(d.xruns);
        if xruns_unlogged > 0 && xrun_logged.is_none_or(|t| t.elapsed() >= XRUN_LOG_EVERY) {
            crate::log::log(&format!(
                "Loopback-Ton: {xruns_unlogged} Aussetzer (Pufferüberlauf), Ton wird neu ausgerichtet"
            ));
            xruns_unlogged = 0;
            xrun_logged = Some(Instant::now());
        }

        match aligner.plan(now, output.produced, frames, d.realign) {
            Plan::Restart { behind } => {
                let reason = format!("Ton-Lücke von {} (Standby?), Aufnahme startet neu", describe_span(behind));
                let _ = failure.set(reason.clone());
                crate::log::log(&reason);
                // Ab hier nichts mehr schreiben. stdin wird geschlossen, und der Supervisor
                // startet FFmpeg mit neuem Nullpunkt neu (Recorder::poll_exit meldet den Grund).
                return;
            }
            Plan::Write { pad, drop } => {
                let skip = drop.clamp(0, frames) as usize * 2;
                let written =
                    output.silence(pad).and_then(|()| output.block(&mut block[skip..], drop > 0 || d.realign));
                if written.is_err() {
                    break; // FFmpeg ist beendet
                }
            }
        }
        output.trim();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_passthrough_at_48k() {
        let mut r = Resampler::new(48_000);
        let mut out = Vec::new();
        r.process(&[0.1, 0.2, 0.3, 0.4], 2, &mut out);
        assert_eq!(out, vec![0.1, 0.2, 0.3, 0.4]);
    }

    #[test]
    fn resampler_44k1_produces_right_amount() {
        let mut r = Resampler::new(44_100);
        let mut out = Vec::new();
        let raw = vec![0.5f32; 44_100 * 2];
        for chunk in raw.chunks(441 * 2) {
            r.process(chunk, 2, &mut out);
        }
        let frames = out.len() / 2;
        assert!((frames as i64 - 48_000).abs() <= 2, "frames = {frames}");
    }

    #[test]
    fn resampler_ignores_zero_rate() {
        let mut r = Resampler::new(0);
        let mut out = Vec::new();
        r.process(&[0.1, 0.2], 2, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn downmix_51_keeps_center() {
        // Center mit K, teilweise normalisiert: K / (1 + K) ≈ 0,414
        let m = downmix(&[0.0, 0.0, 1.0, 0.0, 0.0, 0.0]);
        assert!((m[0] - 0.4142).abs() < 1e-3 && (m[1] - 0.4142).abs() < 1e-3, "{m:?}");
    }

    #[test]
    fn downmix_stereo_is_unchanged_within_full_scale() {
        for v in [-1.0f32, -0.95, -0.3, 0.0, 0.42, 0.9, 0.999, 1.0] {
            assert_eq!(downmix(&[v, -v]), [v, -v]);
            assert_eq!(downmix(&[v]), [v, v]);
        }
    }

    #[test]
    fn downmix_stereo_overs_are_limited_to_full_scale() {
        assert_eq!(downmix(&[1.7, -3.0]), [1.0, -1.0]);
    }

    #[test]
    fn downmix_51_partial_normalisation() {
        // Nur vorne links voll: 1 / (1 + K) ≈ 0,586 (-4,6 dB statt -7,7 dB bei voller Normalisierung)
        let m = downmix(&[1.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        assert!((m[0] - 0.5858).abs() < 1e-3, "{m:?}");
        assert_eq!(m[1], 0.0);
    }

    #[test]
    fn downmix_multichannel_never_exceeds_full_scale() {
        // Beispiel aus dem Review: 0,7 in FL, FC und BL ergab früher 1,69 und wurde hart gekappt.
        let loud51 = downmix(&[0.7, 0.0, 0.7, 0.0, 0.7, 0.0]);
        assert!(loud51[0] > 0.9 && loud51[0] < 1.0, "{loud51:?}");
        let full71 = downmix(&[1.0; 8]);
        let full51 = downmix(&[-1.0; 6]);
        let quad = downmix(&[1.0; 4]);
        for v in [full71[0], full71[1], full51[0], full51[1], quad[0], quad[1]] {
            assert!(v.abs() <= 1.0 && v.abs() > 0.95, "{v}");
        }
    }

    #[test]
    fn soft_limit_is_transparent_below_knee_and_smooth_above() {
        for i in 0..=90 {
            let x = i as f32 / 100.0;
            assert_eq!(soft_limit(x), x);
            assert_eq!(soft_limit(-x), -x);
        }
        // stetig am Knick, monoton steigend, nie über Vollaussteuerung
        assert!((soft_limit(0.9001) - 0.9001).abs() < 1e-4);
        let mut prev = 0.0f32;
        for i in 0..2000 {
            let x = i as f32 / 200.0;
            let y = soft_limit(x);
            assert!(y >= prev && y <= 1.0, "x = {x}, y = {y}");
            assert_eq!(soft_limit(-x), -y);
            prev = y;
        }
    }

    /// Ein Takt: Uhr läuft 10 ms weiter, `frames` kommen an; `produced` wird wie im Ton-Thread
    /// fortgeschrieben.
    fn tick(a: &mut Aligner, now: &mut i64, produced: &mut i64, frames: i64, realign: bool) -> Plan {
        *now += RATE / 100;
        let plan = a.plan(*now, *produced, frames, realign);
        if let Plan::Write { pad, drop } = plan {
            *produced += pad + frames - drop.clamp(0, frames);
        }
        plan
    }

    /// Ausgerichteter Zustand nach dem Start: Lücke bis zum ersten Block aufgefüllt.
    fn aligned() -> (Aligner, i64, i64) {
        let mut a = Aligner::new();
        let (mut now, mut produced) = (0, 0);
        assert_eq!(tick(&mut a, &mut now, &mut produced, 0, false), Plan::Write { pad: 480, drop: 0 });
        assert_eq!(tick(&mut a, &mut now, &mut produced, 480, false), Plan::Write { pad: 0, drop: 0 });
        assert_eq!(produced, now);
        (a, now, produced)
    }

    #[test]
    fn first_block_is_aligned_to_the_clock() {
        let mut a = Aligner::new();
        // Gerät liefert noch nichts: Stille bis "jetzt".
        assert_eq!(a.plan(300, 0, 0, false), Plan::Write { pad: 300, drop: 0 });
        // Erster Block gehört bei 1500 - 480 = 1020 hin, geschrieben wurde bis 300.
        assert_eq!(a.plan(1500, 300, 480, false), Plan::Write { pad: 720, drop: 0 });
        // Danach läuft alles ohne Eingriff.
        assert_eq!(a.plan(1980, 1500, 480, false), Plan::Write { pad: 0, drop: 0 });
    }

    #[test]
    fn steady_stream_with_jitter_is_left_alone() {
        let (mut a, mut now, mut produced) = aligned();
        for i in 0..1000 {
            // Pakete kommen mal doppelt, mal gar nicht (Takt und Gerät laufen nicht synchron).
            let frames = if i % 2 == 0 { 0 } else { 960 };
            assert_eq!(tick(&mut a, &mut now, &mut produced, frames, false), Plan::Write { pad: 0, drop: 0 });
        }
        assert_eq!(produced, now);
    }

    #[test]
    fn early_threshold_is_tighter_than_late_threshold() {
        // 31 ms zu früh: wird sofort mit Stille ausgeglichen.
        let (mut a, now, produced) = aligned();
        let diff = EARLY_LIMIT + 48;
        assert_eq!(a.plan(now + 480, produced - diff, 480, false), Plan::Write { pad: diff, drop: 0 });
        // 31 ms zu spät: harmlos, keine Korrektur.
        let (mut a, now, produced) = aligned();
        assert_eq!(a.plan(now + 480, produced + diff, 480, false), Plan::Write { pad: 0, drop: 0 });
        // 81 ms zu spät: wird korrigiert.
        let (mut a, now, produced) = aligned();
        let late = LATE_LIMIT + 48;
        assert_eq!(a.plan(now + 480, produced + late, 480, false), Plan::Write { pad: 0, drop: 480 });
    }

    #[test]
    fn late_correction_continues_until_back_near_zero() {
        let (mut a, mut now, mut produced) = aligned();
        produced += 4000; // Gerät lief schneller als die Systemuhr: 83 ms zu spät
        let mut dropped = 0;
        let mut blocks = 0;
        loop {
            match tick(&mut a, &mut now, &mut produced, 480, false) {
                Plan::Write { pad: 0, drop: 0 } => break,
                Plan::Write { pad: 0, drop } => {
                    dropped += drop;
                    blocks += 1;
                }
                other => panic!("unerwartet: {other:?}"),
            }
            assert!(blocks < 20, "Korrektur endet nicht");
        }
        // Ganze Blöcke verworfen, bis höchstens SETTLE (5 ms) Verspätung übrig ist.
        assert!(dropped > 4000 - SETTLE && dropped <= 4000, "dropped = {dropped}");
        assert_eq!(blocks, 8);
        assert!((produced - now).abs() <= SETTLE, "Abweichung {}", produced - now);
        // und bleibt dann in Ruhe
        assert_eq!(tick(&mut a, &mut now, &mut produced, 480, false), Plan::Write { pad: 0, drop: 0 });
    }

    #[test]
    fn single_missing_packet_inserts_no_silence() {
        let (mut a, mut now, mut produced) = aligned();
        for _ in 0..5 {
            assert_eq!(tick(&mut a, &mut now, &mut produced, 0, false), Plan::Write { pad: 0, drop: 0 });
            assert_eq!(tick(&mut a, &mut now, &mut produced, 960, false), Plan::Write { pad: 0, drop: 0 });
        }
    }

    #[test]
    fn pause_is_filled_with_silence_and_realigned() {
        let (mut a, mut now, mut produced) = aligned();
        let mut padded = 0;
        for _ in 0..50 {
            if let Plan::Write { pad, drop: 0 } = tick(&mut a, &mut now, &mut produced, 0, false) {
                padded += pad;
            }
        }
        // 500 ms Pause: komplett mit Stille gefüllt, in Häppchen pro Takt.
        assert_eq!(padded, 50 * 480);
        assert_eq!(produced, now);
        // Ton setzt wieder ein: genau an der richtigen Stelle.
        assert_eq!(tick(&mut a, &mut now, &mut produced, 240, false), Plan::Write { pad: 240, drop: 0 });
        assert_eq!(produced, now);
    }

    #[test]
    fn short_pause_realigns_with_small_threshold() {
        // 30 ms ohne Daten (unter GAP_HOLD): noch keine Stille, aber danach gleicht schon eine
        // kleine Abweichung aus.
        let (mut a, mut now, mut produced) = aligned();
        for _ in 0..3 {
            assert_eq!(tick(&mut a, &mut now, &mut produced, 0, false), Plan::Write { pad: 0, drop: 0 });
        }
        assert_eq!(tick(&mut a, &mut now, &mut produced, 480, false), Plan::Write { pad: 1440, drop: 0 });
        assert_eq!(produced, now);
    }

    #[test]
    fn xrun_realigns_next_block() {
        // Überlauf: 700 Frames gingen verloren (unter EARLY_LIMIT). Ohne Markierung bliebe der
        // Ton 15 ms zu früh, mit Markierung wird die Lücke aufgefüllt.
        let (mut a, now, produced) = aligned();
        assert_eq!(a.plan(now + 480, produced - 700, 480, false), Plan::Write { pad: 0, drop: 0 });
        let (mut a, now, produced) = aligned();
        assert_eq!(a.plan(now + 480, produced - 700, 480, true), Plan::Write { pad: 700, drop: 0 });
    }

    #[test]
    fn onset_after_gap_is_not_cut_unless_far_off() {
        let mut a = Aligner::new();
        assert_eq!(a.plan(10_000, 10_000, 0, false), Plan::Write { pad: 0, drop: 0 });
        // 30 ms zu spät nach einer Lücke: so lassen.
        assert_eq!(a.plan(10_480, 11_440, 480, false), Plan::Write { pad: 0, drop: 0 });
        let mut b = Aligner::new();
        assert_eq!(b.plan(10_000, 10_000, 0, false), Plan::Write { pad: 0, drop: 0 });
        // 100 ms zu spät: verwerfen.
        assert_eq!(b.plan(10_480, 14_800, 480, false), Plan::Write { pad: 0, drop: 480 });
    }

    #[test]
    fn standby_requests_restart_instead_of_padding() {
        let eight_hours = RATE * 3600 * 8;
        // Nichts kam an (Stream beim Standby verloren).
        let (mut a, now, produced) = aligned();
        assert_eq!(a.plan(now + eight_hours, produced, 0, false), Plan::Restart { behind: eight_hours });
        // Stream überlebte: Puffer voll (5 s), aber Stunden fehlen trotzdem.
        let (mut a, now, produced) = aligned();
        let frames = RATE * 5;
        assert_eq!(
            a.plan(now + eight_hours, produced, frames, false),
            Plan::Restart { behind: eight_hours - frames }
        );
        // Ein paar Sekunden Rückstand werden dagegen noch aufgefüllt.
        let (mut a, now, produced) = aligned();
        assert_eq!(a.plan(now + RATE * 3, produced, 0, false), Plan::Write { pad: RATE * 3, drop: 0 });
        assert_eq!(describe_span(eight_hours), "8 h");
    }

    #[test]
    fn first_packet_gap_of_a_new_stream_is_no_dropout() {
        let shared = Mutex::new(Shared::new());
        lock(&shared).generation = 1;
        let xrun = AtomicBool::new(true);
        push_samples(&shared, 1, &xrun, [0.1f32; 4].into_iter(), 100);
        {
            let s = lock(&shared);
            assert!(s.discontinuity, "neu ausrichten ja");
            assert_eq!(s.xruns, 0, "aber nicht als Aussetzer zählen");
        }
        // Ein späterer Überlauf zählt.
        xrun.store(true, Ordering::SeqCst);
        push_samples(&shared, 1, &xrun, [0.1f32; 4].into_iter(), 100);
        assert_eq!(lock(&shared).xruns, 1);
    }

    #[test]
    fn push_samples_marks_xruns_and_overflow_and_ignores_old_streams() {
        let shared = Mutex::new(Shared::new());
        lock(&shared).generation = 2;
        let xrun = AtomicBool::new(false);
        // Rest eines alten Streams: ignoriert.
        push_samples(&shared, 1, &xrun, [0.1f32; 4].into_iter(), 100);
        assert!(lock(&shared).buf.is_empty());
        // Normales Paket.
        push_samples(&shared, 2, &xrun, [0.1f32; 4].into_iter(), 100);
        {
            let s = lock(&shared);
            assert_eq!(s.buf.len(), 4);
            assert!(!s.discontinuity);
            assert_eq!(s.xruns, 0);
        }
        // Überlauf gemeldet: gehört zum nächsten Paket, wird gezählt und erzwingt Neuausrichtung.
        xrun.store(true, Ordering::SeqCst);
        push_samples(&shared, 2, &xrun, [0.2f32; 4].into_iter(), 100);
        {
            let s = lock(&shared);
            assert!(s.discontinuity);
            assert_eq!(s.xruns, 1);
        }
        assert!(!xrun.load(Ordering::SeqCst));
        // Puffer voll: Älteste Daten fallen weg, die Lücke wird markiert.
        lock(&shared).discontinuity = false;
        push_samples(&shared, 2, &xrun, std::iter::repeat_n(0.3f32, 200), 100);
        let s = lock(&shared);
        assert_eq!(s.buf.len(), 100);
        assert!(s.discontinuity);
        assert!(s.buf.iter().all(|&v| v == 0.3));
    }

    /// „Nur das Spiel“ von vorn bis hinten: Ist ein Programm vorn, öffnet der Ton-Thread dessen
    /// Ton, und es kommen laufend Daten (hier Stille: das Programm spielt nichts ab, es ist also
    /// nichts zu hören). Endet das Programm, wird der Ton geschlossen, und es kommt nichts mehr.
    #[test]
    fn nur_das_spiel_folgt_dem_programm_vorn() {
        use std::sync::atomic::AtomicU32;
        static FRONT: AtomicU32 = AtomicU32::new(0);
        fn front() -> Option<gametarget::Foreground> {
            let pid = FRONT.load(Ordering::SeqCst);
            (pid != 0).then(|| gametarget::Foreground { pid, exe: "spiel.exe".into(), fullscreen: true })
        }
        // Ein stilles Programm, das ein paar Sekunden läuft.
        // Ohne eigenes Konsolenfenster: Das würde sonst aufpoppen und einem Spiel den Fokus nehmen.
        let mut game = {
            use std::os::windows::process::CommandExt;
            std::process::Command::new("ping")
                .args(["-n", "30", "127.0.0.1"])
                .stdout(std::process::Stdio::null())
                .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                .spawn()
                .unwrap()
        };
        FRONT.store(game.id(), Ordering::SeqCst);
        let status = Mutex::new(None);
        let mut source = Source::new(AudioSource::Game);
        source.foreground = front;
        source.tracker = Box::leak(Box::new(Mutex::new(gametarget::Tracker::new())));
        let frames_within = |source: &mut Source, wait: Duration| {
            let (start, mut raw, mut frames) = (Instant::now(), Vec::new(), 0usize);
            while start.elapsed() < wait {
                source.maintain(&status);
                raw.clear();
                let d = source.drain(&mut raw);
                frames += raw.len() / d.channels.max(1);
                thread::sleep(TICK);
            }
            frames
        };
        let frames = frames_within(&mut source, Duration::from_secs(2));
        assert_eq!(source.program, Some(game.id()));
        assert!(source.capture.is_some(), "Ton des Programms nicht offen: {:?}", source.last_error);
        assert!(frames >= procaudio::RATE as usize / 2, "nur {frames} Frames in 2 s");
        assert_eq!(lock(&source.shared).channels, procaudio::CHANNELS);
        assert_eq!(*lock(&status), None, "kein Hinweis im Fenster");

        // Das Programm endet und nichts ist mehr vorn: Ton zu, keine Daten mehr.
        game.kill().unwrap();
        game.wait().unwrap();
        FRONT.store(0, Ordering::SeqCst);
        frames_within(&mut source, Duration::from_millis(600));
        assert_eq!(source.program, None);
        assert!(source.capture.is_none());
        assert_eq!(frames_within(&mut source, Duration::from_millis(300)), 0);
        assert_eq!(source.source, AudioSource::Game, "nicht auf den ganzen PC-Sound gewechselt");
    }

    /// Wechselt das Spiel (hier: keins mehr), zählen die letzten Daten des alten nicht mehr, und
    /// sein Fehler verschwindet aus dem Fenster.
    #[test]
    fn beim_wechsel_zaehlen_reste_und_fehler_des_alten_programms_nicht() {
        fn nothing() -> Option<gametarget::Foreground> {
            None
        }
        let status = Mutex::new(Some("Spielton nicht verfügbar (alt)".to_string()));
        let mut source = Source::new(AudioSource::Game);
        source.foreground = nothing;
        source.tracker = Box::leak(Box::new(Mutex::new(gametarget::Tracker::new())));
        source.program = Some(1234); // bisheriges Spiel, das es nicht mehr gibt
        let old = begin_stream(&source.shared, request_stream(&source.shared), 2, 48_000).unwrap();
        let xrun = AtomicBool::new(false);
        push_samples(&source.shared, old, &xrun, [0.5f32; 4].into_iter(), 100);
        source.follow_game(&status);
        assert_eq!(source.program, None);
        assert!(lock(&source.shared).buf.is_empty(), "Reste verworfen");
        push_samples(&source.shared, old, &xrun, [0.5f32; 4].into_iter(), 100);
        assert!(lock(&source.shared).buf.is_empty(), "späte Pakete des alten Programms verworfen");
        assert_eq!(*lock(&status), None, "alter Fehler weg");
    }

    /// Das Spiel wird über einen Neustart der Aufnahme hinweg gemerkt: Die neue Aufnahme nimmt
    /// das Vollbild-Spiel, auch wenn gerade Discord vorn ist.
    #[test]
    fn das_spiel_ueberlebt_einen_neustart_der_aufnahme() {
        use std::os::windows::process::CommandExt;
        use std::sync::atomic::AtomicU32;
        static GAME: AtomicU32 = AtomicU32::new(0);
        static DISCORD_FRONT: AtomicBool = AtomicBool::new(false);
        fn front() -> Option<gametarget::Foreground> {
            Some(if DISCORD_FRONT.load(Ordering::SeqCst) {
                gametarget::Foreground { pid: 4343, exe: "discord.exe".into(), fullscreen: false }
            } else {
                gametarget::Foreground { pid: GAME.load(Ordering::SeqCst), exe: "spiel.exe".into(), fullscreen: true }
            })
        }
        // Ein echtes, stilles Programm als Spiel (ohne Konsolenfenster).
        let mut game = std::process::Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .spawn()
            .unwrap();
        GAME.store(game.id(), Ordering::SeqCst);
        let tracker: &'static Mutex<gametarget::Tracker> = Box::leak(Box::new(Mutex::new(gametarget::Tracker::new())));
        let status = Mutex::new(None);
        let mut first = Source::new(AudioSource::Game);
        first.foreground = front;
        first.tracker = tracker;
        first.follow_game(&status);
        assert_eq!(first.program, Some(game.id()));
        drop(first);
        DISCORD_FRONT.store(true, Ordering::SeqCst);
        let mut second = Source::new(AudioSource::Game);
        second.foreground = front;
        second.tracker = tracker;
        second.follow_game(&status);
        let picked = second.program;
        drop(second);
        game.kill().unwrap();
        game.wait().unwrap();
        assert_eq!(picked, Some(game.id()), "das gemerkte Spiel, nicht Discord");
    }

    /// Ein Geräte-Thread, den der Ton-Thread schon aufgegeben hat (anderes Programm gewählt),
    /// wird erst spät fertig: Er darf den Stream des aktuellen Programms nicht ablösen.
    #[test]
    fn ein_ueberholter_geraete_thread_schaltet_den_aktuellen_ton_nicht_stumm() {
        let shared = Mutex::new(Shared::new());
        let old = request_stream(&shared); // Programm A angefordert ...
        let new = request_stream(&shared); // ... dann doch Programm B
        let current = begin_stream(&shared, new, 2, 48_000).expect("B beginnt");
        let xrun = AtomicBool::new(false);
        push_samples(&shared, current, &xrun, [0.5f32; 4].into_iter(), 100);
        // Jetzt wird A fertig: Es beginnt nichts, B läuft weiter.
        assert_eq!(begin_stream(&shared, old, 2, 48_000), None);
        push_samples(&shared, current, &xrun, [0.5f32; 4].into_iter(), 100);
        assert_eq!(lock(&shared).buf.len(), 8, "B kommt weiter an");
        // Wechsel weg von B: Dessen letzte Pakete zählen nicht mehr.
        request_stream(&shared);
        push_samples(&shared, current, &xrun, [0.5f32; 4].into_iter(), 100);
        assert!(lock(&shared).buf.is_empty());
    }

    #[test]
    fn drain_hands_over_flags_once() {
        let source = Source::new(AudioSource::All);
        {
            let mut s = lock(&source.shared);
            s.buf.extend([0.5f32; 6]);
            s.discontinuity = true;
            s.xruns = 2;
            s.channels = 6;
            s.rate = 44_100;
        }
        let mut raw = Vec::new();
        let d = source.drain(&mut raw);
        assert_eq!(raw.len(), 6);
        assert!(d.realign);
        assert_eq!((d.xruns, d.channels, d.rate), (2, 6, 44_100));
        let d = source.drain(&mut raw);
        assert!(!d.realign);
        assert_eq!(d.xruns, 0);
        assert_eq!(raw.len(), 6);
    }

    #[test]
    fn describe_span_is_readable() {
        assert_eq!(describe_span(RATE * 7), "7 s");
        assert_eq!(describe_span(RATE * 60 * 15), "15 min");
        assert_eq!(describe_span(RATE * 3600 * 8), "8 h");
        assert_eq!(describe_span(-5), "0 s");
    }

    /// Zählt nur mit, statt zu speichern.
    struct Counter {
        bytes: usize,
        biggest: usize,
        nonzero: bool,
    }

    impl Write for Counter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.bytes += buf.len();
            self.biggest = self.biggest.max(buf.len());
            self.nonzero |= buf.iter().any(|&b| b != 0);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn silence_is_written_in_small_chunks() {
        let mut out = Output::new(Counter { bytes: 0, biggest: 0, nonzero: false });
        out.silence(MAX_CATCH_UP).unwrap();
        assert_eq!(out.produced, MAX_CATCH_UP);
        assert_eq!(out.sink.bytes, MAX_CATCH_UP as usize * FRAME_BYTES);
        assert!(out.sink.biggest <= SILENCE_CHUNK * FRAME_BYTES);
        assert!(!out.sink.nonzero);
        assert!(out.bytes.capacity() <= DECLICK * FRAME_BYTES);
    }

    fn floats(bytes: &[u8]) -> Vec<f32> {
        bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()
    }

    #[test]
    fn silence_fades_out_from_last_sample() {
        let mut out = Output::new(Vec::<u8>::new());
        out.block(&mut [0.8, -0.8], false).unwrap();
        out.silence(1000).unwrap();
        assert_eq!(out.produced, 1001);
        let s = floats(&out.sink);
        assert_eq!(s.len(), 2 * 1001);
        // Erster Stille-Frame knapp unter dem letzten Wert, nach DECLICK Frames nur noch Nullen.
        assert!(s[2] > 0.75 && s[3] < -0.75, "{:?}", &s[..4]);
        assert!(s[2 * DECLICK..].iter().all(|&v| v == 0.0));
    }

    #[test]
    fn block_after_cut_is_declicked() {
        let mut out = Output::new(Vec::<u8>::new());
        out.block(&mut [0.5, 0.5], false).unwrap();
        let mut next = vec![-0.5f32; 2 * 1000];
        out.block(&mut next, true).unwrap();
        // Erster Frame fast beim letzten Wert, ab DECLICK wieder unverändert, dazwischen monoton.
        assert!(next[0] > 0.45, "{}", next[0]);
        assert_eq!(next[2 * DECLICK], -0.5);
        for i in 1..=DECLICK {
            assert!(next[2 * i] <= next[2 * (i - 1)]);
        }
        // Ohne Schnitt bleibt ein Block unverändert.
        let mut plain = vec![0.25f32; 20];
        out.block(&mut plain, false).unwrap();
        assert!(plain.iter().all(|&v| v == 0.25));
        assert_eq!(out.produced, 1 + 1000 + 10);
    }

    #[test]
    fn fully_dropped_block_still_smooths_the_next_one() {
        let mut out = Output::new(Vec::<u8>::new());
        out.block(&mut [0.5, 0.5], false).unwrap();
        out.block(&mut [], true).unwrap(); // ganzer Block verworfen
        let mut next = vec![-0.5f32; 600];
        out.block(&mut next, false).unwrap();
        assert!(next[0] > 0.45, "{}", next[0]);
    }

    #[test]
    fn declick_never_exceeds_full_scale() {
        // Schnitt in vollem Pegel: Der alte Block endete bei +1, der neue beginnt bei -1 (1 kHz).
        // Ein aufaddierter Ausgleich des Sprungs ergab hier Spitzen bis 2,8.
        let mut out = Output::new(Vec::<u8>::new());
        out.block(&mut [1.0, 1.0], false).unwrap();
        let tone = |i: usize| -(2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 48_000.0).cos();
        let mut next: Vec<f32> = (0..480).flat_map(|i| [tone(i), tone(i)]).collect();
        out.block(&mut next, true).unwrap();
        assert!(next.iter().all(|v| v.abs() <= 1.0), "Spitze {}", next.iter().fold(0.0f32, |m, v| m.max(v.abs())));
        // Weich: der erste Frame liegt nah am alten Wert, ab DECLICK ist der Block unverändert.
        assert!(next[0] > 0.99, "{}", next[0]);
        assert_eq!(next[2 * DECLICK], tone(DECLICK));
        // Einsatz nach Stille: wird eingeblendet statt verschoben.
        let mut out = Output::new(Vec::<u8>::new());
        out.silence(480).unwrap();
        let mut onset = vec![0.8f32; 2 * 480];
        out.block(&mut onset, false).unwrap();
        assert!(onset[0] > 0.0 && onset[0] < 0.01, "{}", onset[0]);
        for i in 1..=DECLICK {
            assert!(onset[2 * i] >= onset[2 * (i - 1)]);
        }
        assert_eq!(onset[2 * DECLICK], 0.8);
    }
}
