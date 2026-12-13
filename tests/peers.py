"""Run against a built engawa binary: python tests/peers.py target/debug/engawa."""
import base64
import json
import os
import subprocess
import sqlite3
import sys
import tempfile
import time
from contextlib import closing, contextmanager
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import ProxyHandler, Request, build_opener


def stop_peer(proc, timeout):
    errors = []
    try:
        proc.stdin.close()
    except BaseException as exc:
        errors.append(exc)
    try:
        proc.wait(timeout=timeout)
    except BaseException as exc:
        errors.append(exc)
        try:
            proc.kill()
        except BaseException as kill_error:
            errors.append(kill_error)
        finally:
            try:
                proc.wait()
            except BaseException as wait_error:
                errors.append(wait_error)
    finally:
        try:
            proc.stdout.close()
        except BaseException as exc:
            errors.append(exc)
    if proc.returncode != 0:
        errors.append(AssertionError(f"engawa exited {proc.returncode}"))
    return errors


@contextmanager
def peer(binary, directory, seed="", language=None, *, config=None,
         launcher=subprocess.Popen, shutdown_timeout=6, request_timeout=3):
    directory.mkdir(exist_ok=True)
    if config is None:
        config = directory / "config.toml"
        config.write_text("auto_update = false\n" + (f'language = "{language}"\n' if language else ""), encoding="utf-8")
    env = {**os.environ, "ENGAWA_PEER": seed}
    env.pop("ENGAWA_LANGUAGE", None)
    proc = launcher(
        [binary, "--config", config, "--data-dir", directory, "serve", "--stdio"],
        env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
    )
    failure = None
    try:
        info = json.loads(proc.stdout.readline())
        http = build_opener(ProxyHandler({}))

        def api(op="state", data=None, auth=True):
            headers = {"Content-Type": "application/json"}
            if auth:
                headers["Authorization"] = "Bearer " + info["token"]
            body = None if data is None else json.dumps(data).encode()
            req = Request(info["url"] + "/api/" + op, body, headers)
            with http.open(req, timeout=request_timeout) as res:
                return json.load(res) if res.status == 200 else None

        yield api
    except BaseException as exc:
        failure = exc
        raise
    finally:
        errors = stop_peer(proc, shutdown_timeout)
        if errors:
            if failure is None:
                for error in errors[1:]:
                    errors[0].add_note(f"Peer cleanup: {error!r}")
                raise errors[0]
            for error in errors:
                failure.add_note(f"Peer cleanup: {error!r}")


def expect_bad_input(api, expected):
    try:
        api("rooms", {"name": "", "history": False})
    except HTTPError as error:
        assert error.code == 400 and error.read().decode() == expected
    else:
        raise AssertionError("accepted empty room name")


def until(check, description):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        result = check()
        if result:
            return result
        time.sleep(0.12)
    raise AssertionError(description)


def denied(api, op, data):
    try:
        api(op, data)
    except HTTPError as error:
        assert error.code == 400
    else:
        raise AssertionError(f"accepted unauthorized or closed room action: {op}")


