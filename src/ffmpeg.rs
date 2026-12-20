//! Alles, was mit dem FFmpeg-Prozess zu tun hat: finden, Encoder testen,
//! Aufnahme-Argumente bauen und Clips ohne Neu-Kodierung zusammenfügen.
//!
//! Warum FFmpeg als Kindprozess? Bildschirmaufnahme (Desktop Duplication, `ddagrab`)
//! und Kodierung (NVENC/AMF/QSV) laufen dann komplett auf der Grafikkarte, die Bilder
//! kommen nie in den Arbeitsspeicher. Das ist der Trick, warum es "keine Leistung" braucht.

use crate::config::{EncoderChoice, SEGMENT_SECS};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};

/// Audio, das RustClip in FFmpeg einspeist: 48 kHz, Stereo, 32-bit float.
pub const AUDIO_RATE: u32 = 48_000;

/// Größte Bildbreite, die die H.264-Encoder der Grafikkarten (NVENC, AMF, QSV) annehmen.
pub const MAX_ENCODE_WIDTH: u32 = 4096;

/// Optionen, die der segment-Muxer jedem einzelnen Segment mitgibt (er startet für jedes
/// Segment einen frischen mpegts-Muxer). FFmpeg merkt sich nur das letzte
/// `-segment_format_options`, deshalb müssen alle Optionen in diesem einen Wert stehen.
/// - `flush_packets=1`: Jedes Bild sofort komplett auf die Platte schreiben. Sonst endet das
///   gerade laufende Segment mitten in einem Bild und der letzte Frame eines Clips ist kaputt.
/// - `mpegts_flags=+initial_discontinuity`: Jedes Segment zählt seine Pakete (continuity
///   counter) wieder ab 0. Beim Aneinanderhängen in `remux_clip` sieht FFmpeg deshalb an fast
///   jeder Segmentgrenze einen Zählersprung, markiert das letzte Bild davor als beschädigt und
///   `+discardcorrupt` wirft es weg: alle 2 Sekunden fehlt ein Bild (kleiner Ruckler). Mit dem
///   Flag trägt das erste Paket jedes Datenstroms die Markierung "Unterbrechung", der Sprung
///   ist dann erlaubt und es geht kein Bild mehr verloren.
pub(crate) const SEGMENT_FORMAT_OPTIONS: &str = "flush_packets=1:mpegts_flags=+initial_discontinuity";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoder {
    Nvenc,
    Amf,
    Qsv,
    X264,
}

impl Encoder {
    pub const PROBE_ORDER: [Encoder; 4] = [Encoder::Nvenc, Encoder::Amf, Encoder::Qsv, Encoder::X264];

    pub fn codec(self) -> &'static str {
        match self {
            Encoder::Nvenc => "h264_nvenc",
            Encoder::Amf => "h264_amf",
            Encoder::Qsv => "h264_qsv",
            Encoder::X264 => "libx264",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Encoder::Nvenc => "NVIDIA NVENC (GPU)",
            Encoder::Amf => "AMD AMF (GPU)",
            Encoder::Qsv => "Intel Quick Sync (GPU)",
            Encoder::X264 => "x264 (CPU)",
        }
    }

    /// `None` bedeutet "Automatisch".
    pub fn from_choice(choice: EncoderChoice) -> Option<Encoder> {
        match choice {
            EncoderChoice::Auto => None,
            EncoderChoice::Nvidia => Some(Encoder::Nvenc),
            EncoderChoice::Amd => Some(Encoder::Amf),
            EncoderChoice::Intel => Some(Encoder::Qsv),
            EncoderChoice::Cpu => Some(Encoder::X264),
        }
    }
}

/// Command ohne aufpoppendes Konsolenfenster.
pub fn command(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Sucht ffmpeg.exe: neben RustClip, in einem Unterordner `ffmpeg\bin`, im PATH und zuletzt
/// dort, wo `winget install Gyan.FFmpeg` es ablegt. Das findet FFmpeg auch dann, wenn es erst
/// installiert wurde, als RustClip schon lief (der neue PATH gilt nur für neu gestartete Programme).
pub fn find_ffmpeg() -> Option<PathBuf> {
    find_tool("ffmpeg.exe")
}

/// ffprobe.exe liegt normalerweise direkt neben ffmpeg.exe.
pub fn find_ffprobe(ffmpeg: &Path) -> Option<PathBuf> {
    let sibling = ffmpeg.with_file_name("ffprobe.exe");
    if sibling.is_file() { Some(sibling) } else { find_tool("ffprobe.exe") }
}

fn find_tool(name: &str) -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for candidate in [dir.join(name), dir.join("ffmpeg").join("bin").join(name)] {
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        if let Some(found) = std::env::split_paths(&path).map(|dir| dir.join(name)).find(|c| c.is_file()) {
            return Some(found);
        }
    }
    let local = std::env::var_os("LOCALAPPDATA")?;
    winget_candidates(Path::new(&local), name).into_iter().next()
}

/// Wo winget FFmpeg ablegt (unter %LOCALAPPDATA%): die Verknüpfungen in `Microsoft\WinGet\Links`
/// und die entpackten Pakete `Microsoft\WinGet\Packages\Gyan.FFmpeg*\<Version>\bin`, das zuletzt
/// installierte zuerst.
fn winget_candidates(local_app_data: &Path, name: &str) -> Vec<PathBuf> {
    let winget = local_app_data.join("Microsoft").join("WinGet");
    let mut found = Vec::new();
    let link = winget.join("Links").join(name);
    if link.is_file() {
        found.push(link);
    }
    let mut packaged: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for package in std::fs::read_dir(winget.join("Packages")).into_iter().flatten().flatten() {
        if !package.file_name().to_string_lossy().to_ascii_lowercase().starts_with("gyan.ffmpeg") {
            continue;
        }
        for version in std::fs::read_dir(package.path()).into_iter().flatten().flatten() {
            let exe = version.path().join("bin").join(name);
            if let Ok(meta) = std::fs::metadata(&exe) {
                if meta.is_file() {
                    packaged.push((meta.modified().unwrap_or(std::time::UNIX_EPOCH), exe));
                }
            }
        }
    }
    packaged.sort_by(|a, b| b.0.cmp(&a.0));
    found.extend(packaged.into_iter().map(|(_, exe)| exe));
    found
}

/// Führt einen Befehl mit Zeitlimit aus; true bei Erfolg.
fn run_with_timeout(mut cmd: Command, timeout: Duration) -> bool {
    let Ok(mut child) = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else {
        return false;
    };
    crate::winutil::bind_to_app_lifetime(&child);
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(30)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Prüft mit einem winzigen Test-Video, ob ein Encoder auf diesem PC wirklich läuft
/// (z. B. hat jeder FFmpeg-Build h264_amf, aber ohne AMD-Karte schlägt er fehl).
pub fn probe_encoder(ffmpeg: &Path, encoder: Encoder) -> bool {
    let mut cmd = command(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "color=c=black:s=640x360:r=30"])
        .args(["-frames:v", "5", "-c:v", encoder.codec(), "-f", "null", "-"]);
    run_with_timeout(cmd, Duration::from_secs(20))
}

