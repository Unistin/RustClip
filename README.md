# RustClip – Clipping-Tool in Rust

RustClip läuft im Hintergrund und hält die letzten Minuten deines Bildschirms samt PC-Sound
in einem Puffer. Drückst du den Clip-Hotkey (Standard: **F8**), landen genau diese letzten
Minuten als MP4 in deinem Ordner (Standard: **Downloads**). Zusätzlich kannst du eine normale
Aufnahme starten und stoppen (Standard: **F9**), so lange du willst.

## Starten

1. FFmpeg muss installiert sein: `winget install Gyan.FFmpeg` in PowerShell, oder `ffmpeg.exe`
   neben `rustclip.exe` legen. RustClip bringt FFmpeg nicht mit (siehe „Lizenz“).
2. `rustclip.exe` starten. Nach etwa einer Sekunde steht auf der Startseite „BEREIT“.
3. Etwas Cooles passiert → **F8** drücken. Ein kurzer Ton bestätigt den gespeicherten Clip.

Das Fenster darf minimiert sein, die Hotkeys wirken überall, auch im Spiel.
**Fenster schließen beendet RustClip.** Läuft gerade eine Aufnahme, fragt RustClip vorher,
ob sie gespeichert werden soll. Wird gerade noch etwas gespeichert, wartet RustClip damit und
schließt sich danach von selbst. Klappt das Speichern nicht, sagt RustClip Bescheid, statt still
zu verschwinden.

## Das Fenster

| Seite | Was du dort findest |
|---|---|
| **Start** | Status (bereit / Aufnahme läuft / pausiert), große Knöpfe „Clip speichern“ und „Aufnahme starten/stoppen“, die letzten Clips, Schnell-Einstellungen für Clip-Länge, Bildrate und Qualität |
| **Clips** | Die neuesten 300 Clips und Aufnahmen als Galerie mit Vorschaubild, Länge, Datum und Größe (die Gesamtzahl steht dabei). Filter „Alle / Clips / Aufnahmen“. Klick = abspielen, „✂ Kürzen“ (oben rechts auf dem Bild) = Anfang oder Ende abschneiden, 📂 = im Ordner zeigen, 🗑 = in den Papierkorb. Passt eine Datei nicht in den Papierkorb, fragt Windows vorher, ob sie endgültig gelöscht werden soll. Rechtsklick öffnet dasselbe als Menü. |
| **Einstellungen** | Alles Weitere, siehe unten |

Unten links steht immer der aktuelle Zustand samt Hotkeys und ein Knopf zum Pausieren
(gesperrt, solange eine normale Aufnahme läuft).

## Clips kürzen

Auf einem Clip „✂ Kürzen“ (oder Rechtsklick → „Kürzen …“). Oben stehen das erste und das letzte
Bild des Ausschnitts, darunter die Zeitleiste mit Filmstreifen: Griffe ziehen, die Mitte
verschiebt den ganzen Ausschnitt, ein Klick daneben setzt den näheren Griff (ein Klick auf einen
Griff wählt ihn nur aus). ◀ ▶ und die Pfeiltasten gehen einen Schritt weiter (mit Umschalt
größere Schritte).

- **Schnell, ohne Qualitätsverlust** (Standard): Die Daten werden nur kopiert, fertig in
  Sekunden. Der Start rastet dafür an Schnittpunkten (Schlüsselbildern) ein, bei RustClip-Clips
  alle 2 Sekunden; das Ende ist bildgenau. (Ausnahme: Videos aus anderen Programmen mit
  B-Bildern. Da kann das Ende ein paar Bilder danebenliegen; der Editor sagt es dann.)
- **Bildgenau**: Beginnt genau beim gewählten Bild. Der Ausschnitt wird dafür neu berechnet
  (mit dem Encoder der Aufnahme, sonst x264), in fast gleicher Qualität. Bei Videos mit B-Bildern
  wird auch dann neu berechnet, wenn der Start auf einem Schnittpunkt liegt (außer der Ausschnitt
  reicht bis zum Ende), damit auch das Ende genau stimmt.

