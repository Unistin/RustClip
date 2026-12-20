//! Liest aus dem Inhaltsverzeichnis einer MP4-Datei (dem „moov“-Block) die Zeiten aller
//! Videobilder und welche davon Schlüsselbilder sind, ohne die Videodaten selbst zu lesen.
//!
//! ffprobe liest dafür die ganze Datei: bei einer langen Aufnahme viele Gigabyte, auf einer
//! Festplatte Minuten. Das Inhaltsverzeichnis sind dagegen wenige Megabyte. Die Zeiten werden so
//! gerechnet, wie FFmpeg sie meldet; `trim::probe` prüft sie trotzdem an Stichproben gegen
//! ffprobe und nimmt bei der kleinsten Abweichung den langsamen Weg.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Größer darf das Inhaltsverzeichnis nicht sein. Eine 3-Stunden-Aufnahme mit 240 Bildern pro
/// Sekunde braucht etwa 30 MB.
const MAX_MOOV: u64 = 512 * 1024 * 1024;
/// Mehr Bilder werden nicht gelesen (24 Stunden mit 500 Bildern pro Sekunde).
const MAX_SAMPLES: u64 = 50_000_000;

/// Ein Videobild aus dem Inhaltsverzeichnis.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    /// Anzeigezeit in Sekunden, so wie ffprobe sie als `pts_time` meldet.
    pub time: f64,
    pub key: bool,
}

/// Alle Bilder der Videospur in Dekodier-Reihenfolge (so gibt ffprobe sie aus). `Err` mit
/// Grund, wenn die Datei kein gewöhnliches MP4 ist oder etwas enthält, das hier nicht
/// nachgerechnet wird (mehrere Videospuren, fragmentiert, verschachtelte Schnittlisten …).
pub fn video_samples(path: &Path) -> Result<Vec<Sample>, String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let moov = read_moov(&mut file)?;
    parse_moov(&moov)
}

/// Sucht den moov-Block zwischen den Blöcken oberster Ebene (springt über die Videodaten).
fn read_moov(file: &mut File) -> Result<Vec<u8>, String> {
    let len = file.metadata().map_err(|e| e.to_string())?.len();
    let io = |e: std::io::Error| e.to_string();
    let mut pos = 0u64;
    for _ in 0..10_000 {
        if pos + 8 > len {
            break;
        }
        let mut head = [0u8; 16];
        let n = (len - pos).min(16) as usize;
        file.seek(SeekFrom::Start(pos)).map_err(io)?;
        file.read_exact(&mut head[..n]).map_err(io)?;
        let (size, header) = match u32::from_be_bytes([head[0], head[1], head[2], head[3]]) {
            0 => (len - pos, 8),
            1 if n == 16 => (u64::from_be_bytes(head[8..16].try_into().unwrap()), 16),
            1 => return Err("kaputter Block".into()),
            s => (u64::from(s), 8),
        };
        if size < header || size > len - pos {
            return Err("kaputter oder unvollständiger Block".into());
        }
        if &head[4..8] == b"moov" {
            let body = size - header;
            if body > MAX_MOOV {
                return Err("Inhaltsverzeichnis zu groß".into());
            }
            let mut buf = vec![0u8; body as usize];
            file.seek(SeekFrom::Start(pos + header)).map_err(io)?;
            file.read_exact(&mut buf).map_err(io)?;
            return Ok(buf);
        }
        pos += size;
    }
    Err("kein Inhaltsverzeichnis (moov)".into())
}

fn be32(d: &[u8], at: usize) -> Result<u32, String> {
    d.get(at..at + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap())).ok_or_else(|| "Block zu kurz".to_string())
}

fn be64(d: &[u8], at: usize) -> Result<u64, String> {
    d.get(at..at + 8).map(|b| u64::from_be_bytes(b.try_into().unwrap())).ok_or_else(|| "Block zu kurz".to_string())
}