def run(binary, root):
    with peer(binary, root / "alice") as alice:
        assert alice()["language"] == "en"
        assert {r["name"] for r in alice()["rooms"]} == {"雑談", "もくもく", "質問"}
        expect_bad_input(alice, "Enter a nonblank room name of at most 96 UTF-8 bytes without control characters.")
        try:
            alice(auth=False)
        except HTTPError as error:
            assert error.code == 401
        else:
            raise AssertionError("state endpoint accepted unauthenticated request")
        prefix = "local peer "
        addr = until(lambda: (s := alice()["status"]).startswith(prefix) and s[len(prefix):], "seed address")
        alice("rooms", {"name": "窓辺", "history": True})
        room = alice()["room"]
        alice("send", {"text": "先に書いた質問"})
        with peer(binary, root / "bob", addr, language="ja") as bob:
            assert bob()["language"] == "ja"
            expect_bad_input(bob, "部屋名は空白だけにせず、96バイト以内で入力してください")
            until(lambda: any(r["id"] == room and r["history"] for r in bob()["rooms"]), "veranda advertisement")
            bob("join", {"id": room})
            assert next(r for r in bob()["rooms"] if r["id"] == room)["owned"] is False
            denied(bob, "rename", {"id": room, "name": "偽物"})
            denied(bob, "close", {"id": room})
            question = until(lambda: next((m for m in bob()["messages"] if m["text"] == "先に書いた質問"), None), "late join history sync")
            assert question["mine"] is False
            assert question["author"] == "名無しさん"
            bob("send", {"text": "返事"})
            until(lambda: any(m["text"] == "返事" and not m["mine"] and m["author"] == "Anonymous" for m in alice()["messages"]), "live chat")
            # Keep the large GIF comment to exercise independent image transfer
            # without requiring an image library.
            gif = base64.b64decode("R0lGODlhAQABAIAAAP///wAAACH5BAEAAAAALAAAAAABAAEAAAICRAEAOw==")
            gif = gif[:-1] + b"\x21\xfe" + (b"\xff" + b"x" * 255) * 140 + b"\x00\x3b"
            attachment = {"mime": "image/gif", "data": base64.b64encode(gif).decode()}
            reply = next(m for m in alice()["messages"] if m["text"] == "返事")
            alice("send", {"text": "attachment", "rich": {
                "reply_to": reply["id"], "mentions": [reply["sender_key"]],
                "image": {**attachment, "keep_metadata": True},
            }})
            image_message = until(lambda: next((m for m in bob()["messages"] if m["text"] == "attachment"), None), "image descriptor")
            assert image_message["mentioned"]
            assert image_message["rich"]["reply_to"] == reply["id"]
            assert image_message["rich"]["mentions"] == [reply["sender_key"]]
            descriptor = image_message["rich"]["image"]
            assert set(descriptor) == {"mime", "hash", "size"}
            assert descriptor["mime"] == "image/gif" and descriptor["size"] == len(gif)
            assert len(descriptor["hash"]) == 64
            image_id = {"id": image_message["id"]}
            assert bob("image", image_id) == attachment
            try:
                bob("image", image_id, auth=False)
            except HTTPError as error:
                assert error.code == 401
            else:
                raise AssertionError("image endpoint accepted unauthenticated request")
            bob("moderate", {"room": room, "action": "mute", "value": image_message["sender_key"]})
            denied(bob, "image", image_id)
            bob("moderate", {"room": room, "action": "allow", "value": image_message["sender_key"]})
            assert bob("image", image_id) == attachment
            alice("retract", image_id)
            until(lambda: all(m["id"] != image_id["id"] for m in bob()["messages"]), "image withdrawal")
            denied(bob, "image", image_id)
            alice("rename", {"id": room, "name": "新しい窓辺"})
            until(lambda: any(r["id"] == room and r["name"] == "新しい窓辺" for r in bob()["rooms"]), "signed rename")
            assert bob()["room"] == room
            assert any(m["id"] == question["id"] for m in bob()["messages"])
            alice("retract", {"id": question["id"]})
            until(lambda: all(m["id"] != question["id"] for m in bob()["messages"]), "remote withdrawal")
            bob("leave", {})
            assert bob()["room"] is None
        with peer(binary, root / "bob") as restored:
            restored("join", {"id": room})
            reply, = restored()["messages"]
            assert reply["text"] == "返事" and reply["mine"]
            restored("retract", {"id": reply["id"]})
            assert restored()["messages"] == []
            restored("rooms", {"name": "窓辺", "history": False})
            ephemeral = restored()["room"]
            assert ephemeral != room
            restored("send", {"text": "only here now"})
            restored("leave", {})
            restored("join", {"id": ephemeral})
            message, = restored()["messages"]
            assert message["text"] == "only here now" and message["retractable"]
        with peer(binary, root / "bob") as restarted:
            restarted("join", {"id": ephemeral})
            assert restarted()["messages"] == []
    with peer(binary, root / "alice") as owner:
        addr = until(lambda: (s := owner()["status"]).startswith(prefix) and s[len(prefix):], "restarted owner address")
        assert next(r for r in owner()["rooms"] if r["id"] == room)["owned"] is True
        owner("close", {"id": room})
        denied(owner, "join", {"id": room})
        with peer(binary, root / "bob", addr) as returning:
            until(lambda: all(r["id"] != room for r in returning()["rooms"]), "signed close for offline peer")
            denied(returning, "join", {"id": room})
            owner("rooms", {"name": "今だけ", "history": False})
            live = owner()["room"]
            until(lambda: any(r["id"] == live for r in returning()["rooms"]), "ephemeral discovery")
            returning("join", {"id": live})
            owner("close", {"id": live})
            until(lambda: returning()["room"] is None, "close must end a compliant live session")
            denied(returning, "join", {"id": live})
    for profile in ("alice", "bob"):
        with peer(binary, root / profile) as restarted:
            assert all(r["id"] != room for r in restarted()["rooms"])
            denied(restarted, "join", {"id": room})