Gespeichert wird immer als neue Datei neben dem Original („…_gekürzt.mp4“). Am Schluss steht kurz
„Wird fertig geschrieben …“: FFmpeg ordnet die Datei dann noch fürs schnelle Abspielen um. Auf
Wunsch kommt das Original danach in den Papierkorb. Abbrechen geht jederzeit, halbe Dateien
bleiben nicht liegen. Beendet man RustClip mitten im Speichern, wartet es darauf und zeigt den
Fortschritt; im Dialog lässt sich das Kürzen abbrechen oder das Beenden zurücknehmen.

## Einstellungen (werden sofort übernommen und gespeichert)

| Einstellung | Bedeutung |
|---|---|
| Hotkeys | Je einer für „Clip speichern“ und „Aufnahme starten/stoppen“. „Ändern“ klicken und die Wunschtaste drücken: jede Taste, auch mit Strg/Alt/Umschalt/Win, und jede Maustaste außer links/rechts (Mausrad-Klick, Seitentasten Maus 4 / Maus 5). Esc bricht ab. |
| Clip-Länge | Wie viel vor dem Tastendruck im Clip landet: Schnellwahl 15 s bis 20 min oder frei von 5 Sekunden bis 60 Minuten. Kostet keine Leistung, nur Platz im Puffer. |
| Bildrate | 30, 60, 120, 144, 165, 240 FPS oder ein eigener Wert (10–240). Mehr FPS, als das Spiel selbst schafft, machen Clips nicht flüssiger: Die fehlenden Bilder werden dann nur verdoppelt. |
| Qualität | Niedrig / Mittel / Hoch / Sehr hoch. Die Bitrate passt sich der Bildrate und Auflösung an (Hoch = 20 Mbit/s bei 1080p60). |
| Auflösung | Bildschirm-Auflösung (empfohlen, alles auf der GPU) oder höchstens 1080p/720p (verkleinert per CPU, kostet etwas Leistung). Es wird nie hochskaliert. |
| Encoder | Automatisch = beste GPU (NVIDIA/AMD/Intel). CPU (x264) nur als Notlösung. |
| Ton | PC-Sound mit aufnehmen: entweder alles, was über das Standard-Wiedergabegerät läuft, oder **nur das Spiel** (ohne Discord, Musik und Sprachchats). „Nur das Spiel“ nimmt den Ton des Programms im Vordergrund auf, samt der Prozesse, die es startet. Ein Programm im Vollbild bleibt das Spiel, auch wenn man mit Alt+Tab kurz zu Discord oder in den Browser wechselt, bis ein anderes Vollbild-Programm vorn ist oder es endet. Nie das Spiel sind: Desktop, Taskleiste, Startmenü, Game Bar und andere Teile von Windows, RustClip selbst, Sprachchats und Musik (Discord, Claude, Spotify, Teams, Zoom, TeamSpeak …) und Launcher (Steam, Epic, Battle.net …). Wer sie anklickt, behält das bisherige Spiel, auch im Fenster. Braucht Windows 10 Version 2004 oder neuer; sonst nimmt RustClip den ganzen PC-Sound und sagt das. |
| Signale | Eigene Töne beim Speichern, beim Start einer Aufnahme und bei Fehlern (abschaltbar). Als Clip-Sound geht auch ein eigener Sound (MP3, WAV, OGG, M4A …; davon die ersten 5 Sekunden) oder die Windows-Töne (dann auch beim Start einer Aufnahme und bei Fehlern). „Anhören“ spielt ihn vor. |
| Speicherort | Beliebiger Ordner, „Downloads“ setzt den Standard zurück. |

Bildrate, Qualität, Auflösung, Encoder und Ton starten die Aufnahme neu (der Puffer füllt sich
dann von vorn) und sind deshalb gesperrt, solange eine normale Aufnahme läuft.

Die Einstellungen liegen in `%APPDATA%\RustClip\config.toml` (eine unlesbare Datei wird vorher als
`config.broken.toml` gesichert), das Logfile in `%TEMP%\RustClip\rustclip.log` (ab 1 MB wird es zu
`rustclip.old.log`), die Vorschaubilder in `%LOCALAPPDATA%\RustClip\thumbs`. Ein eigener Clip-Sound liegt als kurze
WAV-Kopie in `%APPDATA%\RustClip\sounds`.

## Warum es kaum Leistung braucht