/// Die Unterblöcke eines Blocks: (Typ, Inhalt ohne Kopf).
fn children(mut data: &[u8]) -> Result<Vec<([u8; 4], &[u8])>, String> {
    let mut out = Vec::new();
    while data.len() >= 8 {
        let kind: [u8; 4] = data[4..8].try_into().unwrap();
        let (size, header) = match be32(data, 0)? {
            0 => (data.len() as u64, 8),
            1 => (be64(data, 8)?, 16),
            s => (u64::from(s), 8),
        };
        if size < header as u64 || size > data.len() as u64 {
            return Err(format!("kaputter Block „{}“", String::from_utf8_lossy(&kind)));
        }
        out.push((kind, &data[header..size as usize]));
        data = &data[size as usize..];
    }
    Ok(out)
}

fn child<'a>(data: &'a [u8], kind: &[u8; 4]) -> Result<Option<&'a [u8]>, String> {
    Ok(children(data)?.into_iter().find(|(k, _)| k == kind).map(|(_, d)| d))
}

fn need<'a>(data: &'a [u8], kind: &[u8; 4]) -> Result<&'a [u8], String> {
    child(data, kind)?.ok_or_else(|| format!("„{}“ fehlt", String::from_utf8_lossy(kind)))
}

/// Zeitbasis aus mvhd oder mdhd (Version 0: 32-Bit-Zeiten, Version 1: 64-Bit-Zeiten).
fn timescale(full_box: &[u8]) -> Result<u32, String> {
    let at = if full_box.first() == Some(&1) { 4 + 16 } else { 4 + 8 };
    match be32(full_box, at)? {
        0 => Err("Zeitbasis 0".into()),
        s => Ok(s),
    }
}

fn parse_moov(moov: &[u8]) -> Result<Vec<Sample>, String> {
    let boxes = children(moov)?;
    if boxes.iter().any(|(k, _)| k == b"mvex") {
        return Err("fragmentiertes MP4".into());
    }
    let movie_scale = timescale(boxes.iter().find(|(k, _)| k == b"mvhd").map(|(_, d)| *d).ok_or("„mvhd“ fehlt")?)?;
    let mut video = Vec::new();
    for (kind, trak) in &boxes {
        if kind != b"trak" {
            continue;
        }
        let mdia = need(trak, b"mdia")?;
        if need(mdia, b"hdlr")?.get(8..12) == Some(b"vide") {
            video.push((*trak, mdia));
        }
    }
    match video[..] {
        [(trak, mdia)] => track_samples(trak, mdia, movie_scale),
        [] => Err("keine Videospur".into()),
        _ => Err("mehrere Videospuren".into()),
    }
}

/// Läufe (Anzahl, Wert) einer Tabelle wie stts oder ctts, ausgerollt auf genau `count` Werte.
fn expand_runs(table: &[u8], count: usize, signed: bool) -> Result<Vec<i64>, String> {
    let entries = be32(table, 4)? as usize;
    if table.len() < 8 + entries * 8 {
        return Err("Tabelle zu kurz".into());
    }
    let mut total = 0u64;
    for e in 0..entries {
        total += u64::from(be32(table, 8 + e * 8)?);
    }
    if total != count as u64 {
        return Err(format!("Tabelle hat {total} statt {count} Einträge"));
    }
    let mut out = Vec::with_capacity(count);
    for e in 0..entries {
        let n = be32(table, 8 + e * 8)?;
        let raw = be32(table, 12 + e * 8)?;
        // FFmpeg liest auch Version 0 vorzeichenbehaftet; Bilddauern über 2^31 gibt es nicht.
        let value = if signed { i64::from(raw as i32) } else if raw > i32::MAX as u32 { return Err("Bilddauer ungültig".into()) } else { i64::from(raw) };
        out.extend(std::iter::repeat_n(value, n as usize));
    }
    Ok(out)
}

