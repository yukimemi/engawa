"""Run against a built engawa binary: python tests/peers.py target/debug/engawa."""
import json
import os
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import ProxyHandler, Request, build_opener


@contextmanager
def peer(binary, directory, seed="", language=None):
    directory.mkdir(exist_ok=True)
    config = directory / "config.toml"
    config.write_text("auto_update = false\n" + (f'language = "{language}"\n' if language else ""), encoding="utf-8")
    env = {**os.environ, "ENGAWA_PEER": seed}
    env.pop("ENGAWA_LANGUAGE", None)
    proc = subprocess.Popen(
        [binary, "--config", config, "--data-dir", directory, "serve", "--stdio"],
        env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
    )
    try:
        info = json.loads(proc.stdout.readline())
        http = build_opener(ProxyHandler({}))

        def api(op="state", data=None, auth=True):
            headers = {"Content-Type": "application/json"}
            if auth:
                headers["Authorization"] = "Bearer " + info["token"]
            body = None if data is None else json.dumps(data).encode()
            req = Request(info["url"] + "/api/" + op, body, headers)
            with http.open(req, timeout=3) as res:
                return json.load(res) if res.status == 200 else None

        yield api
    finally:
        proc.stdin.close()
        try:
            proc.wait(timeout=6)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
            raise
        finally:
            proc.stdout.close()
        assert proc.returncode == 0, f"engawa exited {proc.returncode}"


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


def run(binary, root):
    with peer(binary, root / "alice") as alice:
        assert alice()["language"] == "en"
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
            question = until(lambda: next((m for m in bob()["messages"] if m["text"] == "先に書いた質問"), None), "late join history sync")
            assert question["mine"] is False
            assert question["author"] == "名無しさん"
            bob("send", {"text": "返事"})
            until(lambda: any(m["text"] == "返事" and not m["mine"] and m["author"] == "Anonymous" for m in alice()["messages"]), "live chat")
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
            restored("rooms", {"name": "窓辺", "history": False})
            assert restored()["messages"] == []


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        run(str(Path(sys.argv[1]).resolve()), Path(directory))
    print("PASS: authenticated loopback API, veranda, late join, live chat, withdrawal, retention and ephemeral rooms")
