"""Release daemon regression tests on an isolated profile and socket."""
import argparse
from contextlib import closing, contextmanager
from email.message import EmailMessage
from email.utils import parsedate_to_datetime
import json
import os
from pathlib import Path
import socket
import sqlite3
import struct
import subprocess
import tempfile
import time


def until(probe, timeout=65):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            if result := probe():
                return result
        except (ConnectionError, FileNotFoundError):
            pass
        time.sleep(.12)
    raise AssertionError(f"timed out waiting for {probe}")


def isolated_profile(profile):
    root = profile / "corpus"
    cfg = profile / "config/lixun/config.toml"
    state = profile / "state/lixun"
    runtime = profile / "run"
    for directory in (root, cfg.parent, state, runtime, profile / "home", profile / "empty"):
        directory.mkdir(mode=0o700, parents=True)
    env = dict(os.environ, HOME=str(profile / "home"), XDG_CONFIG_HOME=str(cfg.parent.parent),
               XDG_DATA_HOME=str(profile / "data"), XDG_DATA_DIRS=str(profile / "empty"),
               XDG_CONFIG_DIRS=str(profile / "empty"), XDG_STATE_HOME=str(state.parent),
               XDG_CACHE_HOME=str(profile / "cache"), XDG_RUNTIME_DIR=str(runtime),
               DBUS_SESSION_BUS_ADDRESS=f"unix:path={runtime}/no-session-bus", RUST_LOG="lixun=debug")
    for name in ("DISPLAY", "WAYLAND_DISPLAY", "SWAYSOCK"):
        env.pop(name, None)
    return root, cfg, state, runtime, env


def rpc_client(runtime):
    def frames(message):
        data = json.dumps(message).encode()
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(12)
            client.connect(str(runtime / "lixun.sock"))
            client.sendall(struct.pack(">IH", len(data) + 2, 4) + data)
            with client.makefile("rb") as stream:
                while True:
                    size, version = struct.unpack(">IH", stream.read(6))
                    assert version == 4 and 2 <= size <= 64 * 1024**2
                    response = json.loads(stream.read(size - 2))
                    yield response
                    if not isinstance(response, dict) or response.get("SearchChunk", {}).get("phase") != "Initial":
                        return

    def rpc(message):
        return list(frames(message))[-1]

    return rpc


