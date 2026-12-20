// Im Release-Build kein Konsolenfenster.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod config;
mod editor;
mod engine;
mod ffmpeg;
mod gallery;
mod gametarget;
mod hotkey;
mod images;
mod log;
mod mp4;
mod procaudio;
mod recorder;
mod selftest;
mod sound;
mod theme;
mod trim;
mod winutil;

use eframe::egui;
use hotkey::{Action, Binding, Hotkeys};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--selftest") {
        winutil::attach_parent_console();
        std::process::exit(selftest::run(&args[1..]));
    }

    // Im Testmodus (RUSTCLIP_HOME gesetzt) darf eine zweite Instanz laufen: eigener Ordner für
    // Einstellungen, Puffer und Vorschaubilder.
    let dev = config::dev_home().is_some();
    // Endet gerade die vorige Instanz (z. B. beim Neustart nach einem Update), kurz auf sie warten.
    if !dev && !winutil::single_instance(std::time::Duration::from_secs(2)) {
        winutil::message_box("RustClip läuft bereits. Schau in der Taskleiste nach.");
        return;
    }

    log::init(config::buffer_root().join("rustclip.log"));
    log::log("RustClip startet");

    let settings = config::load();
    let engine = engine::Engine::new(settings.clone(), config::buffer_root());
    // Puffer früherer Läufe löschen. Enthält einer eine nicht gespeicherte Aufnahme (Absturz,
    // Windows beendet, Speichern fehlgeschlagen), bleibt er: Die Engine speichert sie nachträglich,
    // sobald sie FFmpeg gefunden hat.
    engine.cleanup_stale_buffers();

    let for_hotkeys = engine.clone();
    let hotkeys = Hotkeys::start(
        Binding::parse(&settings.clip_hotkey).ok().flatten(),
        Binding::parse(&settings.record_hotkey).ok().flatten(),
        move |action| match action {
            Action::Clip => for_hotkeys.request_clip(),
            Action::Record => for_hotkeys.toggle_recording(),
        },
    );
    engine.boot();

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(if dev { "RustClip (Testmodus)" } else { "RustClip" })
        .with_inner_size([1280.0, 800.0])
        .with_min_inner_size([980.0, 640.0]);
    if let Some(icon) = images::decode_png(images::LOGO_PNG) {
        viewport = viewport.with_icon(egui::IconData { rgba: icon.pixels, width: icon.width, height: icon.height });
    }
    // Nur für automatische Tests: Fenster außerhalb des Bildschirms, ohne Taskleisten-Eintrag.
    if dev && std::env::var_os("RUSTCLIP_OFFSCREEN").is_some() {
        viewport = viewport.with_position([30000.0, 30000.0]).with_taskbar(false);
        // z. B. RUSTCLIP_SIZE=1280x1600, um ganze Seiten zu fotografieren.
        let size = std::env::var("RUSTCLIP_SIZE").ok().and_then(|s| {
            let (w, h) = s.split_once('x')?;
            Some([w.parse::<f32>().ok()?, h.parse::<f32>().ok()?])
        });
        if let Some(size) = size {
            viewport = viewport.with_inner_size(size);
        }
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    // Die Engine läuft schon. Öffnet sich das Fenster nicht, muss sie trotzdem sauber enden.
    let engine_exit = engine.clone();
    let result = eframe::run_native(
        "RustClip",
        options,
        Box::new(move |cc| Ok(Box::new(app::App::new(cc, engine, hotkeys)))),
    );
    // Das Fenster ist zu: Ab jetzt darf RustClip wieder starten.
    winutil::release_single_instance();
    if let Err(e) = &result {
        log::log(&format!("Fenster konnte nicht starten: {e}"));
        // Vor dem Warten und der Meldung: Sonst nimmt FFmpeg auf, solange sie offen ist, und der
        // Puffer bleibt liegen.
        engine_exit.shutdown();
    }
    // Bei „Speichern und beenden“ kommt der „Gespeichert“-Ton kurz vor dem Ende: ausklingen
    // lassen (das Fenster ist da schon zu).
    sound::wait_until_quiet(std::time::Duration::from_millis(2500));
    if let Err(e) = result {
        winutil::message_box(&format!("RustClip konnte das Fenster nicht öffnen:\n{e}"));
    }
    log::log("RustClip beendet");
}