fn track_samples(trak: &[u8], mdia: &[u8], movie_scale: u32) -> Result<Vec<Sample>, String> {
    let scale = timescale(need(mdia, b"mdhd")?)?;
    let stbl = need(need(mdia, b"minf")?, b"stbl")?;
    let count = match (child(stbl, b"stsz")?, child(stbl, b"stz2")?) {
        (Some(sizes), _) | (None, Some(sizes)) => u64::from(be32(sizes, 8)?),
        (None, None) => return Err("„stsz“ fehlt".into()),
    };
    if count == 0 || count > MAX_SAMPLES {
        return Err(format!("{count} Bilder"));
    }
    let count = count as usize;
    let deltas = expand_runs(need(stbl, b"stts")?, count, false)?;
    let offsets = match child(stbl, b"ctts")? {
        Some(ctts) => Some(expand_runs(ctts, count, true)?),
        None => None,
    };
    let key: Vec<bool> = match child(stbl, b"stss")? {
        None => vec![true; count],
        Some(stss) => {
            let entries = be32(stss, 4)? as usize;
            let mut key = vec![false; count];
            for e in 0..entries {
                let n = be32(stss, 8 + e * 4)? as usize;
                if n == 0 || n > count {
                    return Err("Schlüsselbild-Tabelle ungültig".into());
                }
                key[n - 1] = true;
            }
            key
        }
    };

    // Schnittliste: höchstens leere Einträge (Pause am Anfang), dann genau ein normaler.
    let (mut empty, mut media_time, mut normal) = (0u64, 0i64, 0);
    if let Some(elst) = child(trak, b"edts")?.map(|edts| child(edts, b"elst")).transpose()?.flatten() {
        let v1 = elst.first() == Some(&1);
        let entries = be32(elst, 4)? as usize;
        let size = if v1 { 20 } else { 12 };
        for e in 0..entries {
            let at = 8 + e * size;
            let (duration, time) = if v1 {
                (be64(elst, at)?, be64(elst, at + 8)? as i64)
            } else {
                (u64::from(be32(elst, at)?), i64::from(be32(elst, at + 4)? as i32))
            };
            let rate = be32(elst, at + if v1 { 16 } else { 8 })?;
            if time == -1 && normal == 0 {
                empty += duration;
            } else if time >= 0 && rate == 0x0001_0000 && normal == 0 {
                (media_time, normal) = (time, 1);
            } else {
                return Err("verschachtelte Schnittliste".into());
            }
        }
    }
    // Wie FFmpeg: leere Zeit von der Film- auf die Spur-Zeitbasis umrechnen (gerundet).
    let empty = (u128::from(empty) * u128::from(scale) + u128::from(movie_scale / 2)) / u128::from(movie_scale);
    const LIMIT: i64 = 1 << 50;
    let empty = i64::try_from(empty).ok().filter(|e| *e < LIMIT).ok_or("Pause zu lang")?;
    if media_time >= LIMIT {
        return Err("Schnittliste ungültig".into());
    }

    let mut samples = Vec::with_capacity(count);
    let mut dts = 0i64;
    for i in 0..count {
        let pts = dts + offsets.as_ref().map_or(0, |o| o[i]) + empty - media_time;
        samples.push(Sample { time: pts as f64 / f64::from(scale), key: key[i] });
        dts += deltas[i];
    }
    Ok(samples)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    }

    fn full(kind: &[u8; 4], version: u8, body: &[u8]) -> Vec<u8> {
        let mut b = vec![version, 0, 0, 0];
        b.extend_from_slice(body);
        boxed(kind, &b)
    }

    fn words(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_be_bytes()).collect()
    }

    /// Ein von Hand gebautes Inhaltsverzeichnis: 6 Bilder zu je 1/30 s (Zeitbasis 90 000),
    /// Schlüsselbilder 1 und 4, und die angegebene Schnittliste.
    fn moov(elst: Option<Vec<u8>>, ctts: Option<Vec<u8>>) -> Vec<u8> {
        let mvhd = full(b"mvhd", 0, &words(&[0, 0, 1000, 200]));
        let mdhd = full(b"mdhd", 0, &words(&[0, 0, 90_000, 18_000]));
        let hdlr = full(b"hdlr", 0, &[words(&[0]), b"vide".to_vec(), vec![0; 12]].concat());
        let stts = full(b"stts", 0, &words(&[1, 6, 3000]));
        let stss = full(b"stss", 0, &words(&[2, 1, 4]));
        let stsz = full(b"stsz", 0, &words(&[100, 6]));
        let mut stbl = [stts, stss, stsz].concat();
        if let Some(ctts) = ctts {
            stbl.extend(ctts);
        }
        let stbl = boxed(b"stbl", &stbl);
        let mdia = boxed(b"mdia", &[mdhd, hdlr, boxed(b"minf", &stbl)].concat());
        let mut trak = Vec::new();
        if let Some(elst) = elst {
            trak.extend(boxed(b"edts", &elst));
        }
        trak.extend(mdia);
        [mvhd, boxed(b"trak", &trak)].concat()
    }

    #[test]
    fn rechnet_zeiten_wie_ffmpeg() {
        let times = |s: &[Sample]| s.iter().map(|s| (s.time * 90_000.0).round() as i64).collect::<Vec<_>>();
        // Ohne Schnittliste: 0, 3000, 6000 … Ticks.
        let s = parse_moov(&moov(None, None)).unwrap();
        assert_eq!(times(&s), [0, 3000, 6000, 9000, 12000, 15000]);
        assert_eq!(s.iter().map(|s| s.key).collect::<Vec<_>>(), [true, false, false, true, false, false]);
        // Leerer Eintrag 22 ms (Film-Zeitbasis 1000) und Medienzeit 60: Start bei 1980 - 60.
        let elst = full(b"elst", 0, &words(&[2, 22, u32::MAX, 0x0001_0000, 180, 60, 0x0001_0000]));
        assert_eq!(times(&parse_moov(&moov(Some(elst), None)).unwrap())[..2], [1920, 4920]);
        // Version 1 mit 64-Bit-Werten, nur ein normaler Eintrag.
        let elst = full(b"elst", 1, &[words(&[1]), 200u64.to_be_bytes().to_vec(), 3000u64.to_be_bytes().to_vec(), words(&[0x0001_0000])].concat());
        assert_eq!(times(&parse_moov(&moov(Some(elst), None)).unwrap())[..2], [-3000, 0]);
        // Bildzeit-Versatz (B-Frames, ctts Version 1 mit negativen Werten).
        let ctts = full(b"ctts", 1, &words(&[2, 1, 6000, 5, (-3000i32) as u32]));
        assert_eq!(times(&parse_moov(&moov(None, Some(ctts))).unwrap())[..3], [6000, 0, 3000]);
        // Zwei normale Einträge oder andere Geschwindigkeiten: lieber ffprobe fragen.
        let elst = full(b"elst", 0, &words(&[2, 100, 0, 0x0001_0000, 100, 9000, 0x0001_0000]));
        assert!(parse_moov(&moov(Some(elst), None)).is_err());
        let elst = full(b"elst", 0, &words(&[1, 100, 0, 0x0002_0000]));
        assert!(parse_moov(&moov(Some(elst), None)).is_err());
        // Kaputte Tabellen und abgeschnittene Blöcke führen zu Err, nie zu einer Panik.
        let full_moov = moov(None, None);
        for cut in [9, 40, 100, full_moov.len() - 3] {
            let _ = parse_moov(&full_moov[..cut]);
        }
        let bad = [full(b"mvhd", 0, &words(&[0, 0, 1000, 200])), boxed(b"trak", &boxed(b"mdia", &full(b"hdlr", 0, &[words(&[0]), b"vide".to_vec()].concat())))].concat();
        assert!(parse_moov(&bad).is_err());
        assert!(parse_moov(&[0, 0, 0, 1, b'm', b'v', b'h', b'd']).is_err());
    }
}