def exercise(binaries, socket_tests, profile):
    root, cfg, state, runtime, env = isolated_profile(profile)
    rpc = rpc_client(runtime)
    cfg.write_text("[core\n")
    valid = f'[core]\nroots = [{json.dumps(str(root))}]\nexclude_regex = ["/blocked$"]\n[semantic]\nenabled=false\n[ocr]\nenabled=false\n[shell]\nstrict_mode=true\n'
    docs = [root / f"reference-{i}.txt" for i in range(3)]
    for doc in docs:
        doc.write_text("searchable reference")
    apps = profile / "data/applications"
    apps.mkdir(parents=True)
    (apps / "wirefixture.desktop").write_text("[Desktop Entry]\nType=Application\nName=Wirefixture\nExec=true\n")
    denied = root / "blocked"
    denied.mkdir()
    secret = denied / "excludedfixture.txt"
    secret.write_text("excludedfixture")
    outside = profile / "outoffixture.txt"
    outside.write_text("outoffixture")
    (root / "alias").symlink_to(outside)
    marker = "privatefixture9042"
    legacy = "historyfixture531"
    hidden = "shell:echo hiddenfixture"
    allowed = "reference"
    allowed_id = f"fs:{docs[0]}"

    def cli(*args):
        return subprocess.run([binaries / "lixun-cli", *args], env=env, capture_output=True, text=True, timeout=18)

    def search(query, limit=10, category=None):
        chunk = rpc({"Search": dict(q=query, limit=limit, epoch=1, explain=True, category=category)})["SearchChunk"]
        ids = [hit["id"] for hit in chunk["hits"]]
        assert chunk["top_hit"] is None or chunk["top_hit"] in ids
        return ids

    def count():
        return rpc("Status").get("Status", {}).get("indexed_docs", -1)

    with (profile / "events.log").open("w") as log:
        def start():
            return subprocess.Popen([binaries / "lixund"], env=env, stdout=log, stderr=log)

        daemon = start()
        try:
            until(lambda: "Error" in rpc("Status"))
            status = cli("status")
            assert status.returncode != 0 and "invalid TOML" in status.stderr
            assert not (state / "index").exists()
            cfg.write_text(valid)
            until(lambda: count() == 4)
            capabilities = rpc("Capabilities")["Capabilities"]
            assert capabilities["versions"] == [4, 5, 6] and capabilities["record_selection"]
            for path in (secret, denied, outside, root / "alias"):
                assert cli("check-exclude", str(path)).stdout.startswith("EXCLUDED by ")
            assert "regex /blocked$" in cli("check-exclude", str(secret)).stdout
            report = cli("check-exclude", str(docs[0]))
            assert report.returncode == 0 and report.stdout.startswith("NOT EXCLUDED\n")
            assert "text indexed" in report.stdout and "searchable reference" not in report.stdout
            assert not (state / "ocr-queue.db").exists()
            rpc({"Reindex": {"paths": list(map(str, (secret, denied, outside, root / "alias")))}})
            assert not search("excludedfixture") and not search("outoffixture")

            if socket_tests:
                subprocess.run([socket_tests, "--ignored", "--test-threads=1"], env=env, check=True, timeout=60)
            assert rpc({"RecordSelection": dict(doc_id=allowed_id, query=allowed)}) == "Ok"
            for verb, args in [
                ("RecordSelection", dict(doc_id=f"shell:{marker}", query=f"> {marker}")),
                ("RecordQueryClick", dict(doc_id=allowed_id, query=f"> {marker}")),
                ("RecordClick", dict(doc_id=f"shell:{marker}")), ("RecordQuery", dict(q=f"> {marker}")),
            ]:
                assert rpc({verb: args}) == "Ok"
            search(f"> echo {marker} | sort")
            assert hidden in search("> echo hiddenfixture")
            # A failed persist must leave visibility retriable.
            (state / "blocklist.json.tmp").mkdir()
            assert "Error" in rpc({"SetDocHidden": dict(doc_id=hidden, hidden=True)})
            assert hidden in search("> echo hiddenfixture")
            (state / "blocklist.json.tmp").rmdir()
            assert rpc({"SetDocHidden": dict(doc_id=hidden, hidden=True)}) == "Ok"
            assert hidden not in search("> echo hiddenfixture")
            assert search("reference", 1, "File")
            # A warm cache must respect visibility changes before page truncation.
            for category in (None, "File"):
                first, = search(allowed, 1, category)
                assert rpc({"SetDocHidden": dict(doc_id=first, hidden=True)}) == "Ok"
                report = cli("check-exclude", first.removeprefix("fs:"))
                assert "hidden from results" in report.stdout and "text indexed" in report.stdout
                replacement, = search(allowed, 1, category)
                assert replacement != first
                assert rpc({"SetDocHidden": dict(doc_id=first, hidden=False)}) == "Ok"
                assert search(allowed, 1, category) == [first]
            daemon.terminate()
            assert daemon.wait(timeout=20) == 0
            # A stopped daemon still has a published index. Check its last
            # committed state and distinguish an unseen file from a stale one.
            docs[0].write_text("changed searchable reference")
            assert "stale entry" in cli("check-exclude", str(docs[0])).stdout
            unseen = root / "unseen.png"
            unseen.touch()
            report = cli("check-exclude", str(unseen)).stdout
            assert "no entry" in report and "no queued job" in report and "disabled" in report
            assert not (state / "ocr-queue.db").exists()
            unseen.unlink()
            for name in ("queries", "frecency", "query_latch"):
                data = (state / f"{name}.json").read_text()
                assert marker not in data and allowed in data
            assert marker not in (profile / "events.log").read_text()

            history = state / "queries.json"
            entries = json.loads(history.read_text())
            entries["entries"].append(f"> {legacy}")
            history.write_text(json.dumps(entries))
            clicks = state / "frecency.json"
            records = json.loads(clicks.read_text())
            records["records"][f"shell:{legacy}"] = records["records"][allowed_id]
            clicks.write_text(json.dumps(records))
            latch = state / "query_latch.json"
            links = json.loads(latch.read_text())
            links["by_query"][f"> {legacy}"] = {f"shell:{legacy}": {"count": 1, "last_ts": 1}}
            latch.write_text(json.dumps(links))
            cfg.write_text(valid + "enabled=false\n")
            daemon = start()
            until(lambda: count() == 4)
            expected = {"queries": 1, "clicks": 1, "associations": 1}
            assert rpc({"CleanPrivateHistory": {"apply": False}})["PrivateHistory"] == expected
            assert all(legacy in store.read_text() for store in (history, clicks, latch))
            applied = cli("clean-private-history", "--apply")
            assert applied.returncode == 0 and legacy not in applied.stdout
            assert all(legacy not in store.read_text() for store in (history, clicks, latch))
            assert rpc({"SearchHistory": {"limit": 20}})["Queries"] == [allowed]
            daemon.terminate()
            assert daemon.wait(timeout=20) == 0
            cfg.write_text(valid)
            daemon = start()
            until(lambda: count() == 4)
            assert hidden not in search("> echo hiddenfixture")
            rpc({"Reindex": {"paths": []}})
            until(lambda: search(allowed) and count() == 4)
            docs[-1].unlink()
            until(lambda: count() == 3)

            # Each imported directory exceeds the shared job queue capacity.
            for n in range(2):
                staged = profile / f"staged-{n}"
                staged.mkdir()
                for i in range(1030):
                    (staged / f"batch-{n}-{i}.txt").touch()
                staged.rename(root / f"batch-{n}")
            removed = root / "batch-0/batch-0-0.txt"
            removed.unlink()
            moved = root / "batch-1/movedfixture.txt"
            (root / "batch-1/batch-1-0.txt").rename(moved)
            until(lambda: count() == 2064 and f"fs:{moved}" in search("movedfixture"), timeout=120)
            assert f"fs:{removed}" not in search("batch-0-0.txt")
            sentinel = root / "afterimportfixture.txt"
            sentinel.touch()
            until(lambda: f"fs:{sentinel}" in search("afterimportfixture"))
        finally:
            if daemon.poll() is None:
                daemon.terminate()
                try:
                    daemon.wait(15)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                    daemon.wait()