- Bildschirmaufnahme (Desktop Duplication) und H.264-Kodierung (NVENC) laufen komplett auf der
  Grafikkarte; die Bilder gehen nicht durch den Arbeitsspeicher oder die CPU.
- FFmpeg schreibt einen Ringpuffer aus 2-Sekunden-Stücken auf die Platte; RustClip löscht
  laufend die alten. Der Arbeitsspeicher wächst also nicht mit der Clip-Länge.
- Beim Clippen wird nichts neu kodiert, die Stücke werden nur zusammengefügt (ein 10-s-Clip dauert
  ca. 0,15 s, ein 5-Minuten-Clip mit 2,5 GB ca. 4 s).
- Eine normale Aufnahme nutzt denselben Puffer: Sie kostet keinen zweiten Encoder.
- Das Fenster zeichnet nur neu, wenn sich etwas ändert.

Gemessen auf deinem PC (RTX 4070 SUPER, 1080p, Ton an, Desktop ohne Spiel; CPU = Anteil am
ganzen PC):

| Zustand | CPU | Video-Encoder der Grafikkarte (NVENC) |
|---|---|---|
| Fenster, offen oder minimiert | unter 0,1 % | – |
| Puffern mit 60 FPS | ca. 0,5 % | ca. 11 % |
| Puffern mit 144 FPS | ca. 0,6 % | ca. 27 % |
| Puffern mit 240 FPS | ca. 1,1 % | ca. 42 % |

Arbeitsspeicher laut Task-Manager: zusammen ca. 110 MB direkt nach dem Start und ca. 170 MB nach
einigen Stunden (Fenster 20–50 MB, FFmpeg 60–150 MB), egal wie lang die Clips sind. Medal braucht
laut seinem eigenen Support ca. 600 MB im Hintergrund.

### Beim Zocken gemessen (Cyberpunk 2077)

Cyberpunk 2077 auf einer RTX 4070 SUPER, Grafik hoch, DLSS Super Resolution (Transformer-Modell),
ohne Frame Generation. RustClip mit 1080p, 60 FPS, Qualität „Ultra“, Ton an, 10 Minuten Puffer.
Erst 7 Minuten gespielt, während RustClip puffert, dann 9 Minuten mit pausiertem RustClip, in
ähnlichen Szenen; alle 10 Sekunden ein Messwert (Windows-Leistungsindikatoren).

| Was RustClip (Programm + FFmpeg) braucht | Durchschnitt | Spitze |
|---|---|---|
| CPU (Anteil am ganzen PC) | 0,8 % | 1,8 % |
| Arbeitsspeicher (wie im Task-Manager) | 123 MB | 127 MB |
| 3D-Leistung der Grafikkarte | 0,8 % | 1,8 % |
| Video-Encoder der Grafikkarte (eigener Chip) | 21 % | 25 % |
| Grafikspeicher | 300 MB | 307 MB |

| Grafiklast von Cyberpunk | RustClip puffert | RustClip pausiert |
|---|---|---|
| 3D-Last des Spiels | 76,7 % | 76,4 % |

Das Spiel bekam also mit und ohne RustClip gleich viel Grafikleistung. Der Video-Encoder ist ein
eigener Teil der Grafikkarte, seine Last nimmt dem Spiel keine Bilder weg; im Spiel hat er mehr zu
tun als auf dem Desktop (21 % statt 11 %), weil sich das Bild ständig ändert. Spürbar werden könnten
am ehesten die etwa 300 MB Grafikspeicher, auf Karten mit wenig Grafikspeicher (z. B. 8 GB) in
Spielen, die ihn ganz ausreizen. Nicht gemessen sind FPS und 1%-Lows (dafür braucht es PresentMon
oder CapFrameX); Ergebnisse von schwächeren PCs sind willkommen.

Ein ausführlicher Vergleich mit Medal, ShadowPlay, AMD ReLive, Xbox Game Bar und OBS steht in
[Leistungsvergleich.md](Leistungsvergleich.md).

## Robustheit

