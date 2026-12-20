//! Bettet das App-Icon (assets/rustclip.ico) als Windows-Ressource in rustclip.exe ein.
//! Dafür braucht es weder rc.exe noch windres: Die .res-Datei wird hier direkt geschrieben,
//! und die Linker (rust-lld, lld-link, link.exe) nehmen .res-Dateien unverändert an.

use std::env;
use std::fs;
use std::path::PathBuf;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const LANG_EN_US: u16 = 0x0409;

fn main() {
    println!("cargo:rerun-if-changed=assets/rustclip.ico");
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let ico = fs::read("assets/rustclip.ico").expect("assets/rustclip.ico fehlt");
    let res = ico_to_res(&ico).unwrap_or_else(|e| panic!("assets/rustclip.ico: {e}"));
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR fehlt")).join("rustclip.res");
    fs::write(&out, res).expect("rustclip.res nicht schreibbar");
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

fn u16_at(b: &[u8], i: usize) -> Result<u16, String> {
    b.get(i..i + 2).map(|s| u16::from_le_bytes([s[0], s[1]])).ok_or_else(|| "Datei zu kurz".into())
}

fn u32_at(b: &[u8], i: usize) -> Result<u32, String> {
    b.get(i..i + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| "Datei zu kurz".into())
}

/// Ein Eintrag im .res-Format: 32-Byte-Kopf mit Typ- und Namensnummer, dann die Daten (auf 4 Bytes aufgefüllt).
fn push_resource(out: &mut Vec<u8>, type_id: u16, name_id: u16, memory_flags: u16, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // DataSize
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&[0xFF, 0xFF]);
    out.extend_from_slice(&type_id.to_le_bytes());
    out.extend_from_slice(&[0xFF, 0xFF]);
    out.extend_from_slice(&name_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&memory_flags.to_le_bytes());
    out.extend_from_slice(&LANG_EN_US.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

/// Wandelt eine .ico-Datei in RT_ICON-Einträge (je Größe einer) plus eine RT_GROUP_ICON-Gruppe um.
fn ico_to_res(ico: &[u8]) -> Result<Vec<u8>, String> {
    if u16_at(ico, 0)? != 0 || u16_at(ico, 2)? != 1 {
        return Err("keine ICO-Datei".into());
    }
    let count = u16_at(ico, 4)? as usize;
    if count == 0 {
        return Err("enthält keine Bilder".into());
    }
    // Ein leerer Eintrag (32 Bytes) am Anfang kennzeichnet eine 32-Bit-.res-Datei.
    let mut res = vec![0u8; 32];
    res[4] = 0x20; // HeaderSize = 32
    res[8..10].copy_from_slice(&[0xFF, 0xFF]); // Typ: Nummer 0
    res[12..14].copy_from_slice(&[0xFF, 0xFF]); // Name: Nummer 0
    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes()); // reserviert
    group.extend_from_slice(&1u16.to_le_bytes()); // Typ 1 = Icon
    group.extend_from_slice(&(count as u16).to_le_bytes());
    for i in 0..count {
        let e = 6 + 16 * i;
        let entry = ico.get(e..e + 16).ok_or("Verzeichnis zu kurz")?;
        let size = u32_at(ico, e + 8)? as usize;
        let offset = u32_at(ico, e + 12)? as usize;
        let data = ico.get(offset..offset + size).ok_or("Bilddaten fehlen")?;
        let id = (i + 1) as u16;
        push_resource(&mut res, RT_ICON, id, 0x1010, data);
        // Breite, Höhe, Farben, reserviert, Ebenen, Bits, Größe (12 Bytes) + Ressourcen-Nummer.
        group.extend_from_slice(&entry[..12]);
        group.extend_from_slice(&id.to_le_bytes());
    }
    push_resource(&mut res, RT_GROUP_ICON, 1, 0x1030, &group);
    Ok(res)
}