@contextmanager
def running_daemon(binaries, profile, env):
    with (profile / "events.log").open("a") as log:
        process = subprocess.Popen([binaries / "lixund"], env=env, stdout=log, stderr=log)
        try:
            yield
        finally:
            process.terminate()
            try:
                assert process.wait(timeout=20) == 0
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
                raise


def exercise_forget_history(binaries, profile):
    root, cfg, state, runtime, env = isolated_profile(profile)
    cfg.write_text(f'[core]\nroots=[{json.dumps(str(root))}]\n[semantic]\nenabled=false\n[ocr]\nenabled=false\n')
    rpc = rpc_client(runtime)
    doc = root / "forgetfixture.txt"
    doc.touch()
    doc_id = f"fs:{doc}"
    old, undated, recent, extra = (f"forgetfixture{name}" for name in ("old", "legacy", "new", "extra"))
    ts = int(time.time()) - 2 * 86400
    queries, clicks, latch = (state / name for name in ("queries.json", "frecency.json", "query_latch.json"))
    queries.write_text(json.dumps(dict(entries=[old, undated], max=100, last_used={old: ts})))
    clicks.write_text(json.dumps(dict(records={doc_id: dict(visits=[dict(ts=ts, kind="Click")])})))
    latch.write_text(json.dumps(dict(by_query={old: {doc_id: dict(count=4, last_ts=ts)}})))

    def preview(period, expected):
        summary = rpc({"PreviewHistory": {"period": period}})["HistoryPreview"]
        assert summary["period"] == period
        assert tuple(summary[k] for k in ("queries", "clicks", "associations", "undated_kept")) == expected, summary
        return summary

    def cli(*args, success=True):
        result = subprocess.run([binaries / "lixun-cli", "forget", *args], env=env,
                                capture_output=True, text=True, timeout=18)
        assert (result.returncode == 0) == success, result
        assert "forgetfixture" not in result.stdout + result.stderr

    with running_daemon(binaries, profile, env):
        until(lambda: "Status" in rpc("Status"))
        assert rpc({"SetDocHidden": dict(doc_id=doc_id, hidden=True)}) == "Ok"
        assert rpc({"RecordSelection": dict(query=recent, doc_id=doc_id)}) == "Ok"
        stale = preview("Hour", (1, 1, 1, 1))
        assert rpc({"RecordQuery": {"q": extra}}) == "Ok"
        assert "Error" in rpc({"ForgetHistory": {"preview": stale}})
        previous = preview("Hour", (2, 1, 1, 1))

    with running_daemon(binaries, profile, env):
        until(lambda: "Status" in rpc("Status"))
        stores = (queries, clicks, latch)
        before = [store.read_bytes() for store in stores]
        assert "Error" in rpc({"ForgetHistory": {"preview": previous}})
        cli("--apply", success=False)
        cli("--period", "hour")
        assert [store.read_bytes() for store in stores] == before
        current = preview("Day", (2, 1, 1, 1))
        preview("Week", (3, 2, 2, 1))
        # A failure preparing the last store must leave the first two files
        # and the entire in-memory history unchanged.
        saved = queries.with_suffix(".backup")
        queries.rename(saved)
        queries.mkdir()
        try:
            assert "Error" in rpc({"ForgetHistory": {"preview": current}})
            preview("Day", (2, 1, 1, 1))
        finally:
            queries.rmdir()
            saved.rename(queries)
        assert [store.read_bytes() for store in stores] == before

        cli("--period", "hour", "--apply")
        assert rpc({"SearchHistory": {"limit": 10}})["Queries"] == [old, undated]
        assert json.loads(clicks.read_text())["records"][doc_id]["visits"] == [dict(ts=ts, kind="Click")]
        assert json.loads(latch.read_text())["by_query"] == {old: {doc_id: dict(count=4, last_ts=ts)}}
        assert recent not in queries.read_text() and extra not in queries.read_text()
        preview("All", (2, 1, 1, 0))
        cli("--period", "all", "--apply")
        assert all("forgetfixture" not in store.read_text() for store in stores)

    with running_daemon(binaries, profile, env):
        until(lambda: "Status" in rpc("Status"))
        preview("All", (0, 0, 0, 0))
        assert rpc("ListHiddenDocs")["HiddenDocs"] == [doc_id]


def fish_candidates(binaries, env, *words):
    result = subprocess.run(
        [binaries / "lixun-cli", "--", "lixun-cli", *words],
        env={**env, "LIXUN_CLI_COMPLETE": "fish"},
        capture_output=True, text=True, timeout=3, check=True,
    )
    return [line.split("\t", 1)[0] for line in result.stdout.splitlines()]


