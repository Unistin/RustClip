# RustClip im Vergleich: Wie viel Leistung braucht es?

Stand: 19.12.2026. Alle RustClip-Werte sind eigene Messungen auf deinem PC: Windows 11,
RTX 4070 SUPER, 12 Threads, 1920×1080 bei 240 Hz, Systemton an, normaler Desktop, **kein Spiel**.
Die Werte der anderen Apps stammen aus veröffentlichten Tests und Herstellerangaben; die Zahlen in
[ ] verweisen auf die Quellen unten.

**Kurz gesagt**
- **Auf dem Desktop braucht RustClip gefühlt nichts.** Beim Puffern mit 60 fps braucht es zusammen ca. 0,5 % CPU (das Fenster davon unter 0,1 %), bei 240 fps ca. 1,2 %. Der Video-Encoder der Grafikkarte (ein eigener Chip-Teil, nicht die Recheneinheiten der Spiele) ist bei 60 fps zu ca. 11 % ausgelastet.
- **Arbeitsspeicher:** Laut Task-Manager braucht RustClip zusammen ca. 110 MB direkt nach dem Start und ca. 170 MB nach einigen Stunden (Fenster 20–50 MB, FFmpeg 60–150 MB). Medals Support nennt ca. 600 MB für die App im Hintergrund [4],
  Medals Werbung 100–400 MB beim Aufnehmen [3]. RustClip liegt also eher darunter. Unabhängig
  gemessen wurde Medal aber nie, ein sauberer Vergleich fehlt.
- **Hohe Bildraten kosten vor allem den Video-Chip der Grafikkarte**, nicht die CPU: Der Encoder ist bei 60 fps zu ca. 11 %, bei 144 fps zu ca. 27 % und bei 240 fps zu ca. 42 % ausgelastet; die CPU bleibt bei ca. 1 %.
- **Im Spiel ist noch alles offen.** Weder RustClip noch Medal wurden im Spiel gemessen. Jeder
  unabhängig getestete Recorder kostet dort etwas: von ca. 1 fps (Xbox Game Bar) bis ca. 20 %
  (Streamlabs) [1]. RustClip ist gebaut wie die Recorder von NVIDIA und AMD (Bildabgriff über
  Windows, Hardware-Encoder, keine Szene, kein Browser-Fenster) und dürfte eher in deren Nähe
  landen (ShadowPlay ca. −3 %, AMD ReLive −4 bis −7 % [1]). **Das ist eine Einschätzung, keine Messung.**

## 1. Messwerte von RustClip

| Zustand | CPU (ganzer PC) | RAM laut Task-Manager | Video-Encoder (NVENC) | 3D / Kopieren |
|---|---|---|---|---|
| Fenster offen | 0,05–0,09 % | ca. 50 MB direkt nach dem Start, ca. 20 MB nach Stunden | – | – |
| Fenster minimiert | ca. 0,09 % | ca. 50 MB | – | – |
| FFmpeg puffert, 60 fps | 0,35–0,5 % | ca. 60 MB direkt nach dem Start, ca. 150 MB nach 25 min | ca. 11 % | 0,5–2 % |
| FFmpeg puffert, 144 fps | ca. 0,6 % | ca. 60 MB | ca. 27 % | ca. 7 % |
| FFmpeg puffert, 240 fps | ca. 1,1 % | ca. 60 MB | ca. 42 % | ca. 6,5 % |
| Clip speichern (aus deinem Logfile) | – | – | – | 5-min-Clip mit 615 MB: ca. 1,5 s; mit 2,5 GB: ca. 4 s |

Der vom System zugesagte Speicher („Commit“) ist höher, bei FFmpeg 230–510 MB. Das sind vor allem
Reserven des Grafiktreibers, die meist gar nicht im RAM liegen; im Task-Manager zählen sie nicht
zum „Arbeitsspeicher“.

**Wie viele Bilder kommen wirklich an?** Desktop Duplication liefert nur dann ein neues Bild, wenn
sich der Bildschirm ändert. In einem 12-s-Test änderte sich dein Bildschirm ca. 120-mal pro Sekunde.
Bei 240 eingestellten fps bestand die Aufnahme dann etwa zur Hälfte aus doppelten Bildern, bei
60 fps kam jedes Bild an (59 von 60 pro Sekunde). Mehr fps einzustellen, als das Spiel liefert,
macht Clips also nicht flüssiger, nur größer.

