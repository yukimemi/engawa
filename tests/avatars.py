"""Run the avatar loopback regression against a built engawa binary."""
import base64
from contextlib import closing
from pathlib import Path
import secrets
import sqlite3
import struct
import sys
import tempfile
import time
import zlib

from peers import denied, peer, until


def png(width, height, color, *, padding=0):
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    row = b"\0" + bytes(color) * width
    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
            + (chunk(b"tEXt", b"Padding\0" + b"x" * padding) if padding else b"")
            + chunk(b"IDAT", zlib.compress(row * height)) + chunk(b"IEND", b""))


def upload(raw, mime="image/png"):
    return {"mime": mime, "data": base64.b64encode(raw).decode("ascii")}


def address(api):
    prefix = "local peer "
    return until(lambda: (status := api()["status"]).startswith(prefix) and status[len(prefix):],
                 "loopback seed address")


def join(api, room):
    until(lambda: any(r["id"] == room for r in api()["rooms"]), "room discovered")
    api("join", {"id": room})


def profile_count(directory, room):
    db, = directory.glob("verandas/*/history.sqlite3")
    with closing(sqlite3.connect(db.resolve().as_uri() + "?mode=ro", uri=True)) as conn:
        return conn.execute("SELECT count(*) FROM room_profiles WHERE room=?", (room,)).fetchone()[0]


def run(binary, root):
    config = root / "private.toml"
    config.write_text(
        f'auto_update = false\n[veranda]\nname = "Avatar test"\nkey = "{secrets.token_hex(32)}"\n',
        encoding="utf-8",
    )
    a = upload(png(120, 80, (220, 40, 40)))
    b = upload(png(80, 120, (40, 200, 60)))
    c = upload(png(96, 96, (40, 60, 220)))
    alice_dir, bob_dir, late_dir = root / "alice", root / "bob", root / "late"

    def start(directory, seed="loopback"):
        return peer(binary, directory, seed, config=config, request_timeout=30)

    with start(alice_dir) as alice:
        seed = address(alice)
        alice("rooms", {"name": "Avatars", "history": True})
        room = alice()["room"]
        invalid = (
            upload(b"not a png"),
            upload(b"<svg/>", "image/svg+xml"),
            upload(png(4097, 1, (10, 20, 30))),
            upload(png(1, 1, (10, 20, 30), padding=10 * 1024 * 1024)),
        )
        for image in invalid:
            denied(alice, "avatar", {"room": room, "image": image})
        assert alice().get("avatar") is None

        alice("send", {"text": "before avatar"})
        post, = alice()["messages"]
        author = post["sender_key"]
        with start(bob_dir, seed) as bob:
            join(bob, room)
            until(lambda: any(m["id"] == post["id"] for m in bob()["messages"]), "post received")
            assert author not in bob()["avatars"]

            alice("avatar", {"room": room, "image": a})
            first = alice()["avatar"]
            jpeg = base64.b64decode(first)
            assert jpeg.startswith(b"\xff\xd8") and len(jpeg) <= 2304
            assert alice()["avatars"][author] == first
            until(lambda: bob()["avatars"].get(author) == first, "avatar displayed by peer")

            alice("avatar", {"room": room, "image": b})
            second = alice()["avatar"]
            assert second != first
            until(lambda: bob()["avatars"].get(author) == second, "replacement displayed by peer")

            alice("avatar", {"room": room, "image": None})
            assert alice().get("avatar") is None
            until(lambda: author not in bob()["avatars"], "remote fallback after removal")

    # Bob misses both changes. The old post still identifies Alice after her restart.
    with start(alice_dir) as alice:
        seed = address(alice)
        join(alice, room)
        assert alice().get("avatar") is None
        alice("avatar", {"room": room, "image": a})
        assert alice()["avatar"] == first
        alice("avatar", {"room": room, "image": c})
        latest = alice()["avatar"]
        assert latest not in (first, second)
        assert alice()["avatars"][author] == latest
        with start(bob_dir, seed) as bob:
            join(bob, room)
            until(lambda: bob()["avatars"].get(author) == latest, "reconnect catches missed updates")

    # The owner stays offline; Bob must relay from a background subscription.
    with start(bob_dir) as bob:
        seed = address(bob)
        assert bob()["room"] is None
        with start(late_dir, seed) as late:
            join(late, room)
            until(lambda: any(m["id"] == post["id"] for m in late()["messages"]), "relayed post")
            until(lambda: late()["avatars"].get(author) == latest, "relayed avatar without owner")
            late("moderate", {"room": room, "action": "block", "value": author})
            assert author not in late()["avatars"]

    with start(alice_dir) as alice:
        seed = address(alice)
        join(alice, room)
        assert alice()["avatar"] == latest
        alice("rooms", {"name": "Live avatars", "history": False})
        live = alice()["room"]
        with start(bob_dir, seed) as bob:
            join(bob, live)
            next_send = 0.0

            def live_post():
                nonlocal next_send
                for message in bob()["messages"]:
                    if message["text"] == "live avatar ping":
                        return message
                if time.monotonic() >= next_send:
                    alice("send", {"text": "live avatar ping"})
                    next_send = time.monotonic() + 2
                return None

            author = until(live_post, "live room post")["sender_key"]
            until(lambda: bob()["avatars"].get(author) == latest, "live room avatar")
            assert profile_count(alice_dir, live) == profile_count(bob_dir, live) == 0


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        run(str(Path(sys.argv[1]).resolve()), Path(directory))
    print("PASS: avatar validation, replacement, removal, persistence, reconnection and relay")