def exercise_source_sync(binaries, profile):
    """Retry one of two offline instances without relying on file watcher timing."""
    root, cfg, _, runtime, env = isolated_profile(profile)
    rpc = rpc_client(runtime)
    selected, sibling = "fixture-primary", "fixture-secondary"
    mailboxes = {name: profile / name for name in (selected, sibling)}
    cfg.write_text(
        f'[core]\nroots=[{json.dumps(str(root))}]\n[semantic]\nenabled=false\n[ocr]\nenabled=false\n'
        + "".join(f'[[maildir]]\nid="{name}"\npaths=[{json.dumps(str(path))}]\n'
                  for name, path in mailboxes.items())
    )

    def install(version):
        for path in mailboxes.values():
            for subdir in ("cur", "new", "tmp"):
                (path / subdir).mkdir(parents=True)
            (path / "new" / version).write_text(f"Subject: Syncfixture {version}\r\n\r\nMessage\r\n")

    def results():
        query = dict(q="Syncfixture", category="Mail", epoch=1, limit=10, explain=False)
        hits = rpc({"Search": query})["SearchChunk"]["hits"]
        return sorted((h["source_instance"], h["title"]) for h in hits)

    def statuses():
        rows = rpc("SourceStatuses")["SourceStatuses"]["sources"]
        return {row["instance_id"]: row for row in rows}

    def ready():
        rows = statuses()
        return (rows["builtin:apps"]["last_success"] is not None
                and not rpc("Status")["Status"]["reindex_in_progress"])

    def cli(*args, success=True):
        result = subprocess.run([binaries / "lixun-cli", "sources", *args], env=env,
                                capture_output=True, text=True, timeout=18)
        assert (result.returncode == 0) == success, result
        return result.stdout

    initial = [(selected, "Syncfixture initial"), (sibling, "Syncfixture initial")]
    install("initial")
    with running_daemon(binaries, profile, env):
        until(ready)
        rows = statuses()
        assert "builtin:fs" in rows
        assert set(rows) <= set(fish_candidates(binaries, env, "sources", "sync", ""))
        for name in mailboxes:
            assert rows[name]["kind"] == "maildir" and rows[name]["last_success"] is not None
            assert rows[name]["manual"] == "Idle" and not rows[name]["last_error"]
        assert results() == initial
        successes = {name: rows[name]["last_success"] for name in mailboxes}

    # Neither path exists when the daemon registers watches on warm start.
    for path in mailboxes.values():
        path.rename(path.with_suffix(".offline"))
    with running_daemon(binaries, profile, env):
        until(ready)
        rows = statuses()
        for name in mailboxes:
            assert rows[name]["last_error"] and rows[name]["last_error_at"] is not None
            assert rows[name]["last_failed"] and rows[name]["last_success"] == successes[name]
        assert results() == initial
        listing = cli()
        assert all(name in listing for name in mailboxes)
        cli("sync", success=False)
        cli("sync", "fixture-missing", success=False)
        assert "Error" in rpc({"SyncSource": {"instance_id": "fixture-missing"}})
        assert all(row["manual"] == "Idle" for row in statuses().values())
        assert rpc({"SyncSource": {"instance_id": selected}}) == "Ok"
        until(lambda: statuses()[selected]["manual"] == "Failed")
        failed = statuses()[selected]
        assert failed["last_error"] and failed["last_success"] == rows[selected]["last_success"]
        assert not failed["running"] and failed["queued"] == 0
        assert results() == initial

        # Restore both mailboxes with changed contents. Only one should refresh.
        install("replacement")
        cli("sync", selected)
        until(lambda: statuses()[selected]["manual"] == "Succeeded")
        current = statuses()
        assert current[selected]["last_success"] is not None and not current[selected]["last_failed"]
        assert not current[selected]["running"] and current[selected]["queued"] == 0
        assert current[sibling] == rows[sibling] and current[sibling]["manual"] == "Idle"
        assert all(row["manual"] == "Idle" for name, row in current.items() if name != selected)
        assert results() == [(selected, "Syncfixture replacement"), (sibling, "Syncfixture initial")]

        # An unavailable filesystem root is a partial scan. Its last complete
        # time stays intact, and a retry uses the original manifest.
        fs = "builtin:fs"
        offline = root.with_suffix(".offline")
        root.rename(offline)
        cli("sync", fs)
        until(lambda: statuses()[fs]["manual"] == "Failed")
        assert statuses()[fs]["last_success"] == current[fs]["last_success"]
        offline.rename(root)
        (root / "resumed-source.txt").write_text("recovered filesystem")
        cli("sync", fs)
        until(lambda: statuses()[fs]["manual"] == "Succeeded")
        assert not statuses()[fs]["last_failed"]
        assert json.loads((profile / "state/lixun/manifest.json").read_text())["files"]
        assert results() == [(selected, "Syncfixture replacement"), (sibling, "Syncfixture initial")]


