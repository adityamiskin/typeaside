"""Measures a TypeAside on-device worker: memory once loaded, CPU and latency per transcription.

usage: python3 -I worker-bench.py BINARY MODEL WAV [REPEATS]
The clip is concatenated REPEATS times (default 2) to make a longer dictation.
"""
import json
import os
import struct
import subprocess
import sys
import time
import wave

binary, model, wav = sys.argv[1:4]
repeats = int(sys.argv[4]) if len(sys.argv) > 4 else 2


def mem(pid):
    rollup = {}
    with open(f"/proc/{pid}/smaps_rollup") as f:
        for line in f:
            parts = line.split()
            if len(parts) >= 2 and parts[0].endswith(":") and parts[1].isdigit():
                rollup[parts[0][:-1]] = int(parts[1]) // 1024
    with open(f"/proc/{pid}/status") as f:
        for line in f:
            if line.startswith("VmHWM:"):
                rollup["Peak"] = int(line.split()[1]) // 1024
    return {k: rollup[k] for k in ("Rss", "Pss", "Swap", "Peak") if k in rollup}


def cpu_seconds(pid):
    with open(f"/proc/{pid}/stat") as f:
        fields = f.read().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")


with wave.open(wav) as w:
    frames = w.readframes(w.getnframes())
pcm = [s / 32768 for s in struct.unpack(f"<{len(frames) // 2}h", frames)] * repeats
payload = bytes([0]) + struct.pack("<Q", len(pcm)) + struct.pack(f"<{len(pcm)}f", *pcm)

started = time.monotonic()
worker = subprocess.Popen(
    [binary, "--local-worker", "--local-model", model],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
)
assert json.loads(worker.stdout.readline()) == {"Ok": "ready"}
load_s = time.monotonic() - started
time.sleep(2)
loaded = mem(worker.pid)
idle_cpu_start = cpu_seconds(worker.pid)
time.sleep(10)
idle_cpu = (cpu_seconds(worker.pid) - idle_cpu_start) / 10 * 100

runs = []
for _ in range(5):
    cpu0, t0 = cpu_seconds(worker.pid), time.monotonic()
    worker.stdin.write(payload)
    worker.stdin.flush()
    result = json.loads(worker.stdout.readline())
    runs.append((time.monotonic() - t0, cpu_seconds(worker.pid) - cpu0, result))

after = mem(worker.pid)
worker.stdin.close()
worker.wait(timeout=30)
audio_s = len(pcm) / 16000
print(json.dumps({
    "model": model,
    "audio_s": round(audio_s, 2),
    "load_s": round(load_s, 2),
    "loaded_mb": loaded,
    "after_runs_mb": after,
    "idle_cpu_pct": round(idle_cpu, 2),
    "latency_ms": [round(r[0] * 1000) for r in runs],
    "cpu_s_per_run": [round(r[1], 2) for r in runs],
    "text": runs[-1][2],
}, indent=1))
