"""In the Hall of the Mountain King, getting faster: `monty_tune.py` with the synthesis done by numpy.

The same notes, harmonics and fades, but each note's samples are worked out as arrays instead of one at a time.
`play` only counts samples, so the file runs on its own to measure the synthesis.
"""

import numpy as np

rate = 11025
total = 0


def play(note: str, sound: np.ndarray) -> None:
    global total
    total += len(sound)


NAMES = ['C', 'C#', 'D', 'D#', 'E', 'F', 'F#', 'G', 'G#', 'A', 'A#', 'B']
# (relative volume, how fast it fades) for each harmonic, which is what makes it sound like a piano not a beep
HARMONICS = np.array([(1.0, 3.0), (0.5, 4.5), (0.25, 6.0), (0.12, 7.5), (0.06, 9.0)])


def samples(note: str, seconds: float) -> np.ndarray:
    name, octave = note[:-1], int(note[-1])
    freq = 440 * 2 ** ((NAMES.index(name) - 9 + 12 * (octave - 4)) / 12)
    t = np.arange(int(rate * seconds)) / rate
    vol, fade = HARMONICS[:, :1], HARMONICS[:, 1:]
    harmonic = np.arange(1, len(HARMONICS) + 1)[:, None]
    # one row per harmonic, summed down the columns
    value = (vol * np.exp(-fade * t) * np.sin(2 * np.pi * freq * harmonic * t)).sum(axis=0)
    # ramp up over the first 5ms and down over the last 30ms, so there are no clicks
    return 0.4 * value * np.minimum(1, np.minimum(t / 0.005, (seconds - t) / 0.03))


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