def exercise_work_sessions(binaries, profile):
    """Resolve each saved reference again, including on a warm daemon restart."""
    root, cfg, state, runtime, env = isolated_profile(profile)
    cfg.write_text(f'[core]\nroots=[{json.dumps(str(root))}]\n[semantic]\nenabled=false\n[ocr]\nenabled=false\n')
    rpc = rpc_client(runtime)
    apps = profile / "data/applications"
    apps.mkdir(parents=True)
    (apps / "sample.desktop").write_text("[Desktop Entry]\nType=Application\nName=Sample\nExec=true\n")
    tools = profile / "bin"
    tools.mkdir()
    opener = tools / "xdg-open"
    opener.write_text("#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"$HOME/opened\"\n")
    opener.chmod(0o700)
    env["PATH"] = f"{tools}:{env['PATH']}"
    log = profile / "home/opened"
    saved = state / "work-sessions.json"
    files = [root / f"{name}.txt" for name in ("ready", "revised", "hidden", "missing")]
    ready, revised, hidden, missing = files
    for path in files:
        path.write_text("original payload")

    def cli(*args, success=True):
        result = subprocess.run([binaries / "lixun-cli", "sessions", *args], cwd=root, env=env,
                                capture_output=True, text=True, timeout=15)
        assert (result.returncode == 0) == success, result
        return result.stdout

    def entries():
        command = {"Inspect": {"name": "资料"}}
        return rpc({"WorkSessions": {"command": command}})["WorkSessions"]["selected"]["entries"]

    with running_daemon(binaries, profile, env):
        until(lambda: rpc("Status")["Status"]["indexed_docs"] == len(files) + 1)
        for query, action in [("Sample", "Launch"), ("> echo fixture", "Exec")]:
            request = dict(q=query, limit=10, epoch=1, explain=False)
            hits = rpc({"Search": request})["SearchChunk"]["hits"]
            hit = next(item for item in hits if action in item["action"])
            cli("add", "Notes", "--id", hit["id"], success=False)
        assert not saved.exists()
        for path in files:
            cli("add", "Notes", path.name)
        snapshot = rpc({"WorkSessions": {"command": {"Inspect": {"name": "Notes"}}}})["WorkSessions"]["selected"]
        cli("add", "Notes", "--id", f"fs:{ready}")
        cli("rename", "Notes", "资料")
        assert fish_candidates(binaries, env, "sessions", "open", "资") == ["资料"]
        assert fish_candidates(binaries, env, "sessions", "open", "No") == []
        assert not log.exists()
        stale = {"Delete": dict(name="资料", expected_revision=snapshot["revision"])}
        assert "Error" in rpc({"WorkSessions": {"command": stale}})
        assert "4\t资料" in cli("list") and "original payload" not in saved.read_text()
        initial = entries()
        assert [item["hit"]["id"] for item in initial] == [f"fs:{path}" for path in files]
        assert all(not item["changed"] and item["hit"]["body"] is None for item in initial)
        assert rpc({"SetDocHidden": dict(doc_id=f"fs:{hidden}", hidden=True)}) == "Ok"

    # Same path, size and mtime, different file identity.
    replacement = profile / "replacement"
    replacement.write_text("modified payload")
    os.utime(replacement, ns=(revised.stat().st_atime_ns, revised.stat().st_mtime_ns))
    replacement.replace(revised)
    missing.unlink()
    with running_daemon(binaries, profile, env):
        until(lambda: not rpc("Status")["Status"]["reindex_in_progress"])
        current = entries()
        assert [item["key"] for item in current] == [item["key"] for item in initial]
        assert current[1]["changed"] and all(item["hit"] is None for item in current[2:])
        cli("add", "资料", hidden, success=False)
        listing = cli("show", "资料")
        assert "\tchanged\t" in listing and hidden.name not in listing and missing.name not in listing
        assert "started=1" in cli("open", "资料")
        until(lambda: log.read_text().splitlines() == [str(ready)])
        assert "started=2" in cli("open", "资料", "--include-changed")
        until(lambda: sorted(log.read_text().splitlines()) == sorted(map(str, (ready, ready, revised))))
        cli("add", "资料", revised)
        refreshed = entries()
        assert len(refreshed) == 4 and not refreshed[1]["changed"]
        assert refreshed[1]["key"] == current[1]["key"]
        cli("remove", "资料", str(current[2]["key"]))
        assert "3\t资料" in cli("list")
        assert "--apply" in cli("delete", "资料") and len(entries()) == 3
        cli("delete", "资料", "--apply")
        assert "资料" not in cli("list") and all(path.exists() for path in files[:3])
        history = rpc({"PreviewHistory": {"period": "All"}})["HistoryPreview"]
        assert not any(history[field] for field in ("queries", "clicks", "associations"))

    saved.write_text("{")
    with running_daemon(binaries, profile, env):
        until(lambda: "Status" in rpc("Status"))
        cli("list", success=False)
        cli("add", "Notes", ready, success=False)
        assert saved.read_text() == "{" and "Status" in rpc("Status")


def work_session(rpc, verb, name, **fields):
    return rpc({"WorkSessions": {"command": {verb: dict(name=name, **fields)}}})