- Stürzt FFmpeg ab oder hängt die Aufnahme (z. B. nach Standby oder einem Wechsel der
  Bildschirmauflösung), startet RustClip sie selbst neu, mit wachsender Pause (2 s bis 30 s) und
  ohne je aufzugeben. Solange Windows den sicheren Desktop zeigt (UAC-Abfrage, Sperrbildschirm),
  wartet RustClip damit.
- Bricht FFmpeg während einer normalen Aufnahme ab, speichert RustClip den Teil bis dahin und nimmt
  danach als „…_Teil2“ weiter auf.
- Lässt sich eine Aufnahme nicht speichern (z. B. Platte voll), bleiben die Rohdaten erhalten, und
  RustClip speichert sie beim nächsten Start nach. Das gilt auch, wenn RustClip abstürzt.
- Clips, die beim Beenden noch warten, werden noch fertig gespeichert.
- Liefert ein Grafikkarten-Encoder bei „Automatisch“ gar kein Bild, probiert RustClip den nächsten.
- Fehlt FFmpeg, sucht RustClip alle paar Sekunden danach (auch in den Ordnern von winget).
- Halbfertige Dateien eines abgebrochenen Speichervorgangs räumt RustClip beim nächsten Start auf:
  Was sich noch abspielen lässt, bleibt als „Wiederhergestellt“ erhalten, Kaputtes wird gelöscht.

## Grenzen des Prototyps

- Nur PC-Sound, **kein Mikrofon**.
- „Nur das Spiel“ rät, welches Programm das Spiel ist: Spielt man im Fenster und wechselt in den
  Browser oder ein anderes Programm, das nicht auf der Liste oben steht, nimmt RustClip ab da
  dessen Ton auf, bis das Spiel wieder vorn ist (im Vollbild nicht). Ein Browser zählt dabei mit
  allen Tabs.
- Nimmt den ganzen ersten Bildschirm auf (`monitor = 0` in der config.toml für andere Bildschirme),
  also auch Benachrichtigungen und Alt-Tab, nicht nur das Spiel.
- Kein Tray-Icon: zum Weiterlaufen das Fenster minimieren, nicht schließen.
- Der Puffer liegt auf der Festplatte (`%TEMP%\RustClip`, bei 20 Mbit/s ca. 2,5 MB/s Schreiblast).
- AMD- und Intel-Encoder sind eingebaut, aber mangels Hardware nicht getestet.
- Startet die Aufnahme neu (Wechsel ins exklusive Vollbild, Auflösungswechsel, UAC-Abfrage,
  Absturz), beginnt der Puffer von vorn: Ein Clip direkt danach ist entsprechend kürzer.
- Die Bildschirmaufnahme bekommt nur so viele neue Bilder, wie sich der Bildschirm wirklich ändert.
  Ob sie bei einem Spiel mit echten 240 FPS jedes Bild erwischt, ist nicht gemessen.
- Die Maustasten als Hotkey behalten zusätzlich ihre normale Funktion (z. B. „Zurück“ im Browser).
- Bei „Alles, was du hörst“ kommen die Töne aus den Lautsprechern und landen deshalb, wie jeder
  PC-Sound, auch im Puffer (bei „Nur das Spiel“ nicht):
  Ein späterer Clip, der diesen Moment noch enthält, hat den Clip-Sound mit drin, und eine normale
  Aufnahme beginnt mit ihrem eigenen Startton.

## Selbst bauen

Voraussetzung: Rust (rustup). Dann im Projektordner:

```powershell
powershell -ExecutionPolicy Bypass -File .\build.ps1
```

Das Skript kümmert sich um drei Stolpersteine der schlanken GNU-Toolchain ohne Visual Studio:
kurzer Build-Ordner (Windows-Pfadlimit), `llvm-dlltool` statt GNU-dlltool und `rust-lld` als Linker.

Selbsttest ohne Fenster: 20 s aufnehmen, dann per simuliertem Tastendruck (F23/F24) eine 6-s-Aufnahme
und einen 10-s-Clip speichern. PowerShell wartet nicht von selbst auf Fenster-Programme, deshalb so:

```powershell
$p = Start-Process .\rustclip.exe -ArgumentList '--selftest','20','10','C:\Temp\clips','--hotkey','--record','6' -NoNewWindow -Wait -PassThru; $p.ExitCode
```

