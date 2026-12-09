#!/usr/bin/env -S uv run --script
"""Admitted, opt-in MLX worker verification. No downloads or registry writes.

uv run --no-project scripts/benchmark_voice_switch.py --help
Output must be a fresh private directory. Run only with accepted compute admission.
"""
import argparse
import hashlib
import json
import os
import platform
from pathlib import Path
import queue
import struct
import subprocess
import threading
import time

HEADER = struct.Struct("<BII")
TEXT = "The old lantern lights the path through the forest."
GERMAN = "Die alte Laterne beleuchtet den Weg durch den Wald."


def digest(path):
    h = hashlib.sha256()
    with open(path, "rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


class Worker:
    def __init__(self, binary, config, voice, directory, capacity):
        self.directory = directory
        directory.mkdir()
        self.log = open(directory / "stderr.log", "wb")
        started = time.monotonic()
        self.child = subprocess.Popen([str(binary), "--config", str(config), "--offline", "serve",
                                      "--voice", voice, "--output-sample-rate", "24000"] +
                                     ([] if capacity is None else ["--voice-cache-size", str(capacity)]),
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.log)
        self.frames = queue.Queue()
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()
        try:
            assert self.next() == (1, 0, b""), "expected unchanged empty ready"
        except BaseException:
            self.close()
            raise
        self.ready_seconds = time.monotonic() - started

    def _read(self):
        def exact(length):
            data = bytearray()
            while len(data) < length:
                block = self.child.stdout.read(length - len(data))
                if not block:
                    raise EOFError("worker stdout closed; inspect stderr.log and exit code")
                data.extend(block)
            return bytes(data)
        try:
            while True:
                kind, rid, length = HEADER.unpack(exact(HEADER.size))
                if length > 4 * 1024 * 1024:
                    raise ValueError("invalid output frame length")
                self.frames.put((kind, rid, exact(length)))
        except BaseException as error:
            self.frames.put(error)

    def next(self):
        value = self.frames.get(timeout=120)
        if isinstance(value, BaseException):
            raise value
        return value

    def send(self, kind, rid, payload=b""):
        if isinstance(payload, dict):
            payload = json.dumps(payload).encode()
        elif isinstance(payload, str):
            payload = payload.encode()
        self.child.stdin.write(HEADER.pack(kind, rid, len(payload)) + payload)
        self.child.stdin.flush()

    def request(self, rid, voice=None, language=None, text=TEXT, legacy=False):
        payload = {"version": 2, "text": text}
        if voice is not None:
            payload["voice"] = voice
        if language is not None:
            payload["language"] = language
        started = time.monotonic()
        self.send(1 if legacy else 4, rid, text if legacy else payload)
        first = None
        pcm = bytearray()
        saw_start = False
        while True:
            kind, actual, data = self.next()
            assert actual == rid, (actual, rid)
            if kind == 2:
                assert data == struct.pack("<I", 24000)
                saw_start = True
            elif kind == 3:
                assert saw_start and data
                first = first or time.monotonic() - started
                pcm.extend(data)
            elif kind == 4:
                assert pcm, "empty successful utterance"
                break
            elif kind == 5:
                raise RuntimeError(data.decode(errors="replace"))
            else:
                raise AssertionError((kind, actual))
        samples = struct.unpack(f"<{len(pcm)//2}h", pcm)
        rms = (sum(s*s for s in samples) / len(samples)) ** 0.5
        assert rms > 1, "near-silent PCM"
        row = {"id": rid, "first_pcm_seconds": first, "audio_seconds": len(samples)/24000,
               "sha256": hashlib.sha256(pcm).hexdigest(), "rms_pcm16": rms, "rss_kib": self.rss()}
        return row

    def rss(self):
        return int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(self.child.pid)]).strip())

    def cancellation_recovery(self, voice):
        self.send(4, 300, {"version": 2, "text": (TEXT + " ") * 12, "voice": voice})
        while True:
            kind, rid, data = self.next()
            assert rid == 300 and kind in (2, 3), (kind, rid, data[:100])
            if kind == 3:
                break
        started = time.monotonic()
        self.send(2, 300)
        self.send(4, 301, {"version": 2, "text": TEXT, "voice": voice})
        self.send(2, 301)
        self.send(1, 302, TEXT)
        done = set()
        recovered = bytearray()
        while 302 not in done:
            kind, rid, data = self.next()
            assert rid in (300, 301, 302) and rid not in done, (kind, rid, done)
            if rid == 301:
                assert kind == 4 and not data, "queued cancellation leaked audio"
            if kind == 4:
                done.add(rid)
            elif kind == 3 and rid == 302:
                recovered.extend(data)
            elif kind == 5:
                raise RuntimeError(data.decode(errors="replace"))
        assert done == {300, 301, 302}
        return {"recovery_sha256": hashlib.sha256(recovered).hexdigest(),
                "cancel_and_recovery_seconds": time.monotonic()-started}

    def busy_shutdown(self):
        self.send(1, 400, (TEXT + " ") * 12)
        while True:
            kind, rid, data = self.next()
            assert rid == 400 and kind in (2, 3), (kind, rid, data[:100])
            if kind == 3:
                break
        started = time.monotonic()
        self.send(3, 0)
        while True:
            kind, rid, data = self.next()
            assert rid == 400 and kind in (3, 4), (kind, rid)
            if kind == 4:
                break
        assert self.child.wait(timeout=10) == 0
        return time.monotonic()-started

    def close(self):
        if self.child.poll() is None:
            try:
                self.send(3, 0)
                self.child.wait(timeout=10)
            except (BrokenPipeError, subprocess.TimeoutExpired):
                self.child.kill()
                self.child.wait(timeout=10)
        self.child.stdin.close()
        self.child.stdout.close()
        self.reader.join(timeout=2)
        self.log.close()


