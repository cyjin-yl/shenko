"""Writes down the notes of one sound file. It runs as a process of its own, so
the model's memory is free again when it ends.

Arguments: the directories of numpy and onnxruntime, the note model of Spotify's
Basic Pitch, sound file (22050 Hz, one channel, 16 bit).

The model answers, for each key of a piano and about 87 times a second, how
sure it is that the key sounds and that it starts to sound."""

import json
import sys

*libraries, model, sound = sys.argv[1:]
sys.path[:0] = libraries
import numpy as np
import onnxruntime

RATE = 22050
WINDOW = 2 * RATE - 256
EDGE = 15  # frames at each end of a window that the next window knows better
STEP = WINDOW - 2 * EDGE * 256
STARTS, SOUNDS = 0.5, 0.3
SHORTEST, GAP = 0.06, 0.12  # seconds
NAMES = "C C# D D# E F F# G G# A A# B".split()

samples = np.frombuffer(open(sound, "rb").read(), "<i2").astype(np.float32) / 32768
samples = samples / max(float(np.abs(samples).max(initial=0)), 1e-3) * 0.9
padded = np.concatenate([np.zeros(EDGE * 256, np.float32), samples, np.zeros(WINDOW, np.float32)])
options = onnxruntime.SessionOptions()
options.intra_op_num_threads = 2
network = onnxruntime.InferenceSession(model, options, providers=["CPUExecutionProvider"])
sure, starts = [], []
for begin in range(0, len(samples), STEP):
    window = padded[begin:begin + WINDOW].reshape(1, WINDOW, 1)
    note, onset = network.run(
        ["StatefulPartitionedCall:1", "StatefulPartitionedCall:2"], {"serving_default_input_2:0": window})
    sure.append(note[0, EDGE:-EDGE])
    starts.append(onset[0, EDGE:-EDGE])
if not sure:
    sys.exit(0)
frame = STEP / RATE / len(sure[0])
sure, starts = np.concatenate(sure), np.concatenate(starts)
sure, starts = (table[:int(len(samples) / RATE / frame) + 1] for table in (sure, starts))

found = []
peaks = np.pad(starts, ((1, 1), (0, 0)))
peaks = (starts >= STARTS) & (starts > peaks[:-2]) & (starts >= peaks[2:])
for key in range(sure.shape[1]):
    begins = np.flatnonzero(peaks[:, key])
    for place, begin in enumerate(begins):
        limit = begins[place + 1] if place + 1 < len(begins) else len(sure)
        end = quiet = begin
        while quiet < limit and (quiet - end) * frame < GAP:
            if sure[quiet, key] >= SOUNDS:
                end = quiet
            quiet += 1
        if (end - begin + 1) * frame >= SHORTEST:
            found.append((begin * frame, (end - begin + 1) * frame, key + 21))
found.sort()
chords = []
for at, length, key in found:
    name = f"{NAMES[key % 12]}{key // 12 - 1}"
    if chords and at - chords[-1]["at"] < 0.05:
        chords[-1]["notes"].append(name)
        chords[-1]["for"] = max(chords[-1]["for"], length)
    else:
        chords.append({"at": at, "for": length, "notes": [name]})
print(json.dumps(chords))