def exercise_session_suggestions(binaries, profile):
    """Use a deterministic click timeline, including both sides of the time limits."""
    root, cfg, state, runtime, env = isolated_profile(profile)
    cfg.write_text(f'[core]\nroots=[{json.dumps(str(root))}]\n[semantic]\nenabled=false\n[ocr]\nenabled=false\n')
    rpc = rpc_client(runtime)
    saved = state / "work-sessions.json"
    paths = [root / f"{name}.txt" for name in ("plan", "duplicate", "plan-v2", "notes", "far", "old")]
    for path in paths:
        path.write_text(f"Payload for {path.name}")
    paths[1].write_bytes(paths[0].read_bytes())
    anchor, copy, version, nearby, far, old = (f"fs:{path}" for path in paths)
    ts = int(time.time()) - 3600
    expired = ts - 8 * 86400
    # Duplicate also has a time match. The confirmed link should win.
    visits = {anchor: [expired, ts], copy: [ts + 1], nearby: [ts - 900], far: [ts + 901],
              old: [expired + 1], f"fs:{root}/missing.txt": [ts]}
    records = {key: dict(visits=[dict(ts=t, kind="Click") for t in times]) for key, times in visits.items()}
    (state / "frecency.json").write_text(json.dumps(dict(records=records)))

    def suggest():
        page = work_session(rpc, "Suggest", "Notes")["SessionSuggestions"]
        assert page["name"] == "Notes" and not page["truncated"]
        return page

    def accept(page, doc_id):
        item = next(row for row in page["items"] if row["doc_id"] == doc_id)
        return work_session(rpc, "AddSuggested", "Notes", expected_revision=page["revision"],
                            doc_id=doc_id, token=item["token"])

    with running_daemon(binaries, profile, env):
        until(lambda: rpc("Status")["Status"]["indexed_docs"] == len(paths))
        assert "Error" in work_session(rpc, "Suggest", "Notes") and not saved.exists()
        session = work_session(rpc, "Add", "Notes", doc_id=anchor)["WorkSessions"]["selected"]
        before = saved.read_bytes()
        page = suggest()
        assert page["revision"] == session["revision"]
        assert [(row["doc_id"], row["reason"]) for row in page["items"]] == [
            (copy, "ExactCopy"), (nearby, {"OpenedNearby": {"seconds": 900}})]
        assert all(row["anchor_title"] == paths[0].name and row["token"] for row in page["items"])
        assert "Error" in work_session(rpc, "AddSuggested", "Notes", expected_revision=page["revision"],
                                       doc_id=copy, token=page["items"][1]["token"])
        assert "Payload for" not in json.dumps(page)
        cli = subprocess.run([binaries / "lixun-cli", "sessions", "suggest", "Notes"], env=env,
                             capture_output=True, text=True, check=True, timeout=15)
        assert copy in cli.stdout and nearby in cli.stdout and version not in cli.stdout
        assert all(row["token"] not in cli.stdout for row in page["items"])
        assert "Error" in work_session(rpc, "AddSuggested", "Notes", expected_revision=page["revision"],
                                       doc_id=copy, token=page["items"][1]["token"])
        assert saved.read_bytes() == before

        for doc_id, expected in [(copy, [nearby]), (anchor, [])]:
            assert rpc({"SetDocHidden": dict(doc_id=doc_id, hidden=True)}) == "Ok"
            assert [item["doc_id"] for item in suggest()["items"]] == expected
            assert "Error" in accept(page, copy)
            assert rpc({"SetDocHidden": dict(doc_id=doc_id, hidden=False)}) == "Ok"

        preview = rpc({"PreviewHistory": {"period": "All"}})["HistoryPreview"]
        assert preview["clicks"] == sum(map(len, visits.values()))
        assert "HistoryForgotten" in rpc({"ForgetHistory": {"preview": preview}})
        assert "Error" in accept(page, nearby)
        remaining = suggest()
        assert [row["doc_id"] for row in remaining["items"]] == [copy]
        assert saved.read_bytes() == before

        # A concurrent session edit invalidates confirmation even when the
        # document itself is still suggested.
        assert "WorkSessions" in work_session(rpc, "Add", "Notes", doc_id=far)
        assert "Error" in accept(remaining, copy)
        # Replace the candidate while preserving both its bytes and mtime.
        # Its relation survives, but the previous confirmation must expire.
        candidate = paths[1]
        reviewed = suggest()
        replacement = profile / "replacement"
        replacement.write_bytes(candidate.read_bytes())
        os.utime(replacement, ns=(candidate.stat().st_atime_ns, candidate.stat().st_mtime_ns))
        replacement.replace(candidate)
        assert "Error" in accept(reviewed, copy)
        latest = suggest()
        result = accept(latest, copy)["WorkSessions"]["selected"]
        assert [row["hit"]["id"] for row in result["entries"]] == [anchor, far, copy]
        assert not suggest()["items"] and "Error" in accept(latest, copy)

    with running_daemon(binaries, profile, env):
        until(lambda: rpc("Status")["Status"]["indexed_docs"] == len(paths))
        assert not suggest()["items"]
        assert rpc({"PreviewHistory": {"period": "All"}})["HistoryPreview"]["clicks"] == 0

    # Only the best page is sent. Each candidate is shown once, even with
    # several saved anchors linked to the same content.
    for i in range(15):
        (root / f"duplicate-{i:02}.txt").write_bytes(paths[0].read_bytes())
    with running_daemon(binaries, profile, env):
        until(lambda: rpc("Status")["Status"]["indexed_docs"] == len(paths) + 15)
        page = work_session(rpc, "Suggest", "Notes")["SessionSuggestions"]
        assert page["truncated"] and len(page["items"]) == 12
        assert len({item["doc_id"] for item in page["items"]}) == 12
        assert all(item["reason"] == "ExactCopy" and item["doc_id"] not in (anchor, copy)
                   for item in page["items"])


