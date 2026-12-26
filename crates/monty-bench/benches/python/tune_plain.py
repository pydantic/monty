"""In the Hall of the Mountain King, getting faster, synthesised in pure Python.

This is the code that runs in the sandbox in `monty-cloudflare/play_tune_compute.py`. There `rate` is an input
and `play` is a host function; here both are defined at the top, with `play` only counting samples, so the file
runs on its own under CPython or Monty to measure the synthesis.
"""

import math

rate = 11025
total = 0


def play(note: str, sound: list[float]) -> None:
    global total
    total += len(sound)


NAMES = ['C', 'C#', 'D', 'D#', 'E', 'F', 'F#', 'G', 'G#', 'A', 'A#', 'B']
# (relative volume, how fast it fades) for each harmonic, which is what makes it sound like a piano not a beep
HARMONICS = [(1.0, 3.0), (0.5, 4.5), (0.25, 6.0), (0.12, 7.5), (0.06, 9.0)]


def samples(note: str, seconds: float) -> list[float]:
    name, octave = note[:-1], int(note[-1])
    freq = 440 * 2 ** ((NAMES.index(name) - 9 + 12 * (octave - 4)) / 12)
    sound = []
    for i in range(int(rate * seconds)):
        t = i / rate
        value = 0.0
        for h, (vol, fade) in enumerate(HARMONICS):
            value += vol * math.exp(-fade * t) * math.sin(2 * math.pi * freq * (h + 1) * t)
        # ramp up over the first 5ms and down over the last 30ms, so there are no clicks
        sound.append(0.4 * value * min(1, t / 0.005, (seconds - t) / 0.03))
    return sound


# each '-' makes a note one beat longer
melody = 'B3 C#4 D4 E4 F#4 D4 F#4- F4 C#4 F4- E4 C4 E4- B3 C#4 D4 E4 F#4 D4 F#4 B4 A4 F#4 D4 F#4 A4---'
beat = 0.18
for octave in 0, 0, 1:
    for token in melody.split():
        note = token.rstrip('-')
        note = note[:-1] + str(int(note[-1]) + octave)
        play(note, samples(note, beat * (1 + token.count('-'))))
    beat *= 0.75

assert total == 146_823