So wurde gemessen: Prozessor-Zeit und Speicher der Prozesse über 20 s gemittelt; CPU als Anteil am
ganzen PC (alle 12 Threads = 100 %). Die Grafikkarten-Last stammt aus den Windows-Leistungsindikatoren
„GPU Engine“ pro Prozess: „Video Encode“ ist der eigene Encoder-Chip (NVENC), „3D“ und „Copy“ sind
Bildabgriff und Kopieren. Während der Messung lief deine eigene RustClip-Instanz weiter; ihre Werte
sind nicht mitgezählt.

## 2. Vergleichstabelle

| App | Aufnahme-Methode | Encoder | CPU | RAM | FPS-Verlust im Spiel | Hinweise |
|---|---|---|---|---|---|---|
| **RustClip** | DXGI Desktop Duplication über FFmpeg `ddagrab`, ganzer Monitor, Bilder bleiben auf der GPU | NVENC H.264 (ohne B-Frames); Ton: WASAPI → AAC | FFmpeg 0,5 % (60 fps) bis 1,1 % (240 fps), Fenster unter 0,1 % | laut Task-Manager zusammen ca. 110–170 MB (Fenster 20–50 MB, FFmpeg 60–150 MB) | **noch nicht gemessen** | NVENC ca. 11 % bei 60 fps, 27 % bei 144 fps, 42 % bei 240 fps. Puffer aus 2-s-Stücken auf der Platte; ein Clip wird ohne Neu-Kodierung zusammengefügt. |
| **Medal** | Spielaufnahme laut Support per „Hook“ [5] (die Werbung behauptet das Gegenteil, schwach belegt); Ausweich-Modus Fensteraufnahme; „Desktop Capture“ undokumentiert [5] | NVENC, AMD, Intel Quick Sync oder CPU; H.264, H.265, AV1; 24–144 fps; 3–100 Mbit/s [6] | keine verlässlichen Daten | Werbung: 100–400 MB beim Aufnehmen, ohne Messmethode [3]. Support: ca. 600 MB im Hintergrund [4] | keine unabhängige Messung, auch LTT hat Medal nicht getestet [1]. Medal behauptet ohne Beleg, keine Frames zu kosten [3]; Schätzungen Dritter: 4–8 % (laut Autor ungetestet) [12], 10–20 % (Konkurrent) [13] | Oberfläche ist Electron/Chromium (Medal.exe), Aufnahme im eigenen Prozess MedalEncoder.exe [8]. Der Recorder läuft nur bei laufendem Spiel oder Bildschirmaufnahme [4]. Auto-Clipping braucht mehr Ressourcen [9]. |
| **NVIDIA ShadowPlay / NVIDIA App** | Windows-eigene Capture-Schnittstellen (welche genau, ist undokumentiert) [1][14] | NVENC; H.264, AV1 [2][15] | keine verlässlichen Daten | App ca. 150 MB + Dienst ca. 60 MB, nicht beim Puffern gemessen [16] | ca. −3 % [1]; −2 fps bzw. 2–3 % [2] | Getestet wurde normale Aufnahme, nicht Instant Replay; für Instant Replay nur Nutzertests mit ca. 1–5 % [18][19]. Puffer auf der Platte [15]. |
| **AMD ReLive** | Desktop Duplication (ältere Treiber) bzw. AMF Display Capture [1] | AMD-Hardware-Encoder; AVC, HEVC, AV1 [20] | keine verlässlichen Daten | keine verlässlichen Daten | −4 % (1080p), −7 % (1440p) [1] | Instant Replay bis 20 min, Puffer auf der Platte [20]. |
| **Xbox Game Bar** | nicht öffentlich dokumentiert | nur GPU-Hardware-Encoder [21] | keine verlässlichen Daten | keine verlässlichen Daten | meist ca. −1 fps, der leichteste Recorder im Test [1] | Hintergrundaufnahme ist standardmäßig aus, weil sie Leistung kosten kann [22]. |
| **OBS Studio (Replay Buffer)** | Game Capture (Hook) [23]; Display Capture nutzt dieselbe Technik wie RustClip [24] | Hardware-Encoder, z. B. NVENC [1][26] | keine verlässlichen Daten | Puffer komplett im RAM, wächst mit Bitrate × Länge [25]: bei 20 Mbit/s und 2 min ca. 290 MB nur für den Puffer | normale Aufnahme, leere Szene: NVIDIA −5 % / −19 %, AMD −13 % / −17 % (1080p / 1440p) [1] | OBS setzt auch eine leere Szene auf der GPU zusammen, vermutlich ein Grund für die höheren Verluste [1]. |
| **Steam / Streamlabs** (zur Einordnung) | keine verlässlichen Daten | Hardware-H.264 [1] | keine verlässlichen Daten | keine verlässlichen Daten | Steam −3 bis −5 %; Streamlabs −11 bis −20 % [1] | Bei Streamlabs stoppte der Anti-Cheat von F1 24 die Aufnahme [1]. |