/// Testet alle Encoder parallel und gibt die funktionierenden in Wunsch-Reihenfolge zurück.
pub fn detect_encoders(ffmpeg: &Path) -> Vec<Encoder> {
    let results: Vec<(Encoder, bool)> = std::thread::scope(|scope| {
        let handles: Vec<_> = Encoder::PROBE_ORDER
            .iter()
            .map(|&enc| scope.spawn(move || (enc, probe_encoder(ffmpeg, enc))))
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    results.into_iter().filter(|(_, ok)| *ok).map(|(enc, _)| enc).collect()
}

pub struct VideoParams {
    pub encoder: Encoder,
    pub fps: u32,
    pub kbps: u32,
    /// Auf höchstens diese Höhe verkleinern. Ein kleinerer Bildschirm wird nie vergrößert,
    /// aber schon `Some` kostet die Kopie der Bilder von der GPU in den Arbeitsspeicher.
    pub scale_to_height: Option<u32>,
    pub monitor: u32,
}

/// Argumente für den Dauer-Aufnahmeprozess. FFmpeg schreibt einen Ringpuffer aus
/// 2-Sekunden-Segmenten (seg_00000000.ts, seg_00000001.ts, ...) ins Arbeitsverzeichnis;
/// RustClip löscht laufend die alten Segmente.
pub fn recorder_args(v: &VideoParams, audio: bool) -> Vec<String> {
    recorder_args_for_graph(v, audio, &capture_graph(v))
}

/// Filtergraph für die Bildschirmaufnahme (lavfi-Eingang): ddagrab und, falls nötig,
/// Bild herunterladen und verkleinern.
fn capture_graph(v: &VideoParams) -> String {
    let mut graph = format!("ddagrab=output_idx={}:framerate={}:draw_mouse=1", v.monitor, v.fps);
    let cpu_frames = v.encoder == Encoder::X264 || v.scale_to_height.is_some();
    if cpu_frames {
        // Bild von der GPU holen (kostet etwas CPU). Nötig für x264 oder zum Verkleinern.
        graph.push_str(",hwdownload,format=bgra");
        if let Some(h) = v.scale_to_height {
            graph.push(',');
            graph.push_str(&scale_filter(h));
        }
        graph.push_str(if v.encoder == Encoder::X264 { ",format=yuv420p" } else { ",format=nv12" });
    } else if v.encoder == Encoder::Qsv {
        graph.push_str(",hwmap=derive_device=qsv,format=qsv");
    }
    // NVENC und AMF nehmen die D3D11-Texturen von ddagrab direkt: alles bleibt auf der GPU.
    graph
}

/// Verkleinert auf höchstens `max_height` Zeilen und höchstens `MAX_ENCODE_WIDTH` Spalten,
/// vergrößert aber nie: Ist der Bildschirm kleiner, bleibt seine Auflösung. Das Seitenverhältnis
/// bleibt erhalten, Breite und Höhe werden gerade (nötig für 4:2:0-Video).
/// Die Kommas in `min(...)` stehen in '...', sonst würde der Filtergraph dort den nächsten
/// Filter beginnen. Der Graph geht als ein einzelnes Argument ohne Shell an FFmpeg, die
/// Anführungszeichen wertet also nur FFmpegs Filtergraph-Parser aus.
fn scale_filter(max_height: u32) -> String {
    format!(
        "scale=w='min(iw,{MAX_ENCODE_WIDTH})':h='min(ih,{max_height})'\
         :force_original_aspect_ratio=decrease:force_divisible_by=2:flags=bilinear"
    )
}

/// Wie `recorder_args`, aber mit beliebigem lavfi-Filtergraph als Bildquelle.
fn recorder_args_for_graph(v: &VideoParams, audio: bool, graph: &str) -> Vec<String> {
    let gop = (v.fps * SEGMENT_SECS).to_string(); // ein Keyframe pro Segment
    let b = format!("{}k", v.kbps);
    let maxrate = format!("{}k", v.kbps * 3 / 2);
    let bufsize = format!("{}k", v.kbps * 2);

    let mut a: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| a.extend(items.iter().map(|s| s.to_string()));
    // -xerror: Fällt ein Eingang mit einem Fehler aus, beendet sich FFmpeg sofort mit Fehler.
    // Ohne -xerror behandelt FFmpeg den Fehler wie ein normales Ende dieses Eingangs. Verliert
    // ddagrab den Bildschirm (Benutzerkontensteuerung, Sperrbildschirm, Auflösungswechsel),
    // liefe FFmpeg dann mit dem Ton aus pipe:0 einfach weiter: keine neuen Segmente mehr, das
    // letzte wächst nur noch mit Ton, und niemand merkt es. Mit -xerror endet der Prozess,
    // poll_exit() meldet den Ausfall und die Aufnahme wird neu gestartet. Endet ein Eingang
    // dagegen ohne Fehler (EOF), hilft -xerror nicht: Das muss die Engine daran erkennen, dass
    // keine neuen Segmente mehr kommen.
    // Nur hier, nie beim Zusammenfügen (remux_clip): Dort würde -xerror jedes als beschädigt
    // markierte Eingangspaket zum Abbruch machen.
    push(&["-hide_banner", "-nostats", "-loglevel", "info", "-y", "-xerror"]);
    // -nofind_stream_info: ddagrab soll erst beim echten Aufnahmestart das erste Bild
    // holen, damit Bild und Ton denselben Startzeitpunkt haben.
    push(&["-nofind_stream_info", "-f", "lavfi", "-i", graph]);
    if audio {
        let rate = AUDIO_RATE.to_string();
        push(&["-nofind_stream_info", "-f", "f32le", "-ar", &rate, "-ch_layout", "stereo", "-i", "pipe:0"]);
    }
    push(&["-map", "0:v"]);
    if audio {
        push(&["-map", "1:a"]);
    }
    // -bf 0: keine B-Frames. Sonst kann ein Clip auf einem P-Frame enden, dessen B-Frames noch
    // nicht im gerade laufenden Segment stehen (NVENC wartet auf bis zu 2), und die letzten
    // 1-3 Bilder fehlen. x264 mit „ultrafast“ benutzt ohnehin keine B-Frames.
    match v.encoder {
        Encoder::Nvenc => push(&["-c:v", "h264_nvenc", "-preset", "p4", "-rc", "vbr", "-bf", "0"]),
        Encoder::Amf => push(&["-c:v", "h264_amf", "-quality", "balanced", "-rc", "vbr_peak", "-bf", "0"]),
        Encoder::Qsv => push(&["-c:v", "h264_qsv", "-preset", "faster", "-bf", "0"]),
        Encoder::X264 => push(&["-c:v", "libx264", "-preset", "ultrafast"]),
    }
    push(&["-b:v", &b, "-maxrate", &maxrate, "-bufsize", &bufsize, "-g", &gop]);
    if audio {
        push(&["-c:a", "aac", "-b:a", "192k"]);
    }
    let seg = SEGMENT_SECS.to_string();
    push(&["-f", "segment", "-segment_time", &seg, "-segment_format", "mpegts", "-reset_timestamps", "0"]);
    // Nur ein einziges -segment_format_options (FFmpeg behält nur das letzte), Begründung
    // der einzelnen Optionen siehe SEGMENT_FORMAT_OPTIONS.
    push(&["-segment_format_options", SEGMENT_FORMAT_OPTIONS]);
    push(&["seg_%08d.ts"]);
    a
}

/// Fügt die gewählten Segmente ohne Neu-Kodierung zu einer MP4 zusammen (dauert ~1 s,
/// bei langen Aufnahmen so lange wie das Kopieren der Datei).
/// `segment_names` sind Dateinamen relativ zu `run_dir`.
///
/// RustClip liest die Segmente nacheinander und reicht sie FFmpeg über stdin als einen einzigen
/// MPEG-TS-Datenstrom weiter (wie `copy /b seg_*.ts`). FFmpeg bekommt damit Byte für Byte
/// dasselbe wie früher mit dem `concatf:`-Protokoll, die fertige Datei ist identisch. Es ist aber
/// immer nur ein Segment geöffnet: `concatf:` öffnete alle auf einmal und scheiterte bei langen
/// Aufnahmen an der Höchstzahl offener Dateien (je nach FFmpeg-Build ab ~2000 oder ~8000
/// Segmenten, also nach gut einer bzw. 4,5 Stunden).
pub fn remux_clip(ffmpeg: &Path, run_dir: &Path, segment_names: &[String], out: &Path) -> Result<(), String> {
    if segment_names.is_empty() {
        return Err("Keine Segmente vorhanden.".into());
    }
    // Ein relativer Zielpfad (z. B. "clips" aus einer von Hand bearbeiteten config.toml oder "."
    // als Notlösung) hinge sonst vom Arbeitsordner ab. Deshalb werden die Pfade einmal absolut.
    let out = std::path::absolute(out).map_err(|e| format!("Zielpfad {} ungültig: {e}", out.display()))?;
    let run_dir = std::path::absolute(run_dir)
        .map_err(|e| format!("Puffer-Ordner {} ungültig: {e}", run_dir.display()))?;
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("Ordner {} nicht anlegbar: {e}", dir.display()))?;
    }
    // Erst unter Temp-Namen schreiben, dann umbenennen: kein halbfertiger Clip im Zielordner.
    let tmp = out.with_extension("part.mp4");
    let mut child = command(ffmpeg)
        .args(remux_args())
        .arg(&tmp)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("FFmpeg konnte nicht gestartet werden: {e}"))?;
    let segments: Vec<PathBuf> = segment_names.iter().map(|n| run_dir.join(n)).collect();
    let feeder = child.stdin.take().map(|stdin| {
        std::thread::Builder::new().name("remux-feed".into()).spawn(move || feed_segments(stdin, &segments))
    });
    let feeder = match feeder {
        Some(Ok(handle)) => handle,
        other => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&tmp);
            let why = match other {
                Some(Err(e)) => e.to_string(),
                _ => "keine Verbindung zu FFmpeg".to_string(),
            };
            return Err(format!("Zusammenfügen nicht startbar: {why}"));
        }
    };
    // Liest FFmpegs Fehlerausgabe, bis FFmpeg fertig ist (nach dem Ende des Datenstroms).
    let output = child.wait_with_output();
    let fed = feeder.join().unwrap_or_else(|_| Err("Segmente nicht lesbar.".into()));
    let output = output.map_err(|e| format!("FFmpeg-Fehler: {e}"))?;
    let made_file = std::fs::metadata(&tmp).map(|m| m.len() > 0).unwrap_or(false);
    if !output.status.success() || !made_file {
        let _ = std::fs::remove_file(&tmp);
        let err = String::from_utf8_lossy(&output.stderr);
        let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("unbekannter Fehler");
        return Err(format!("Zusammenfügen fehlgeschlagen: {last}"));
    }
    // FFmpeg wurde fertig, aber nicht alle Segmente kamen an: lieber keine Datei als eine halbe.
    if let Err(e) = fed {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("Zusammenfügen fehlgeschlagen: {e}"));
    }
    std::fs::rename(&tmp, &out).map_err(|e| format!("Umbenennen fehlgeschlagen: {e}"))
}