def run_private(binary, root):
    conf = root / "private.toml"
    subprocess.run([binary, "veranda", "new", "Private Loopback", "--out", str(conf)], check=True)
    conf.write_text("auto_update = false\n" + conf.read_text(encoding="utf-8"), encoding="utf-8")
    prefix = "local peer "
    with peer(binary, root / "priv-a", config=conf) as alice:
        assert alice()["rooms"] == []
        assert alice()["hidden_rooms"] == []
        addr = until(lambda: (s := alice()["status"]).startswith(prefix) and s[len(prefix):], "private seed address")
        with peer(binary, root / "priv-b", addr, config=conf) as bob:
            assert bob()["rooms"] == []
            assert bob()["hidden_rooms"] == []
            assert alice()["rooms"] == []
            alice("rooms", {"name": "雑談", "history": True})
            room = alice()["room"]
            until(lambda: any(r["id"] == room and r["name"] == "雑談" and r["managed"] for r in bob()["rooms"]),
                  "private signed room discovery")
            bob("join", {"id": room})
            alice("send", {"text": "private hello"})
            until(lambda: any(m["text"] == "private hello" for m in bob()["messages"]), "private message sync")
            alice("rename", {"id": room, "name": "新しい雑談"})
            until(lambda: any(r["id"] == room and r["name"] == "新しい雑談" for r in bob()["rooms"]), "private rename")
            alice("close", {"id": room})
            until(lambda: bob()["room"] is None and bob()["rooms"] == [], "private close returns to empty lobby")
            assert alice()["rooms"] == []
    for profile in ("priv-a", "priv-b"):
        with peer(binary, root / profile, config=conf) as reopened:
            assert reopened()["rooms"] == []
            assert reopened()["hidden_rooms"] == []


def stored(directory, room, post):
    uri = (directory / "history.sqlite3").resolve().as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        return db.execute(
            "SELECT 1 FROM records WHERE room=? AND id=? AND dead=0", (room, post)
        ).fetchone()


def run_veranda_sync(binary, root):
    prefix = "local peer "
    with peer(binary, root / "sync-a") as alice:
        addr = until(lambda: (s := alice()["status"]).startswith(prefix) and s[len(prefix):], "sync seed")
        alice("rooms", {"name": "retained A", "history": True})
        first = alice()["room"]
        alice("send", {"text": "first offline history"})
        alice("rooms", {"name": "retained B", "history": True})
        second = alice()["room"]
        alice("send", {"text": "second offline history"})
        with peer(binary, root / "sync-b", addr) as bob:
            until(lambda: {first, second} <= {r["id"] for r in bob()["rooms"]}, "discover unoccupied retained room")
            bob("join", {"id": first})
            until(lambda: any(m["text"] == "first offline history" for m in bob()["messages"]), "different-room catch-up")
            bob("send", {"text": "reply while Alice is elsewhere"})
            assert alice()["room"] == second
            reply = next(m["id"] for m in bob()["messages"] if m["text"] == "reply while Alice is elsewhere")
            first_post = next(m["id"] for m in bob()["messages"] if m["text"] == "first offline history")
            second_post = next(m["id"] for m in alice()["messages"] if m["text"] == "second offline history")

            until(lambda: stored(root / "sync-a", first, reply), "background history on Alice")
            until(lambda: stored(root / "sync-b", second, second_post), "background history on Bob")
            bob("leave", {})
            alice("join", {"id": first})
            alice("retract", {"id": first_post})
            until(lambda: not stored(root / "sync-b", first, first_post), "background withdrawal on Bob")
    with peer(binary, root / "sync-a") as alice:
        alice("join", {"id": first})
        assert any(m["text"] == "reply while Alice is elsewhere" for m in alice()["messages"])
        alice("send", {"text": "written while Bob is offline"})
        offline = next(m["id"] for m in alice()["messages"] if m["text"] == "written while Bob is offline")
        addr = until(lambda: (s := alice()["status"]).startswith(prefix) and s[len(prefix):], "restarted sync seed")
        alice("join", {"id": second})
        with peer(binary, root / "sync-b", addr) as bob:
            assert bob()["room"] is None
            until(lambda: stored(root / "sync-b", first, offline), "offline history on reconnect without entering room")
            assert bob()["room"] is None
    with peer(binary, root / "sync-b") as bob:
        bob("join", {"id": second})
        assert any(m["text"] == "second offline history" for m in bob()["messages"])


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        run(str(Path(sys.argv[1]).resolve()), root)
        run_private(str(Path(sys.argv[1]).resolve()), root)
        run_veranda_sync(str(Path(sys.argv[1]).resolve()), root)
    print("PASS: authenticated loopback API, public defaults, private empty veranda, veranda-wide catch-up, withdrawal, retention and ephemeral rooms")
