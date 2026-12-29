"""Exercise the daemon and CLI against a temporary profile and a deterministic OCR stub."""

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import struct
import subprocess
import tempfile
import time
import zlib


def png(pixel):
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    header = struct.pack(">IIBBBBB", 1, 1, 8, 0, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(bytes([0, pixel])))
        + chunk(b"IEND", b"")
    )


def wait_for(label, probe, timeout=45):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if probe():
            return
        time.sleep(0.2)
    raise AssertionError(f"timed out waiting for {label}")


def exercise(binaries, profile):
    home, docs, runtime, config, tools = (profile / p for p in ("home", "docs", "run", "config/lixun", "bin"))
    for path in (home, docs, runtime, config, tools, profile / "empty"):
        path.mkdir(mode=0o700, parents=True)
    env = {
        "HOME": str(home),
        "PATH": f"{tools}:/usr/bin:/bin",
        "TMPDIR": str(profile),
        "XDG_RUNTIME_DIR": str(runtime),
        "XDG_CONFIG_HOME": str(config.parent),
        "XDG_DATA_HOME": str(profile / "data"),
        "XDG_CONFIG_DIRS": str(profile / "empty"),
        "XDG_DATA_DIRS": str(profile / "empty"),
        "XDG_CACHE_HOME": str(profile / "cache"),
        "XDG_STATE_HOME": str(profile / "state"),
        "DBUS_SESSION_BUS_ADDRESS": f"unix:path={runtime}/no-session-bus",
        "RUST_LOG": "lixun=info",
    }
    (config / "config.toml").write_text(
        f"[core]\nroots = [{json.dumps(str(docs))}]\n"
        "[semantic]\nenabled = false\n"
        "[ocr]\nenabled = true\nlanguages = [\"eng\"]\nmin_image_side_px = 0\n"
        "worker_interval_secs = 1\njobs_per_tick = 8\nadaptive_throttle = false\n"
        "[ocr.content_filter]\nenabled = false\n"
    )
    stub = tools / "tesseract"
    stub.write_text(
        """#!/bin/sh
set -eu
if [ "$1" = --list-langs ]; then
    printf 'eng\\nrus\\n'
    exit 0
fi
[ "$4" = eng ]
if cmp -s "$1" "$HOME/first.png"; then
    word=ochreledger
else
    word=indigocobalt
fi
printf '%s\\n' "$word" >> "$HOME/calls"
printf '%s\\n' "$word"
"""
    )
    stub.chmod(0o700)
    log = profile / "daemon.log"
    calls = home / "calls"
    scan, note, transient = docs / "scan.png", docs / "note.txt", docs / "transient.txt"
    (home / "first.png").write_bytes(png(0))
    scan.write_bytes(png(0))
    note.write_text("saffronbookmark")
    base = 1_700_000_000_000_000_000
    os.utime(scan, ns=(base, base + 10_000))

    def cli(*args, check=True):
        return subprocess.run(
            [binaries / "lixun-cli", *args], env=env, text=True, capture_output=True, timeout=15, check=check
        )

    def found(word, path):
        return f" | {path.name} | " in cli("search", word).stdout

    def empty_queue():
        return "queue depth: 0" in cli("status", "--ocr").stdout

    def rebuild():
        cli("reindex")
        wait_for("full reindex", lambda: "Reindex: RUNNING" not in cli("status").stdout)

    @contextmanager
    def running():
        with log.open("a") as output:
            daemon = subprocess.Popen([binaries / "lixund"], env=env, stdout=output, stderr=output)
            try:
                wait_for("isolated daemon", lambda: cli("status", check=False).returncode == 0)
                yield
            finally:
                daemon.terminate()
                try:
                    assert daemon.wait(timeout=30) == 0
                except subprocess.TimeoutExpired:
                    daemon.kill()
                    daemon.wait()
                    raise

    try:
        with running():
            wait_for("first OCR commit", lambda: found("ochreledger", scan) and empty_queue())
            assert found("saffronbookmark", note)
            rebuild()
            assert found("ochreledger", scan) and empty_queue()
            assert calls.read_text().splitlines() == ["ochreledger"]

            # Let only the watcher see the new file and the truncated text.
            note.write_text("")
            transient.write_text("vanishingrecord")
            wait_for("watcher insertion", lambda: found("vanishingrecord", transient))
            wait_for("text removal", lambda: not found("saffronbookmark", note))

        transient.unlink()
        with running():
            wait_for("startup deletion", lambda: not found("vanishingrecord", transient))
            assert found("ochreledger", scan)
            assert not found("saffronbookmark", note)
            rebuild()
            assert found("ochreledger", scan) and empty_queue()
            assert calls.read_text().splitlines() == ["ochreledger"]

        # Replace the scan while stopped, preserving its byte length and whole second.
        assert len(png(255)) == scan.stat().st_size
        scan.write_bytes(png(255))
        os.utime(scan, ns=(base, base + 20_000))
        with running():
            wait_for("updated OCR commit", lambda: found("indigocobalt", scan) and empty_queue())
            assert not found("ochreledger", scan)
            rebuild()
            assert found("indigocobalt", scan) and empty_queue()
            assert calls.read_text().splitlines() == ["ochreledger", "indigocobalt"]

            # A profile change must not overwrite the explicit batch controls.
            cli("impact", "set", "low")
            settings = dict(line.split() for line in cli("impact", "explain").stdout.splitlines()
                            if line.startswith("ocr_"))
            assert settings["ocr_jobs_per_tick"] == "8"
            assert settings["ocr_worker_interval_secs"] == "1"
            assert settings["ocr_adaptive_throttle"] == "false"
            batch = [docs / f"batch-{i}.png" for i in range(6)]
            for image in batch:
                image.write_bytes(png(0))
            wait_for("batch committed", lambda: found("ochreledger", batch[-1]) and empty_queue())
            assert all(found("ochreledger", image) for image in batch)
            assert len(calls.read_text().splitlines()) == 8
    except Exception:
        print(log.read_text()[-6000:])
        raise


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binaries", type=Path, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="lixun-ocr-test-") as scratch:
        exercise(args.binaries.resolve(), Path(scratch))
    print("OCR lifecycle checks passed")