def config_file(path, model, registry, language):
    q = json.dumps
    path.write_text(f'''[model]
path = {q(str(model))}
auto_download = false
[engine]
backend = "mlx"
device = "metal"
[paths]
voices_dir = {q(str(registry))}
[voice]
language = {q(language)}
[sampling]
temperature = 0.0
top_k = 1
''')


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--candidate", type=Path, required=True)
    p.add_argument("--baseline", type=Path, required=True, help="previous fixed-voice CLI")
    p.add_argument("--model", type=Path, required=True)
    p.add_argument("--registry", type=Path, required=True)
    p.add_argument("--voices", nargs="+", required=True, help="at least two lawful reference names")
    p.add_argument("--output", type=Path, required=True)
    p.add_argument("--capacity", type=int, default=8)
    args = p.parse_args()
    assert 2 <= len(args.voices) <= 64 and 0 <= args.capacity <= 64
    args.output.mkdir(parents=True, exist_ok=False)
    os.chmod(args.output, 0o700)
    english, german = args.output/"english.toml", args.output/"german.toml"
    config_file(english, args.model, args.registry, "english")
    config_file(german, args.model, args.registry, "german")
    a, b = args.voices[:2]
    result = {"candidate_sha256": digest(args.candidate), "baseline_sha256": digest(args.baseline),
              "capacity": args.capacity, "voices": {}, "requests": []}
    result["platform"] = {"os":platform.system(),"macos":platform.mac_ver()[0],"arch":platform.machine(),
                          "cpu":subprocess.check_output(["sysctl","-n","machdep.cpu.brand_string"]).decode().strip()}
    result["metallib_sha256"] = {label:digest(binary.parent/"mlx.metallib") for label,binary in
                               [("candidate",args.candidate),("baseline",args.baseline)]}
    result["model_config_sha256"] = digest(args.model/"config.json")
    for name in args.voices:
        result["voices"][name] = {ext: digest(args.registry/name/f"reference.{ext}") for ext in ("wav", "txt")}
    worker = Worker(args.candidate, english, a, args.output/"candidate", args.capacity)
    try:
        result["ready_seconds"] = worker.ready_seconds
        worker.send(5, 99)
        kind, rid, payload = worker.next()
        assert (kind, rid) == (6, 99)
        capabilities = json.loads(payload)
        assert capabilities["per_request_voice"] and capabilities["per_request_language"]
        result["capabilities"] = capabilities
        cases = [("a_first", None, None, True), ("a_repeat", None, None, True),
                 ("b_miss", b, None, False), ("b_repeat", b, None, False),
                 ("a_return", a, None, False), ("legacy_after_b", None, None, True),
                 ("b_german", b, "de", False), ("b_german_repeat", b, "de", False),
                 ("b_english_return", b, "en", False)]
        for i, (label, voice, language, legacy) in enumerate(cases, 1):
            row = worker.request(i, voice, language, GERMAN if language == "de" else TEXT, legacy)
            row["label"] = label
            result["requests"].append(row)
        for i, name in enumerate(args.voices[2:], 20):
            row = worker.request(i, name)
            row["label"] = f"additional_{i}"
            result["requests"].append(row)
        row = worker.request(100, b)
        row["label"] = "b_after_lru_pressure"
        result["requests"].append(row)
        for rid, bad in enumerate([{"version": 3, "text": TEXT},
                                   {"version": 2, "text": TEXT, "voice": "../escape"},
                                   {"version": 2, "text": TEXT, "voice": "nonexistent-native-fixture"},
                                   {"version": 2, "text": TEXT, "language": "zz"},
                                   {"version": 2, "text": TEXT, "unknown": True}], 200):
            worker.send(4, rid, bad)
            kind, actual, data = worker.next()
            assert (kind, actual) == (5, rid) and data, "request failure escaped its ID"
        result["cancellation"] = worker.cancellation_recovery(b)
        result["busy_shutdown_seconds"] = worker.busy_shutdown()
    finally:
        worker.close()
    assert "reason=shutdown_frame" in (args.output/"candidate/stderr.log").read_text()
    expected = {}
    for label, voice, config, text in [("a", a, english, TEXT), ("b", b, english, TEXT),
                                       ("b_de", b, german, GERMAN)]:
        baseline = Worker(args.baseline, config, voice, args.output/f"fixed-{label}", None)
        try:
            expected[label] = baseline.request(1, text=text, legacy=True)["sha256"]
        finally:
            baseline.close()
    for row in result["requests"]:
        label = row["label"]
        if label.startswith("additional_"):
            continue
        key = "b_de" if label in ("b_german", "b_german_repeat") else "b" if label.startswith("b_") else "a"
        assert row["sha256"] == expected[key], (label, "PCM differs from fixed worker")
    assert result["cancellation"]["recovery_sha256"] == expected["a"]
    for name,hashes in result["voices"].items():
        assert hashes == {ext:digest(args.registry/name/f"reference.{ext}") for ext in ("wav","txt")}, "source registry changed"
    result["source_registry_unchanged"] = True
    result["fixed_worker_pcm"] = expected
    result["worker_first_pcm"] = [json.loads(line) for line in (args.output/"candidate/stderr.log").read_text().splitlines()
                                  if line.startswith('{"') and '"type":"first_pcm"' in line]
    (args.output/"results.json").write_text(json.dumps(result, indent=2)+"\n")
    print(json.dumps({"result": "pass", "evidence": str(args.output/"results.json")}, indent=2))


if __name__ == "__main__":
    main()