Zu den LTT-Werten [1]: RTX 5060 bzw. RX 9060 XT mit Ryzen 7 7800X3D, drei Spiele (Cyberpunk 2077,
F1 24, RDR2), H.264 per Hardware mit 60 fps und meist 6 Mbit/s, normale Aufnahme statt Replay-Puffer.
Auf deiner RTX 4070 SUPER und mit höheren Bitraten können die Werte anders ausfallen.

## 3. Ehrliches Fazit

### Braucht RustClip mehr Leistung als Medal?
Nach den vorhandenen Zahlen eher nicht. Ein echter Messvergleich ist das aber nicht.
- **RAM:** RustClip braucht laut Task-Manager zusammen ca. 110–170 MB, während es puffert. Medals Support nennt ca. 600 MB für die App im Hintergrund [4], Medals Werbung 100–400 MB beim Aufnehmen [3]. Medals Oberfläche ist ein eingebauter Chromium-Browser (Electron) [8], dazu
  kommt der Aufnahmeprozess.
- **CPU:** RustClip braucht beim Puffern deutlich unter 1 % CPU. Für Medal gibt es keine belastbare Zahl.
- **FPS im Spiel:** Für keine der beiden Apps gibt es eine Messung. Dass Medal keine Frames kostet,
  ist eine Werbeaussage ohne Beleg [3].

### Braucht RustClip „gar keine Leistung“?
- **Auf dem Desktop:** praktisch ja, das ist gemessen.
- **Im Spiel:** Das kann niemand versprechen. Unabhängig gemessen kosten Game Bar ca. 1 fps,
  ShadowPlay ca. 3 %, Steam 3–5 %, ReLive 4–7 %, OBS 5–19 % und Streamlabs 11–20 % [1].

### Wo RustClip schlechter sein könnte
1. **Spiele mit 100 % GPU-Last.** Desktop Duplication holt die Bilder beim Windows-Compositor ab.
   Kommt das Programm nicht hinterher, fasst Windows Bilder zusammen [34]. Dann kann der Clip ruckeln
   oder doppelte Bilder enthalten, auch wenn die FPS im Spiel gleich bleiben. OBS und Medal
   beschreiben dasselbe Problem [9][27].
2. **Sehr hohe Bildraten.** Die Last des Video-Encoders steigt ungefähr mit der Bildrate (60 fps ca. 11 %, 240 fps ca. 42 %). Er ist ein eigener Chip-Teil, aber die RTX 4070 SUPER hat nur einen [33]: Wer nebenbei streamt oder mit NVIDIA aufnimmt, teilt ihn. Außerdem bekommt die Bildschirmaufnahme nur so viele neue Bilder, wie sich der Bildschirm ändert (siehe Abschnitt 1). Ob RustClip in einem Spiel mit echten 240 fps jedes Bild erwischt, ist nicht gemessen.
3. **Farbumwandlung auf den Recheneinheiten des Spiels.** RustClip gibt die Bilder als RGB an NVENC.
   RGB-Eingang wandelt NVENC laut NVIDIA intern per CUDA um, also auf denselben Kernen, die das Spiel
   nutzt; NVIDIA nennt den Effekt minimal, ohne Zahl [32].
4. **Kein Game-Hook.** RustClip filmt immer den ganzen Monitor, also auch Benachrichtigungen und
   Alt-Tab. Gegenpunkt: Ein Hook greift ins Spiel ein und verträgt sich teils nicht mit Anti-Cheat
   und Overlays [1][5]; dieses Problem hat RustClip nicht.
5. **Frame Generation.** Auf RTX-50-Karten sieht Desktop Duplication die zusätzlich erzeugten Bilder
   nicht [1][35]. Auf deiner RTX 4070 SUPER ist das nicht getestet.
