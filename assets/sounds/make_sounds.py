# Erzeugt RustClips eigene Toene (selbst synthetisiert, keine fremden Aufnahmen):
#   gespeichert.wav  knackiger Klick (Clip oder Aufnahme gespeichert)
#   aufnahme.wav     kurzer "Blip" nach oben (normale Aufnahme gestartet)
#   fehler.wav       zwei dunklere Toene nach unten (etwas ging schief)
# Format: 48 kHz, Mono, 16 Bit PCM. Aufruf: python make_sounds.py <zielordner>
import math, struct, sys, wave, pathlib

SR = 48000

def silence(secs):
    return [0.0] * int(secs * SR)

def tone(buf, start, dur, f0, f1, tau, amp, harmonics=((1, 1.0),), attack=0.004):
    """Ton mit weichem Einschwingen und exponentiellem Abklingen, Tonhoehe gleitet f0 -> f1."""
    n0 = int(start * SR)
    n = min(int(dur * SR), len(buf) - n0)
    phase = 0.0
    for i in range(n):
        t = i / SR
        f = f0 * (f1 / f0) ** (min(t, dur) / dur)
        phase += 2 * math.pi * f / SR
        env = min(1.0, t / attack) * math.exp(-t / tau)
        buf[n0 + i] += amp * env * sum(a * math.sin(k * phase) for k, a in harmonics)

def finish(buf, peak_db, fade=0.03):
    nf = int(fade * SR)
    for i in range(nf):
        buf[len(buf) - nf + i] *= 1 - i / nf
    peak = max(abs(x) for x in buf) or 1.0
    gain = 10 ** (peak_db / 20) / peak
    return [x * gain for x in buf]

def write(path, buf):
    with wave.open(str(path), "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(SR)
        w.writeframes(b"".join(struct.pack("<h", max(-32767, min(32767, round(x * 32767)))) for x in buf))

BELL = ((1, 1.0), (2, 0.22), (3, 0.07))
REED = ((1, 1.0), (3, 0.28), (5, 0.10))

def click(buf, start, amp, rng):
    """Ein Klick: kurzer, heller Knack (gefiltertes Rauschen), ein kleiner Ton als Koerper
    und ein weicher Tiefton darunter, damit es satt und nicht duenn klingt."""
    n0 = int(start * SR)
    prev = 0.0
    for i in range(int(0.004 * SR)):                 # Knack: 4 ms, nur die Hoehen des Rauschens
        t = i / SR
        noise = rng.uniform(-1.0, 1.0)
        hp = noise - prev
        prev = noise
        buf[n0 + i] += amp * 0.55 * hp * math.exp(-t / 0.0007)
    tone(buf, start, 0.05, 2300, 1700, 0.006, amp * 0.55, ((1, 1.0),), attack=0.0003)
    tone(buf, start, 0.07, 240, 150, 0.013, amp * 0.70, ((1, 1.0),), attack=0.0008)

def saved():
    """Knackiger Doppelklick wie das Druecken und Loslassen einer Maustaste, nur satter."""
    import random
    rng = random.Random(7)                           # fest: immer dieselbe Datei
    b = silence(0.16)
    click(b, 0.002, 1.0, rng)                        # Druecken
    click(b, 0.058, 0.45, rng)                       # Loslassen, leiser
    return finish(b, -6.0, fade=0.02)

def started():
    b = silence(0.22)
    tone(b, 0.0, 0.20, 660, 990, 0.055, 1.0, ((1, 1.0), (2, 0.15)))
    return finish(b, -8.0)

def failed():
    b = silence(0.52)
    tone(b, 0.00, 0.17, 659.3, 659.3, 0.080, 0.85, REED)  # E5
    tone(b, 0.15, 0.37, 493.9, 493.9, 0.120, 0.95, REED)  # B4
    return finish(b, -6.0)

out = pathlib.Path(sys.argv[1])
out.mkdir(parents=True, exist_ok=True)
for name, make in (("gespeichert", saved), ("aufnahme", started), ("fehler", failed)):
    buf = make()
    write(out / f"{name}.wav", buf)
    print(f"{name}.wav: {len(buf) / SR:.2f} s, Spitze {20 * math.log10(max(abs(x) for x in buf)):.1f} dBFS, Ende {abs(buf[-1]):.4f}")