Ergebnis: 0 = alles gespeichert, 1 = etwas ist fehlgeschlagen, 2 = falscher Aufruf (dann steht die
Hilfe in der Ausgabe).

Testmodus mit eigenem Ordner für Einstellungen, Puffer und Vorschaubilder (darf neben der
normalen Instanz laufen): Umgebungsvariable `RUSTCLIP_HOME` auf einen Ordner setzen.

Download-Paket für ein GitHub-Release (nach `build.ps1`): `release.ps1` legt
`release\RustClip-<Version>-windows-x64.zip` an, mit RustClip.exe, README und den Lizenzen.

## Lizenz

RustClip steht unter der [MIT-Lizenz](LICENSE): Du darfst es frei benutzen, ändern und
weitergeben, auch kommerziell, solange der Lizenztext dabei bleibt. Es gibt keine Garantie.

- **Bibliotheken:** `rustclip.exe` enthält Rust-Bibliotheken unter MIT, Apache-2.0 und
  ähnlichen freien Lizenzen. Ihre Lizenztexte stehen in
  [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md) und gehören zu jeder weitergegebenen Exe dazu.
- **FFmpeg** wird nicht mitgeliefert: RustClip startet ein separat installiertes `ffmpeg.exe`
  als eigenes Programm. FFmpeg steht unter LGPL/GPL (je nach Build). Wer RustClip zusammen mit
  einem `ffmpeg.exe` weitergibt, muss dessen Lizenz beilegen und sagen, wo es den Quellcode gibt
  (bei den Builds von gyan.dev steht das auf deren Seite).
- **Schrift:** Segoe UI wird aus Windows geladen und nicht mitgeliefert.
- **Logo und Töne** (`assets/`) gehören zum Projekt und stehen ebenfalls unter der MIT-Lizenz.

## Aufbau

| Datei | Aufgabe |
|---|---|
| `src/main.rs` | Start, Einzelinstanz, Fenster |
| `src/app.rs` | Das Fenster: Seitenleiste, Startseite, Galerie, Einstellungen |
| `src/theme.rs` | Farben, Schriften und selbst gezeichnete Bausteine |
| `src/engine.rs` | Steuerzentrale: Aufnahme starten/überwachen/neu starten, Clips und Aufnahmen speichern |
| `src/recorder.rs` | FFmpeg-Prozess, Ringpuffer, Aufräumen |
| `src/ffmpeg.rs` | FFmpeg finden, Encoder testen, Befehlszeilen, Clips zusammenfügen, Vorschaubilder |
| `src/sound.rs` | Töne: RustClips eigene, ein eigener Clip-Sound oder die von Windows |
| `src/audio.rs` | PC-Sound (WASAPI-Loopback oder nur das Spiel) → 48 kHz Stereo, Lücken und Uhren-Drift ausgleichen |
| `src/procaudio.rs` | Prozess-Loopback: der Ton eines einzelnen Programms samt Kindprozessen |
| `src/gametarget.rs` | Welches Programm ist das Spiel (Vordergrund, Vollbild, Ausnahmen) |
| `src/gallery.rs` | Clip-Galerie: Ordner lesen, Vorschaubilder im Hintergrund erzeugen |
| `src/editor.rs` | Seite „Clip kürzen“: Vorschaubilder, Zeitleiste, Griffe, Speichern |
| `src/trim.rs` | Kürzen: Video lesen (Bilder, Schlüsselbilder), Schnitt planen, FFmpeg schneiden lassen |
| `src/mp4.rs` | Bildzeiten aus dem Inhaltsverzeichnis der MP4-Datei, ohne die Videodaten zu lesen (auch stundenlange Aufnahmen öffnen sofort) |
| `src/hotkey.rs` | Globale Hotkeys für Tastatur und Maus |
| `src/images.rs` | PNG lesen (Logo, Vorschaubilder) |
| `src/winutil.rs` | Windows-Helfer (Job-Objekt, Papierkorb, Bildschirm, Einzelinstanz …) |
| `src/config.rs` | Einstellungen |
| `src/selftest.rs` | Test ohne Fenster |


<img width="1024" height="1024" alt="image-1797550814137" src="https://github.com/user-attachments/assets/daa89a37-c0e9-466e-b912-bf8b835a6c68" />