def exercise_revisions(binaries, profile):
    root, cfg, _, runtime, env = isolated_profile(profile)
    rpc = rpc_client(runtime)
    cfg.write_text(f'[core]\nroots=[{json.dumps(str(root))}]\n[semantic]\nenabled=false\n[ocr]\nenabled=false\n')
    original, revision, other = [root / name for name in ("report.txt", "report-v2.txt", "other.txt")]
    original.write_text("line one\noriginal\nend\n")
    revision.write_text("line one\nupdated\nend\n")
    other.write_text("unrelated")
    selected = f"fs:{original}"
    target = f"fs:{revision}"

    def cli(*args, success=True):
        result = subprocess.run([binaries / "lixun-cli", "related", original.name, *args], cwd=root,
                                env=env, capture_output=True, text=True, timeout=15)
        assert (result.returncode == 0) == success, result
        return result.stdout

    def links():
        items = rpc({"Related": {"doc_id": selected}})["Related"]["items"]
        return [(item["hit"]["id"], item["reason"], item["can_compare"]) for item in items]

    with running_daemon(binaries, profile, env):
        until(lambda: rpc("Status")["Status"]["indexed_docs"] == 3)
        assert links() == [(target, "PossibleVersion", True)]
        assert target in cli()
        diff = cli("--compare", revision.name)
        assert "- original\n+ updated" in diff and cli("--compare-id", target) == diff
        cli("--compare", other, success=False)
        assert rpc({"SetDocHidden": dict(doc_id=target, hidden=True)}) == "Ok"
        assert not links()
        cli("--compare", revision, success=False)
        assert rpc({"SetDocHidden": dict(doc_id=target, hidden=False)}) == "Ok"
        revision.write_bytes(original.read_bytes())
        until(lambda: links() == [(target, "ExactCopy", False)])
        cli("--compare", revision, success=False)
        revision.unlink()
        until(lambda: not links())
        cli("--compare", revision, success=False)


def exercise_related_attachment(binaries, profile):
    """Follow a renamed copy through a visible attachment to its original message."""
    root, cfg, _, runtime, env = isolated_profile(profile)
    rpc = rpc_client(runtime)
    mailbox = profile / "thunderbird"
    inbox = mailbox / "Mail/Local Folders/Inbox"
    inbox.parent.mkdir(parents=True)
    cfg.write_text(
        f'[core]\nroots=[{json.dumps(str(root))}]\n[semantic]\nenabled=false\n[ocr]\nenabled=false\n'
        f'[thunderbird]\nprofile={json.dumps(str(mailbox))}\n'
    )
    saved = root / "renamed.txt"
    saved.write_bytes(b"Attachment fixture payload\n")
    revision = root / "note-v2.txt"
    revision.write_text("Edited locally\n")
    message = EmailMessage()
    message.set_unixfrom("From sender@example.invalid Wed Jan 01 00:00:00 2025")
    message["Message-ID"] = "<fixture@example.invalid>"
    message["Subject"] = "Attachment fixture"
    message.set_content("See attached.")
    message.add_attachment(saved.read_bytes(), maintype="text", subtype="plain", filename="note.txt", cte="base64")
    inbox.write_bytes(message.as_bytes(unixfrom=True))
    with closing(sqlite3.connect(mailbox / "global-messages-db.sqlite")) as db, db:
        db.executescript("""
            CREATE TABLE messages (id INTEGER PRIMARY KEY, messageKey, headerMessageID, deleted, date);
            CREATE TABLE messagesText_content (docid INTEGER PRIMARY KEY, c0body, c1subject, c3author, c4recipients);
        """)
        db.execute("INSERT INTO messages VALUES (1, 42, ?, 0, NULL)", (message["Message-ID"],))
        db.execute("INSERT INTO messagesText_content (docid, c1subject) VALUES (1, ?)", (message["Subject"],))

    def related(doc_id, comparable=None):
        result = rpc({"Related": {"doc_id": doc_id}})["Related"]
        assert not result["truncated"]
        assert all(item["can_compare"] == (item["hit"]["id"] == comparable) for item in result["items"])
        return {item["hit"]["id"]: item["reason"] for item in result["items"]}

    with running_daemon(binaries, profile, env):
        until(lambda: rpc("Status")["Status"]["indexed_docs"] >= 3)
        until(lambda: not rpc("Status")["Status"]["reindex_in_progress"])
        assert rpc({"SyncSource": {"instance_id": "builtin:tb_attachments"}}) == "Ok"
        until(lambda: rpc("Status")["Status"]["indexed_docs"] == 4)
        copy, attachment, parent = f"fs:{saved}", "att:fixture@example.invalid#0", "mail:1"
        edited = f"fs:{revision}"
        assert related(copy) == {attachment: "ExactCopy", parent: "ParentOfCopy"}
        assert related(attachment, edited) == {parent: "Parent", copy: "ExactCopy", edited: "PossibleVersion"}
        assert related(edited, attachment) == {attachment: "PossibleVersion"}
        assert related(parent) == {attachment: "Child"}
        for name, doc_id, expected in [
            ("Copy", copy, {attachment: "ExactCopy", parent: "ParentOfCopy"}),
            ("Parent", parent, {attachment: "Child"}),
            ("Attachment", attachment, {copy: "ExactCopy", parent: "Parent"}),
        ]:
            assert "WorkSessions" in work_session(rpc, "Add", name, doc_id=doc_id)
            page = work_session(rpc, "Suggest", name)["SessionSuggestions"]
            assert {row["doc_id"]: row["reason"] for row in page["items"]} == expected
        assert rpc({"SetDocHidden": dict(doc_id=attachment, hidden=True)}) == "Ok"
        assert not work_session(rpc, "Suggest", "Copy")["SessionSuggestions"]["items"]
        assert rpc({"SetDocHidden": dict(doc_id=attachment, hidden=False)}) == "Ok"
        for doc_id in (copy, parent):
            command = {"Add": dict(name="Project", doc_id=doc_id)}
            session = rpc({"WorkSessions": {"command": command}})["WorkSessions"]["selected"]
        assert [item["hit"]["id"] for item in session["entries"]] == [copy, parent]
        assert session["entries"][1]["hit"]["action"]["OpenUri"]["uri"] == "mid:fixture@example.invalid"
        pair = {"CompareRelated": {"doc_id": edited, "other_id": attachment}}
        diff = rpc(pair)["Comparison"]
        assert not diff["truncated"]
        assert diff["lines"] == [dict(kind="Removed", text="Edited locally"),
                                 dict(kind="Added", text="Attachment fixture payload")]
        add = {"WorkSessions": {"command": {"Add": dict(name="Project", doc_id=attachment)}}}
        item = rpc(add)["WorkSessions"]["selected"]["entries"][-1]
        assert item["payload_digest"] and not item["changed"]
        # Stale offsets can still be in bounds after a container replacement.
        # Refuse both re-adding and opening the unrelated bytes at that offset.
        inbox.write_bytes(b"A" * inbox.stat().st_size)
        assert "Error" in rpc(add)
        check = rpc({"WorkSessions": {"command": {"Inspect": {"name": "Project"}}}})
        assert check["WorkSessions"]["selected"]["entries"][-1]["hit"] is None
        # The link through a stale byte range must disappear along with the copy.
        assert not work_session(rpc, "Suggest", "Copy")["SessionSuggestions"]["items"]
        assert rpc({"SetDocHidden": dict(doc_id=attachment, hidden=True)}) == "Ok"
        assert not related(copy) and not related(parent) and not related(edited)
        assert "Error" in rpc(pair)
        assert "Error" in rpc({"Related": {"doc_id": attachment}})