6. **Verkleinern.** Ist der Monitor größer als die gewählte Auflösung (z. B. 1440p → 1080p), holt
   RustClip jedes Bild in den Arbeitsspeicher und skaliert auf der CPU. Dann steigt die CPU-Last.
7. **Läuft immer mit.** RustClip puffert, solange es läuft (man kann es pausieren). Medal startet
   seinen Recorder nur bei laufendem Spiel [4]. Bei 20 Mbit/s schreibt RustClip dauernd ca.
   2,5 MB/s auf die Platte, rund 9 GB pro Stunde; NVIDIA und AMD puffern ebenfalls auf der Platte
   [15][20], OBS im RAM [25].
8. **Neustart der Aufnahme.** Bricht die Bildschirmaufnahme ab (Wechsel ins exklusive Vollbild,
   Auflösungswechsel, UAC-Abfrage, Grafiktreiber), startet RustClip sie nach 2 s neu, aber der
   Puffer beginnt dann von vorn. Ein Clip direkt danach ist entsprechend kürzer.

### Wo RustClip wahrscheinlich besser ist
- Keine Szenen-Komposition auf der GPU wie bei OBS und OBS-basierten Apps [1][28].
- Kein Eingriff ins Spiel, also keine Konflikte mit Anti-Cheat oder Overlays.
- Ein Clip wird ohne Neu-Kodierung in Sekundenbruchteilen gespeichert; der RAM-Bedarf wächst nicht
  mit der Cliplänge (anders als bei OBS [25]).
- Das Fenster braucht 20–50 MB. Medal nutzt einen eingebauten Chromium-Browser (Electron) [8], die NVIDIA App ca. 150 + 60 MB [16].

## 4. Was im echten Spiel noch gemessen werden müsste

Ein erster Test im Spiel ist gemacht (Cyberpunk 2077, RTX 4070 SUPER, siehe README, Abschnitt
„Beim Zocken gemessen“): RustClip brauchte 0,8 % CPU, 123 MB Arbeitsspeicher und 0,8 % der
3D-Leistung, und die 3D-Last des Spiels war mit und ohne RustClip gleich (76,7 % / 76,4 %).
FPS, 1%-Lows und der direkte Vergleich mit Medal fehlen noch:

1. Ein Spiel mit eingebautem Benchmark (z. B. Cyberpunk 2077 oder RDR2 wie bei LTT [1]), je 3
   Durchgänge: nichts läuft / RustClip puffert / Medal puffert mit denselben Einstellungen
   (Auto-Clipping aus [9]) / optional NVIDIA Instant Replay.
2. Zwei Lastfälle: GPU voll ausgelastet (kein FPS-Limit) und mit FPS-Limit.
3. Messen: Ø-FPS und 1%-Lows (PresentMon oder CapFrameX), CPU und RAM aller beteiligten Prozesse
   (bei Medal auch alle Electron-Hilfsprozesse und MedalEncoder.exe), NVENC-Last (`nvidia-smi dmon -s u`).
4. Clips prüfen: fehlen Bilder oder sind welche doppelt?
5. Sonderfälle: exklusives Vollbild gegen randloses Fenster, Alt-Tab, 144/240 fps, Frame Generation.