/// Schreibt die Segmente nacheinander in FFmpegs stdin und schließt es danach (Ende des Datenstroms).
fn feed_segments(stdin: ChildStdin, segments: &[PathBuf]) -> Result<(), String> {
    let mut sink = BufWriter::with_capacity(1 << 20, stdin);
    for path in segments {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let mut file = File::open(path).map_err(|e| format!("Segment {name} nicht lesbar: {e}"))?;
        std::io::copy(&mut file, &mut sink).map_err(|e| format!("Segment {name} nicht übertragbar: {e}"))?;
    }
    sink.flush().map_err(|e| format!("Segmente nicht übertragbar: {e}"))
}

/// FFmpeg-Argumente fürs Zusammenfügen bis vor die Zieldatei. Die Segmente kommen als ein
/// MPEG-TS-Datenstrom über stdin (siehe `remux_clip`).
/// `+discardcorrupt` verwirft Pakete, die FFmpeg als beschädigt erkennt. Praktisch betrifft das
/// nur das Ende des gerade noch geschriebenen Segments: Ist dort ein Tonpaket erst halb auf der
/// Platte, landet es nicht als kaputter Ton-Schnipsel im Clip. Ganze Bilder an den
/// Segmentgrenzen trifft es nicht mehr, seit die Segmente mit `SEGMENT_FORMAT_OPTIONS`
/// geschrieben werden. Hier bewusst kein -xerror: Damit würde jedes beschädigte Paket den
/// ganzen Clip scheitern lassen.
fn remux_args() -> Vec<String> {
    [
        "-hide_banner", "-loglevel", "error", "-y", "-fflags", "+discardcorrupt", "-f", "mpegts", "-i", "pipe:0",
        "-map", "0", "-c", "copy", "-movflags", "+faststart", "-avoid_negative_ts", "make_zero",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// Erstellt ein kleines Vorschaubild (PNG) und liefert die Länge des Videos in Sekunden.
/// Läuft mit niedriger Priorität, damit Spiele davon nichts merken.
pub fn make_thumbnail(ffmpeg: &Path, video: &Path, png_out: &Path, width: u32) -> Option<f64> {
    let mut duration = None;
    for seek in ["0.5", "0"] {
        let mut cmd = command(ffmpeg);
        cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
        let output = cmd
            .args(["-hide_banner", "-loglevel", "info", "-nostats", "-y", "-threads", "1", "-ss", seek, "-i"])
            .arg(video)
            .args(["-an", "-sn", "-dn", "-frames:v", "1", "-vf", &format!("scale={width}:-2:flags=bicubic")])
            .arg(png_out)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .ok()?;
        let err = String::from_utf8_lossy(&output.stderr);
        duration = duration.or_else(|| parse_duration(&err));
        if output.status.success() && std::fs::metadata(png_out).map(|m| m.len() > 0).unwrap_or(false) {
            return duration.or(Some(0.0));
        }
    }
    let _ = std::fs::remove_file(png_out);
    duration
}

/// Liest "Duration: 00:01:23.45" aus FFmpegs Ausgabe.
fn parse_duration(text: &str) -> Option<f64> {
    let rest = text.split("Duration: ").nth(1)?;
    let stamp = rest.split(',').next()?.trim();
    let mut parts = stamp.split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let s: f64 = parts.next()?.parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + s)
}

/// Länge einer Videodatei in Sekunden (über ffprobe).
pub fn probe_duration(ffprobe: &Path, file: &Path) -> Option<f64> {
    let out = command(ffprobe)
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1"])
        .arg(file)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// Wandelt eine Audiodatei (MP3, WAV, OGG, M4A … oder den Ton eines Videos) in einen kurzen
/// Clip-Sound um: die ersten `max_secs` Sekunden als WAV (48 kHz, Stereo, 16 Bit), am Ende kurz
/// ausgeblendet, nach `out`. Geht es schief, gibt es `out` danach nicht. Die Kopie, die gerade in
/// Gebrauch ist, ersetzt der Aufrufer erst, wenn alles geklappt hat (siehe `app`).
pub fn convert_sound(ffmpeg: &Path, input: &Path, out: &Path, max_secs: u32) -> Result<(), String> {
    let dir = out.parent().ok_or_else(|| "Kein Ordner für den Sound.".to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| format!("Ordner {} nicht anlegbar: {e}", dir.display()))?;
    let fade_at = (max_secs as f64 - 0.25).max(0.0);
    let mut child = command(ffmpeg)
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"])
        .arg(input)
        .args(["-map", "0:a:0", "-t", &max_secs.to_string()])
        // Zeiten bei 0 beginnen lassen: Fängt der Ton (etwa in einem Video) erst später an, käme
        // sonst durch -t eine leere Datei heraus.
        .args(["-af", &format!("asetpts=PTS-STARTPTS,afade=t=out:st={fade_at}:d=0.25")])
        .args(["-ac", "2", "-ar", "48000", "-c:a", "pcm_s16le"])
        .args(["-map_metadata", "-1", "-fflags", "+bitexact", "-f", "wav"])
        .arg(out)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("FFmpeg startet nicht: {e}"))?;
    crate::winutil::bind_to_app_lifetime(&child);
    // Fehlertext nebenher lesen, sonst kann FFmpeg an einer vollen Pipe hängen bleiben.
    let mut stderr = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(pipe) = stderr.as_mut() {
            let _ = std::io::Read::read_to_string(pipe, &mut text);
        }
        text
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let err = reader.join().unwrap_or_default();
    if !(status.is_some_and(|s| s.success()) && wav_has_audio(out)) {
        let _ = std::fs::remove_file(out);
        return Err(match status {
            None => "FFmpeg brauchte zu lange.".to_string(),
            Some(_) if err.contains("matches no streams") || err.contains("does not contain any stream") => {
                "Die Datei enthält keinen Ton.".to_string()
            }
            Some(_) => match err.lines().map(str::trim).filter(|l| !l.is_empty()).last() {
                Some(line) => format!("FFmpeg kann die Datei nicht lesen ({line})."),
                None => "Die Datei enthält keinen Ton.".to_string(),
            },
        });
    }
    // Wechselt das Format mitten in der Datei (aneinandergehängte MP3s, Fernsehaufnahmen), fangen
    // die Zeiten in FFmpeg neu an, und -t schneidet zu spät ab: hier sicher kürzen.
    cap_wav(out, max_secs).map_err(|e| {
        let _ = std::fs::remove_file(out);
        format!("Sound nicht speicherbar: {e}")
    })
}

/// Kürzt eine WAV-Datei (16 Bit PCM, wie [`convert_sound`] sie schreibt) auf höchstens
/// `max_secs` Sekunden. Ist sie länger, wird dabei die letzte Viertelsekunde ausgeblendet (sonst
/// knackt es am Schnitt).
fn cap_wav(path: &Path, max_secs: u32) -> std::io::Result<()> {
    let bad = || std::io::Error::new(std::io::ErrorKind::InvalidData, "keine WAV-Datei");
    let mut wav = std::fs::read(path)?;
    if wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return Err(bad());
    }
    let u16_at = |w: &[u8], i: usize| u16::from_le_bytes([w[i], w[i + 1]]);
    let u32_at = |w: &[u8], i: usize| u32::from_le_bytes([w[i], w[i + 1], w[i + 2], w[i + 3]]);
    // Blöcke ("fmt ", "data" …) mit je 8 Byte Kopf, auf gerade Länge aufgefüllt.
    let (mut pos, mut fmt, mut data) = (12, None, None);
    while pos + 8 <= wav.len() {
        let size = u32_at(&wav, pos + 4) as usize;
        match &wav[pos..pos + 4] {
            b"fmt " if size >= 16 && pos + 24 <= wav.len() => fmt = Some(pos + 8),
            b"data" => {
                data = Some(pos);
                break;
            }
            _ => {}
        }
        pos += 8 + size + (size & 1);
    }
    let (Some(fmt), Some(data)) = (fmt, data) else { return Err(bad()) };
    let (rate, block) = (u32_at(&wav, fmt + 4) as usize, u16_at(&wav, fmt + 12) as usize);
    if u16_at(&wav, fmt) != 1 || u16_at(&wav, fmt + 14) != 16 || block == 0 || block % 2 != 0 {
        return Err(bad());
    }
    let start = data + 8;
    let declared = u32_at(&wav, data + 4) as usize;
    let have = if declared > 0 && start + declared <= wav.len() { declared } else { wav.len() - start };
    let frames = rate * max_secs as usize;
    if have / block <= frames {
        return Ok(());
    }
    wav.truncate(start + frames * block);
    let fade = (rate / 4).min(frames);
    for i in 0..fade {
        let gain = 1.0 - (i + 1) as f64 / fade as f64;
        let frame = start + (frames - fade + i) * block;
        for at in (frame..frame + block).step_by(2) {
            let s = f64::from(i16::from_le_bytes([wav[at], wav[at + 1]])) * gain;
            wav[at..at + 2].copy_from_slice(&(s.round() as i16).to_le_bytes());
        }
    }
    let len = wav.len();
    wav[4..8].copy_from_slice(&((len - 8) as u32).to_le_bytes());
    wav[data + 4..data + 8].copy_from_slice(&((len - start) as u32).to_le_bytes());
    std::fs::write(path, &wav)
}