def exercise_mail_and_apps(binaries, profile):
    """Check live events and warm-start reconciliation outside the file roots."""
    root, cfg, _, runtime, env = isolated_profile(profile)
    rpc = rpc_client(runtime)
    inbox = profile / "mail"
    apps = profile / "data/applications"
    for directory in (apps, inbox / "cur", inbox / "new", inbox / "tmp"):
        directory.mkdir(parents=True)
    cfg.write_text(
        f'[core]\nroots = [{json.dumps(str(root))}]\n[semantic]\nenabled=false\n[ocr]\nenabled=false\n'
        f'[[maildir]]\nid="fixture-inbox"\npaths=[{json.dumps(str(inbox))}]\n'
    )
    date = "Tue, 02 Jan 2024 12:00:00 +0200"
    desktop = apps / "fixture.desktop"

    def install_app():
        desktop.write_text("[Desktop Entry]\nType=Application\nName=Appfixture\nExec=true\n")

    def deliver(name):
        staged = inbox / "tmp" / name
        staged.write_bytes((
            f"Subject: Inboxfixture {name}\r\nDate: {date}\r\n"
            "From: sender@example.invalid\r\nTo: reader@example.invalid\r\n"
            f"Message-ID: <{name}@example.invalid>\r\n\r\nMailboxpayload {name}\r\n"
        ).encode())
        return staged.rename(inbox / "new" / name)

    def results(q, category):
        request = dict(q=q, category=category, epoch=1, limit=10, explain=False)
        return rpc({"Search": request})["SearchChunk"]["hits"]

    def expect(messages, installed):
        expected = {f"maildir:{path}": f"Inboxfixture {path.name}" for path in messages}
        app_ids = ["app:fixture.desktop"] if installed else []

        def visible():
            if rpc("Status")["Status"]["indexed_docs"] != len(messages) + len(app_ids):
                return False
            if [h["id"] for h in results("Appfixture", "App")] != app_ids:
                return False
            hits = results("Mailboxpayload", "Mail")
            return hits if {h["id"]: h["title"] for h in hits} == expected else False

        for hit in until(visible, timeout=30):
            assert hit["source_instance"] == "fixture-inbox"
            assert hit["secondary_action"] == {"CopyText": {"text": hit["title"]}}
            assert any(item["verb"] == "Secondary" for item in hit["row_menu"]["items"])
            assert hit["timestamp"] == int(parsedate_to_datetime(date).timestamp())

    install_app()
    initial = deliver("initial")
    with running_daemon(binaries, profile, env):
        expect([initial], True)
        first = deliver("first")
        second = deliver("second")
        expect([initial, first, second], True)
        desktop.unlink()
        initial.unlink()
        expect([first, second], False)
        install_app()
        expect([first, second], True)

    # No watcher can observe these changes. Restart with the populated index.
    desktop.unlink()
    first.unlink()
    offline = deliver("offline")
    with running_daemon(binaries, profile, env):
        expect([second, offline], False)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binaries", type=Path, required=True)
    parser.add_argument("--socket-tests", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="lixun-daemon-test-") as scratch:
        exercise_forget_history(args.binaries.resolve(), Path(scratch) / "history")
        exercise_source_sync(args.binaries.resolve(), Path(scratch) / "sources")
        exercise_work_sessions(args.binaries.resolve(), Path(scratch) / "sessions")
        exercise_session_suggestions(args.binaries.resolve(), Path(scratch) / "suggestions")
        exercise_revisions(args.binaries.resolve(), Path(scratch) / "revisions")
        exercise_related_attachment(args.binaries.resolve(), Path(scratch) / "attachment")
        exercise_mail_and_apps(args.binaries.resolve(), Path(scratch) / "plugins")
        exercise(args.binaries.resolve(), args.socket_tests and args.socket_tests.resolve(), Path(scratch))
    print("Daemon regression checks passed")
