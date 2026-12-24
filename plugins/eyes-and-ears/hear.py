"""Writes down the speech of one sound file. It runs as a process of its own, so
the model's memory is free again when it ends.

Arguments: engine directory, model directory, voice finder, sound file (16 kHz,
one channel, 16 bit), whether to skip the search for voices."""

import array
import json
import re
import sys

engine, model, finder, sound, everything = sys.argv[1:]
sys.path.insert(0, engine)
import sherpa_onnx

RATE = 16000
PIECE = 20

speech = sherpa_onnx.OfflineRecognizer.from_sense_voice(
    model=f"{model}/model.int8.onnx", tokens=f"{model}/tokens.txt", num_threads=2, use_itn=True)
samples = array.array("h", open(sound, "rb").read())


def floats(start, end):
    return [sample / 32768 for sample in samples[start:end]]


def write_down(start, piece):
    stream = speech.create_stream()
    stream.accept_waveform(RATE, piece)
    speech.decode_stream(stream)
    result = stream.result
    label = lambda tag: re.sub(r"\W", "", tag).lower()
    line = {"at": round(start / RATE, 1), "text": result.text.strip()}
    for name, value, usual in (("sounds_like", label(result.event), "speech"), ("mood", label(result.emotion), "neutral")):
        if value and value not in (usual, "emo_unknown", "event_unk"):
            line[name] = value
    if line["text"] or "sounds_like" in line:
        print(json.dumps(line, ensure_ascii=False), flush=True)


if everything == "yes":
    for start in range(0, len(samples), PIECE * RATE):
        write_down(start, floats(start, start + PIECE * RATE))
else:
    settings = sherpa_onnx.VadModelConfig()
    settings.silero_vad.model = finder
    settings.silero_vad.min_silence_duration = 0.4
    settings.silero_vad.max_speech_duration = PIECE
    settings.sample_rate = RATE
    voices = sherpa_onnx.VoiceActivityDetector(settings, buffer_size_in_seconds=2 * PIECE)

    def drain():
        while not voices.empty():
            write_down(voices.front.start, voices.front.samples)
            voices.pop()

    step = settings.silero_vad.window_size
    for start in range(0, len(samples), step):
        voices.accept_waveform(floats(start, start + step))
        drain()
    voices.flush()
    drain()