/// true, wenn die WAV-Datei Ton enthält: mehr als den 44 Byte langen Kopf, also mindestens einen
/// Abtastwert (Stereo, 16 Bit: 4 Byte). Auch ein Klick von wenigen Millisekunden zählt.
fn wav_has_audio(path: &Path) -> bool {
    std::fs::metadata(path).map(|m| m.len() >= 44 + 4).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(encoder: Encoder, scale_to_height: Option<u32>) -> VideoParams {
        VideoParams { encoder, fps: 60, kbps: 8000, scale_to_height, monitor: 0 }
    }

    fn count(args: &[String], item: &str) -> usize {
        args.iter().filter(|a| a.as_str() == item).count()
    }

    #[test]
    fn xerror_nur_bei_der_aufnahme_und_vor_den_eingaengen() {
        for enc in Encoder::PROBE_ORDER {
            for audio in [false, true] {
                let a = recorder_args(&params(enc, None), audio);
                assert_eq!(count(&a, "-xerror"), 1, "{a:?}");
                let xerror = a.iter().position(|s| s == "-xerror").unwrap();
                let first_input = a.iter().position(|s| s == "-i").unwrap();
                assert!(xerror < first_input, "{a:?}");
            }
        }
        let r = remux_args();
        assert_eq!(count(&r, "-xerror"), 0, "{r:?}");
        assert_eq!(count(&r, "+discardcorrupt"), 1, "{r:?}");
        // Die Segmente kommen als ein MPEG-TS-Datenstrom über stdin.
        let input = r.iter().position(|s| s == "-i").unwrap();
        assert_eq!(r[input + 1], "pipe:0", "{r:?}");
        assert_eq!(r[input - 2..input], ["-f", "mpegts"], "{r:?}");
        assert_eq!(count(&r, "-i"), 1, "{r:?}");
    }

    #[test]
    fn keine_b_frames_bei_den_gpu_encodern() {
        for enc in Encoder::PROBE_ORDER {
            for scale in [None, Some(1080)] {
                let a = recorder_args(&params(enc, scale), true);
                let codec = a.iter().position(|s| s == "-c:v").unwrap();
                assert_eq!(a[codec + 1], enc.codec(), "{a:?}");
                match a.iter().position(|s| s == "-bf") {
                    // x264 mit „ultrafast“ benutzt ohnehin keine B-Frames.
                    None => {
                        assert_eq!(enc, Encoder::X264, "-bf 0 fehlt: {a:?}");
                        assert!(a.windows(2).any(|w| w == ["-preset", "ultrafast"]), "{a:?}");
                    }
                    Some(bf) => {
                        assert_ne!(enc, Encoder::X264, "{a:?}");
                        assert_eq!(a[bf + 1], "0", "{a:?}");
                        assert!(bf > codec, "Ausgabeoption gehört hinter -c:v: {a:?}");
                        assert_eq!(count(&a, "-bf"), 1, "{a:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn ffmpeg_aus_winget() {
        let local = test_dir("winget");
        let winget = local.join("Microsoft").join("WinGet");
        let gyan = winget.join("Packages").join("Gyan.FFmpeg_Microsoft.Winget.Source_8wekyb3d8bbwe");
        let fakes = [
            winget.join("Links").join("ffmpeg.exe"),
            gyan.join("ffmpeg-9.0.2-full_build").join("bin").join("ffmpeg.exe"),
            gyan.join("ffmpeg-9.0.2-full_build").join("bin").join("ffprobe.exe"),
            winget.join("Packages").join("Anderes.Paket_x").join("v1").join("bin").join("ffmpeg.exe"),
        ];
        for f in &fakes {
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, b"").unwrap();
        }
        // Ein Ordner mit dem Namen der Datei zählt nicht.
        std::fs::create_dir_all(gyan.join("leer").join("bin").join("ffmpeg.exe")).unwrap();
        assert_eq!(winget_candidates(&local, "ffmpeg.exe"), [fakes[0].clone(), fakes[1].clone()]);
        assert_eq!(winget_candidates(&local, "ffprobe.exe"), [fakes[2].clone()]);
        assert!(winget_candidates(&local.join("fehlt"), "ffmpeg.exe").is_empty());
        let _ = std::fs::remove_dir_all(&local);
    }

    #[test]
    fn genau_ein_segment_format_options_mit_beiden_optionen() {
        for audio in [false, true] {
            let a = recorder_args(&params(Encoder::Nvenc, Some(1080)), audio);
            assert_eq!(count(&a, "-segment_format_options"), 1, "{a:?}");
            let i = a.iter().position(|s| s == "-segment_format_options").unwrap();
            let opts: Vec<&str> = a[i + 1].split(':').collect();
            assert!(opts.contains(&"flush_packets=1"), "{opts:?}");
            assert!(opts.contains(&"mpegts_flags=+initial_discontinuity"), "{opts:?}");
            assert_eq!(a.last().map(String::as_str), Some("seg_%08d.ts"));
        }
    }

    #[test]
    fn filtergraph_je_nach_encoder_und_verkleinerung() {
        let base = "ddagrab=output_idx=0:framerate=60:draw_mouse=1";
        assert_eq!(capture_graph(&params(Encoder::Nvenc, None)), base);
        assert_eq!(capture_graph(&params(Encoder::Amf, None)), base);
        assert_eq!(capture_graph(&params(Encoder::Qsv, None)), format!("{base},hwmap=derive_device=qsv,format=qsv"));
        assert_eq!(capture_graph(&params(Encoder::X264, None)), format!("{base},hwdownload,format=bgra,format=yuv420p"));
        assert_eq!(
            capture_graph(&params(Encoder::Nvenc, Some(720))),
            format!("{base},hwdownload,format=bgra,{},format=nv12", scale_filter(720))
        );
        assert_eq!(
            capture_graph(&params(Encoder::X264, Some(1080))),
            format!("{base},hwdownload,format=bgra,{},format=yuv420p", scale_filter(1080))
        );
    }

    #[test]
    fn verkleinern_vergroessert_nie_und_schuetzt_die_kommas() {
        let f = scale_filter(1080);
        assert!(f.starts_with("scale="), "{f}");
        assert!(f.contains("h='min(ih,1080)'"), "{f}");
        assert!(f.contains(&format!("w='min(iw,{MAX_ENCODE_WIDTH})'")), "{f}");
        assert!(f.contains(":force_original_aspect_ratio=decrease:"), "{f}");
        assert!(f.contains(":force_divisible_by=2:"), "{f}");
        // Ein Komma außerhalb von '...' würde den Filtergraph an dieser Stelle trennen.
        let mut quoted = false;
        for c in f.chars() {
            match c {
                '\'' => quoted = !quoted,
                ',' => assert!(quoted, "ungeschütztes Komma in {f}"),
                _ => {}
            }
        }
        assert!(!quoted, "Anführungszeichen nicht geschlossen: {f}");
    }

    #[test]
    fn dauer_aus_ffmpeg_ausgabe() {
        let d = parse_duration("  Duration: 00:01:23.45, start: 0.000000, bitrate: 8000 kb/s").unwrap();
        assert!((d - 83.45).abs() < 1e-9, "{d}");
        assert_eq!(parse_duration("keine Angabe"), None);
    }

    // Ab hier Tests mit dem echten FFmpeg, nur mit synthetischen Quellen (testsrc2, sine):
    // kein Bildschirm, kein echter Ton. Ohne FFmpeg werden sie übersprungen.

    fn ffmpeg_tools() -> Option<(PathBuf, PathBuf)> {
        let ff = find_ffmpeg()?;
        let fp = find_ffprobe(&ff)?;
        Some((ff, fp))
    }

    /// Frischer, leerer Ordner im Temp-Verzeichnis.
    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rustclip_test_{}_{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Relativer Weg vom aktuellen Arbeitsordner zu `target` (geht nur auf demselben Laufwerk).
    fn relative_to_cwd(target: &Path) -> Option<PathBuf> {
        let cwd = std::env::current_dir().ok()?;
        let from: Vec<_> = cwd.components().collect();
        let to: Vec<_> = target.components().collect();
        if from.first() != to.first() {
            return None;
        }
        let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
        let mut rel = PathBuf::new();
        for _ in common..from.len() {
            rel.push("..");
        }
        for part in &to[common..] {
            rel.push(part.as_os_str());
        }
        Some(rel)
    }

    #[test]
    fn verkleinern_mit_ffmpeg() {
        let Some((ff, _)) = ffmpeg_tools() else {
            eprintln!("FFmpeg nicht gefunden, Test übersprungen");
            return;
        };
        // (Quelle, Höchsthöhe, erwartetes Ergebnis)
        let cases = [
            ((1280, 720), 1080, (1280, 720)),   // kleiner als die Grenze: bleibt
            ((1680, 1050), 1080, (1680, 1050)), // wurde früher auf 1728x1080 vergrößert
            ((2560, 1440), 1080, (1920, 1080)),
            ((1920, 1080), 720, (1280, 720)),
            ((5120, 1440), 1440, (4096, 1152)), // breiter als die Encoder erlauben
        ];
        for ((w, h), max_h, (ew, eh)) in cases {
            let graph = format!("testsrc2=s={w}x{h}:r=1:d=1,format=bgra,{},format=nv12", scale_filter(max_h));
            let out = command(&ff)
                .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", &graph])
                .args(["-frames:v", "1", "-f", "framecrc", "-"])
                .stdin(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .unwrap();
            assert!(out.status.success(), "{graph}: {}", String::from_utf8_lossy(&out.stderr));
            let text = String::from_utf8_lossy(&out.stdout);
            let dims = text.lines().find_map(|l| l.strip_prefix("#dimensions 0: ")).unwrap_or("?");
            assert_eq!(dims, format!("{ew}x{eh}"), "{w}x{h}, höchstens {max_h} Zeilen");
        }
    }

    #[test]
    fn aufnahme_und_clip_ohne_bildverlust() {
        let Some((ff, fp)) = ffmpeg_tools() else {
            eprintln!("FFmpeg nicht gefunden, Test übersprungen");
            return;
        };
        let root = test_dir("clip");
        let run_dir = root.join("run");
        std::fs::create_dir_all(&run_dir).unwrap();

        // Genau die Aufnahme-Argumente, nur ddagrab durch ein Testbild ersetzt (9 s, 60 fps).
        // Die Quelle ist kleiner als die Höchsthöhe und darf daher nicht vergrößert werden.
        let v = params(Encoder::X264, Some(1080));
        let graph = capture_graph(&v).replacen(
            "ddagrab=output_idx=0:framerate=60:draw_mouse=1,hwdownload",
            "testsrc2=s=640x360:r=60:d=9",
            1,
        );
        assert!(graph.starts_with("testsrc2="), "{graph}");
        let args = recorder_args_for_graph(&v, true, &graph);

        // Der Ton kommt wie in RustClip als f32le-Stereo über stdin, hier von einem zweiten FFmpeg.
        let mut tone = command(&ff)
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:d=9"])
            .args(["-ac", "2", "-f", "f32le", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let tone_out = tone.stdout.take().unwrap();
        let rec = command(&ff)
            .args(&args)
            .current_dir(&run_dir)
            .stdin(Stdio::from(tone_out))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        let _ = tone.wait();
        assert!(rec.status.success(), "{}", String::from_utf8_lossy(&rec.stderr));

        let names = segment_names(&run_dir);
        assert!(names.len() >= 4, "{names:?}");

        // Relativer Zielpfad, wie er aus einer von Hand bearbeiteten config.toml kommen kann.
        let target = root.join("clips").join("Clip_test.mp4");
        let out = relative_to_cwd(&target).unwrap_or_else(|| target.clone());
        remux_clip(&ff, &run_dir, &names, &out).unwrap();
        assert!(target.is_file(), "Clip fehlt: {}", target.display());
        let stray = std::fs::read_dir(&run_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().ends_with(".mp4"));
        assert!(!stray, "Clip landete im Puffer-Ordner");

        // 9 s mal 60 fps: An keiner Segmentgrenze darf ein Bild oder ein Stück Ton fehlen.
        let info = probe_stream(&fp, &target, "v:0", "width,height,nb_read_frames");
        assert_eq!(info, ["width=640", "height=360", "nb_read_frames=540"]);
        assert_gapless(&fp, &target, "v:0", 1.0 / 60.0);
        assert_gapless(&fp, &target, "a:0", 1024.0 / 48_000.0);
        let audio = audio_secs(&fp, &target);
        assert!((audio - 9.0).abs() < 0.1, "Ton {audio} s statt 9 s");

        // Byte für Byte dasselbe wie früher mit concatf:, auch das Verhalten von +discardcorrupt.
        let reference = root.join("referenz.mp4");
        remux_like_concatf(&ff, &run_dir, &names, &reference);
        assert!(std::fs::read(&target).unwrap() == std::fs::read(&reference).unwrap(), "weicht von concatf: ab");

        // Ein Clip aus der Mitte: genau zwei Segmente = 240 Bilder, ohne Lücke an der Grenze.
        let middle = root.join("clips").join("Clip_mitte.mp4");
        remux_clip(&ff, &run_dir, &names[1..3], &middle).unwrap();
        assert_eq!(probe_stream(&fp, &middle, "v:0", "nb_read_frames"), ["nb_read_frames=240"]);
        assert_gapless(&fp, &middle, "v:0", 1.0 / 60.0);
        assert_gapless(&fp, &middle, "a:0", 1024.0 / 48_000.0);
        let audio = audio_secs(&fp, &middle);
        assert!((audio - 4.0).abs() < 0.1, "Ton {audio} s statt 4 s");
        let reference = root.join("referenz_mitte.mp4");
        remux_like_concatf(&ff, &run_dir, &names[1..3], &reference);
        assert!(std::fs::read(&middle).unwrap() == std::fs::read(&reference).unwrap(), "weicht von concatf: ab");

        // Fehlt ein Segment (schon gelöscht), gibt es einen Fehler und keine halbe Datei.
        let broken = root.join("clips").join("Clip_kaputt.mp4");
        let missing = vec![names[0].clone(), "seg_99999999.ts".to_string(), names[1].clone()];
        let err = remux_clip(&ff, &run_dir, &missing, &broken).unwrap_err();
        assert!(err.contains("seg_99999999.ts"), "{err}");
        assert!(!broken.exists() && !broken.with_extension("part.mp4").exists(), "halbe Datei liegt noch da");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lange_aufnahme_mit_ueber_2100_segmenten() {
        let Some((ff, fp)) = ffmpeg_tools() else {
            eprintln!("FFmpeg nicht gefunden, Test übersprungen");
            return;
        };
        // concatf: öffnete alle Segmente gleichzeitig. FFmpeg-Builds mit msvcrt schaffen nur
        // ~2048 offene Dateien, also gut eine Stunde Aufnahme in 2-s-Segmenten.
        long_recording(&ff, &fp, "lang", 72, 2100);
    }

    /// Mehr Segmente als die 8192 gleichzeitig offenen Dateien, an denen auch die UCRT-Builds
    /// von FFmpeg (z. B. von winget) mit concatf: nach gut 4,5 Stunden scheiterten. Dauert
    /// ein paar Sekunden und braucht kurz ~40 MB, deshalb nur auf Wunsch:
    /// `cargo test --release -- --ignored`
    #[test]
    #[ignore]
    fn sehr_lange_aufnahme_mit_ueber_8192_segmenten() {
        let Some((ff, fp)) = ffmpeg_tools() else {
            eprintln!("FFmpeg nicht gefunden, Test übersprungen");
            return;
        };
        long_recording(&ff, &fp, "sehr_lang", 290, 8192);
    }

    /// Fügt eine Aufnahme aus winzigen Segmenten (je ein Bild, 1/30 s) zusammen: so viele
    /// Segmente wie eine stundenlange Aufnahme, aber in wenigen Sekunden erzeugt.
    fn long_recording(ff: &Path, fp: &Path, name: &str, secs: u32, more_than: usize) {
        let root = test_dir(name);
        let video = format!("testsrc2=s=64x36:r=30:d={secs}");
        let audio = format!("sine=frequency=440:sample_rate=48000:d={secs}");
        let made = command(ff)
            .current_dir(&root)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", &video, "-f", "lavfi", "-i", &audio])
            .args(["-map", "0:v", "-map", "1:a", "-c:v", "libx264", "-preset", "ultrafast", "-g", "1"])
            .args(["-c:a", "aac", "-b:a", "32k"])
            .args(["-f", "segment", "-segment_time", "0.03", "-segment_format", "mpegts", "-reset_timestamps", "0"])
            .args(["-segment_format_options", SEGMENT_FORMAT_OPTIONS, "seg_%08d.ts"])
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        let names = segment_names(&root);
        assert!(names.len() > more_than, "nur {} Segmente", names.len());

        let target = root.join("Aufnahme_lang.mp4");
        remux_clip(ff, &root, &names, &target).unwrap();
        let frames = format!("nb_read_frames={}", secs * 30);
        assert_eq!(probe_stream(fp, &target, "v:0", "nb_read_frames"), [frames]);
        assert_gapless(fp, &target, "v:0", 1.0 / 30.0);
        assert_gapless(fp, &target, "a:0", 1024.0 / 48_000.0);
        let audio = audio_secs(fp, &target);
        assert!((audio - f64::from(secs)).abs() < 0.1, "Ton {audio} s statt {secs} s");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Die Segmente in `dir`, sortiert.
    fn segment_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("seg_") && n.ends_with(".ts"))
            .collect();
        names.sort();
        names
    }

    /// ffprobe-Angaben `entries` zu einem Datenstrom („v:0“, „a:0“), Zeilen „name=wert“.
    fn probe_stream(fp: &Path, file: &Path, stream: &str, entries: &str) -> Vec<String> {
        let probe = command(fp)
            .args(["-v", "error", "-count_frames", "-select_streams", stream])
            .args(["-show_entries", &format!("stream={entries}"), "-of", "default=nw=1"])
            .arg(file)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .unwrap();
        String::from_utf8_lossy(&probe.stdout).lines().map(String::from).collect()
    }

    fn audio_secs(fp: &Path, file: &Path) -> f64 {
        let info = probe_stream(fp, file, "a:0", "duration");
        info.first().and_then(|l| l.strip_prefix("duration=")).and_then(|d| d.parse().ok()).unwrap_or(-1.0)
    }

    /// Jedes Paket des Datenstroms folgt dem vorigen nach genau `step` Sekunden: kein Bild und
    /// kein Stück Ton fehlt, auch nicht an den Segmentgrenzen.
    fn assert_gapless(fp: &Path, file: &Path, stream: &str, step: f64) {
        let out = command(fp)
            .args(["-v", "error", "-select_streams", stream, "-show_entries", "packet=pts_time", "-of", "csv=p=0"])
            .arg(file)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .unwrap();
        let mut pts: Vec<f64> =
            String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.trim().parse().ok()).collect();
        pts.sort_by(f64::total_cmp);
        assert!(pts.len() > 1, "{}: keine Pakete in {stream}", file.display());
        for w in pts.windows(2) {
            let d = w[1] - w[0];
            assert!(
                (d - step).abs() < step / 4.0,
                "{}: Lücke in {stream} bei {:.3} s ({d:.4} s statt {step:.4} s)",
                file.display(),
                w[0]
            );
        }
    }

    /// Zusammenfügen wie vor dem Umbau mit `concatf:` (öffnet alle Segmente auf einmal), als
    /// Vergleich für `remux_clip`.
    fn remux_like_concatf(ff: &Path, run_dir: &Path, names: &[String], out: &Path) {
        std::fs::write(run_dir.join("list_ref.txt"), names.join("\n") + "\n").unwrap();
        let done = command(ff)
            .current_dir(run_dir)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-fflags", "+discardcorrupt"])
            .args(["-i", "concatf:list_ref.txt", "-map", "0", "-c", "copy"])
            .args(["-movflags", "+faststart", "-avoid_negative_ts", "make_zero"])
            .arg(out)
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        let _ = std::fs::remove_file(run_dir.join("list_ref.txt"));
        assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
    }

    #[test]
    fn eigener_sound_wird_kurze_wav() {
        let Some((ff, fp)) = ffmpeg_tools() else {
            eprintln!("FFmpeg nicht gefunden, Test übersprungen");
            return;
        };
        let dir = test_dir("sound");
        let make = |args: &[&str], out: &Path| {
            let st = command(&ff)
                .args(["-hide_banner", "-loglevel", "error", "-y"])
                .args(args)
                .arg(out)
                .stdin(Stdio::null())
                .status()
                .unwrap();
            assert!(st.success(), "{args:?}");
        };
        // 12 s Sinuston (synthetisch) als M4A: wird auf 5 s gekürzt.
        let long = dir.join("lang.m4a");
        make(&["-f", "lavfi", "-i", "sine=frequency=440:duration=12", "-c:a", "aac"], &long);
        let out = dir.join("sounds").join("eigener-sound.wav");
        convert_sound(&ff, &long, &out, 5).unwrap();
        let secs = probe_duration(&fp, &out).unwrap();
        assert!((4.9..=5.05).contains(&secs), "{secs} s");
        let wav = std::fs::read(&out).unwrap();
        assert_eq!((&wav[0..4], &wav[8..12]), (&b"RIFF"[..], &b"WAVE"[..]));
        let fmt = wav.windows(4).position(|w| w == b"fmt ").unwrap() + 8;
        assert_eq!(u16::from_le_bytes([wav[fmt], wav[fmt + 1]]), 1, "PCM");
        assert_eq!(u16::from_le_bytes([wav[fmt + 2], wav[fmt + 3]]), 2, "Stereo");
        assert_eq!(u32::from_le_bytes(wav[fmt + 4..fmt + 8].try_into().unwrap()), 48_000);
        assert_eq!(u16::from_le_bytes([wav[fmt + 14], wav[fmt + 15]]), 16, "16 Bit");
        // Hörbar (lavfi-Sinus: Spitze 1/8) und am Ende ausgeblendet.
        let data = wav.windows(4).position(|w| w == b"data").unwrap() + 8;
        let samples: Vec<f64> =
            wav[data..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f64 / 32768.0).collect();
        let rms = |s: &[f64]| (s.iter().map(|x| x * x).sum::<f64>() / s.len() as f64).sqrt();
        assert!(rms(&samples[2 * 48_000..2 * 4 * 48_000]) > 0.03, "zu leise");
        assert!(samples[samples.len() - 200..].iter().all(|x| x.abs() < 0.01), "nicht ausgeblendet");

        // Ein Bild hat keinen Ton: verständlicher Fehler, keine halbe Datei bleibt liegen.
        let png = dir.join("bild.png");
        make(&["-f", "lavfi", "-i", "color=c=red:s=32x32:d=1", "-frames:v", "1"], &png);
        let failed = dir.join("sounds").join("fehler.wav");
        assert_eq!(convert_sound(&ff, &png, &failed, 5).unwrap_err(), "Die Datei enthält keinen Ton.");
        assert!(!failed.exists(), "Datei nach Fehler");
        // Keine Mediendatei: auch ein Fehler.
        let txt = dir.join("kaputt.mp3");
        std::fs::write(&txt, "kein Ton").unwrap();
        assert!(convert_sound(&ff, &txt, &failed, 5).is_err());
        assert!(!failed.exists(), "Datei nach Fehler");
        // Ein neuer Sound ersetzt den alten.
        let short = dir.join("kurz.wav");
        make(&["-f", "lavfi", "-i", "sine=frequency=880:duration=2"], &short);
        convert_sound(&ff, &short, &out, 5).unwrap();
        let secs = probe_duration(&fp, &out).unwrap();
        assert!((secs - 2.0).abs() < 0.05, "{secs} s");
        assert_ne!(std::fs::read(&out).unwrap(), wav);
        // Auch ein Klick von 5 ms ist ein Ton.
        let tick = dir.join("klick.wav");
        make(&["-f", "lavfi", "-i", "sine=frequency=2000:duration=0.005"], &tick);
        convert_sound(&ff, &tick, &dir.join("sounds").join("klick-kopie.wav"), 5).unwrap();
        // Ein Video, dessen Ton erst nach 6 s beginnt (hinter der 5-s-Grenze): Die Kopie enthält
        // trotzdem den Ton (3 s), statt leer zu sein.
        let late = dir.join("spaeter-ton.mkv");
        make(
            &["-f", "lavfi", "-i", "color=c=black:s=64x64:d=10", "-itsoffset", "6", "-f", "lavfi", "-i"]
                .into_iter()
                .chain(["sine=frequency=660:duration=3", "-map", "0:v", "-map", "1:a", "-c:v", "libx264", "-c:a", "aac"])
                .collect::<Vec<_>>(),
            &late,
        );
        let late_out = dir.join("sounds").join("spaet-kopie.wav");
        convert_sound(&ff, &late, &late_out, 5).unwrap();
        let secs = probe_duration(&fp, &late_out).unwrap();
        assert!((2.9..=3.1).contains(&secs), "später Ton: {secs} s");

        // Aneinandergehängte MP3s mit verschiedenen Formaten (44,1 kHz Stereo, dann 22,05 kHz
        // Mono): FFmpeg fängt beim Wechsel neu an zu zählen und schriebe 7 s. Trotzdem nur 5 s,
        // am Ende ausgeblendet, mit stimmigem Kopf.
        let (a, b) = (dir.join("a.mp3"), dir.join("b.mp3"));
        make(&["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100:duration=2", "-ac", "2", "-c:a", "libmp3lame"], &a);
        make(&["-f", "lavfi", "-i", "sine=frequency=660:sample_rate=22050:duration=10", "-ac", "1", "-c:a", "libmp3lame"], &b);
        let mixed = dir.join("gemischt.mp3");
        std::fs::write(&mixed, [std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap()].concat()).unwrap();
        let mixed_out = dir.join("sounds").join("gemischt-kopie.wav");
        convert_sound(&ff, &mixed, &mixed_out, 5).unwrap();
        let secs = probe_duration(&fp, &mixed_out).unwrap();
        assert!((4.9..=5.05).contains(&secs), "gemischt: {secs} s");
        let wav = std::fs::read(&mixed_out).unwrap();
        let len = wav.len() as u32;
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), len - 8);
        assert_eq!((&wav[36..40], u32::from_le_bytes(wav[40..44].try_into().unwrap())), (&b"data"[..], len - 44));
        let pcm = |from: usize, to: usize| wav[from..to].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect::<Vec<_>>();
        let tail = pcm(wav.len() - 400, wav.len());
        assert!(tail.iter().all(|s| s.unsigned_abs() < 400), "nicht ausgeblendet: {:?}", &tail[..8]);
        // Davor ist der zweite Teil zu hören (bei 3 s), keine Stille.
        let at = 44 + 4 * 48_000 * 3;
        assert!(pcm(at, at + 4000).iter().any(|s| s.unsigned_abs() > 1000), "Ton fehlt");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