## 5. Quellen
1. LTT Labs, „Your Screen Recorder Wants to Steal Your Frames!“, 24.08.2026 (Update 01.09.2026): https://www.lttlabs.com/articles/2026/08/24/your-screen-recorder-wants-to-steal-your-frames
2. TechSpot, Leistungstest der NVIDIA App, 25.06.2026: https://www.techspot.com/review/3140-nvidia-app-performance/
3. Medal, Werbeseite Low-CPU Game Recording, 29.10.2026: https://medal.tv/learn/low-cpu-game-recording
4. Medal-Support-Forum, Antwort eines Admins, 10.02.2025: https://support.medal.tv/support/discussions/topics/48000566594
5. Medal-Support, „Black Clips / Stuck in 1 frame“, 18.11.2025: https://support.medal.tv/support/solutions/articles/48000922110-black-clips-black-screen
6. Medal-Support, „Video Quality Settings Guide“: https://support.medal.tv/support/solutions/articles/48001159618-video-quality-settings-guide
7. Medal-Changelog 2024: https://medal.tv/blog/posts/medal-changelog-updates-2024
8. Medal-Changelog 2025 (Electron/Chromium): https://medal.tv/blog/posts/medal-changelog-updates-2025
9. Medal-Support, „Low Framerate (FPS), lag, or Choppy Clips“, 01.09.2026: https://support.medal.tv/support/solutions/articles/48000922094-low-framerate-fps-lag-or-choppy-clips
10. Medal-Support, „What is the Recording Buffer?“ (2022, schwach belegt): https://support.medal.tv/support/solutions/articles/48001165759
11. Trustpilot, Bewertungen zu Medal: https://www.trustpilot.com/review/medal.tv
12. gamerhardware.org, 18.07.2026 (laut Autor ungetestet): https://gamerhardware.org/how-to-record-gameplay-pc/
13. Eklipse (Konkurrenzprodukt), 26.11.2026: https://blog.eklipse.gg/tools/best-clipping-software-gaming-ranked-fps-speed.html
14. NVIDIA Capture SDK (NVFBC abgekündigt): https://developer.nvidia.com/capture-sdk
15. NVIDIA App, Release Highlights: https://www.nvidia.com/en-eu/software/nvidia-app/release-highlights
16. TechPowerUp, Test der NVIDIA App v1.0, 12.11.2024: https://www.techpowerup.com/review/nvidia-app-v1-0/2.html
17. OBS-Forum, NVIDIA Share gegen OBS, 2017: https://obsproject.com/forum/threads/obs-using-15-more-cpu-than-nvidia-share-shadowplay-at-4k-but-configured-the-same.74818/
18. NVIDIA-Forum, Nutzertest Instant Replay: https://www.nvidia.com/en-us/geforce/forums/game-ready-drivers/13/415466/performance-hit-when-recording-with-shadowplay-gef/
19. X-Post, Nutzertest Instant Replay in CS2, 20.07.2026: https://x.com/ThourCS2/status/2079203844417015978
20. AMD-Support DH3-023 (Record & Instant Replay): https://www.amd.com/en/resources/support-articles/faqs/DH3-023.html
21. Xbox-Support, Hardware-Anforderungen für Aufnahmen: https://support.xbox.com/en-US/help/friends-social-activity/share-socialize/pc-hardware-requirements-for-capturing
22. Xbox Wire, Tipps zu Game DVR, 14.10.2016: https://news.xbox.com/en-us/2016/10/14/tips-on-windows-10-and-game-dvr-optimization/
23. OBS Knowledge Base, Game Capture Source: https://obsproject.com/kb/game-capture-source
24. OBS-Wiki, Laptop Troubleshooting: https://github.com/obsproject/obs-studio/wiki/laptop-troubleshooting
25. OBS-Quellcode, Speicherschätzung des Replay Buffers: https://github.com/obsproject/obs-studio/blob/master/frontend/settings/OBSBasicSettings.cpp
26. OBS-Forum, Nutzertest Replay Buffer, 25.02.2024: https://obsproject.com/forum/threads/10-fps-drop-just-by-running-obs.173570/
27. OBS Knowledge Base, Encoding Performance Troubleshooting: https://obsproject.com/kb/Encoding-Performance-Troubleshooting
28. Overwolf: https://overwolf.com/our-commitment/
29. SteelSeries Moments: https://support.steelseries.com/hc/en-us/articles/34379494702349-How-to-Enable-Moments-Capture-Mode
30. Insights Capture v3: https://insights.gg/v3-updates
31. Puget Systems, Leistungstest von Parsec, 05.11.2025: https://www.pugetsystems.com/labs/articles/effects-of-parsec-remote-desktop-on-workstation-performance/
32. NVIDIA Video Codec SDK 13.0, Programming Guide, Abschnitt 6.4: https://docs.nvidia.com/video-technologies/video-codec-sdk/13.0/nvenc-video-encoder-api-prog-guide/index.html
33. NVIDIA Encode/Decode Support Matrix: https://developer.nvidia.com/video-encode-and-decode-gpu-support-matrix-new
34. Microsoft, Desktop Duplication API: https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/desktop-dup-api
35. OBS GitHub Issue #13719 (Frame Generation), 30.07.2026: https://github.com/obsproject/obs-studio/issues/13719

Belege im Code: Bildabgriff und Encoder-Befehlszeile in `src/ffmpeg.rs` (`recorder_args`),
Neustart nach Fehlern in `src/engine.rs`, Bildrate 10–240 fps in `src/config.rs`.
