"""Run against a built engawa binary: python tests/rich_messages.py target/debug/engawa."""
import base64
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import random
import secrets
import sqlite3
import struct
import sys
import tempfile
import zlib
from pathlib import Path
from urllib.error import HTTPError

from peers import denied, peer, until


def image(width=768, height=768):
    def chunk(kind, data):
        return struct.pack('>I', len(data)) + kind + data + struct.pack('>I', zlib.crc32(kind + data))

    rng = random.Random(2026)
    rows = b''.join(b'\0' + rng.randbytes(width * 3) for _ in range(height))
    return (b'\x89PNG\r\n\x1a\n'
            + chunk(b'IHDR', struct.pack('>IIBBBBB', width, height, 8, 2, 0, 0, 0))
            + chunk(b'IDAT', zlib.compress(rows)) + chunk(b'IEND', b''))


def upload(width, height):
    raw = image(width, height)
    return {'mime': 'image/png', 'data': base64.b64encode(raw).decode('ascii')}, len(raw)


def cached(profile, room, post, table='attachments'):
    db, = profile.glob('verandas/*/history.sqlite3')
    with closing(sqlite3.connect(db.resolve().as_uri() + '?mode=ro', uri=True)) as conn:
        return conn.execute(f'SELECT length(data) FROM {table} WHERE room=? AND post=?', (room, post)).fetchone()


def run(binary, root):
    large, size = upload(1800, 1800)
    assert 9 * 1024 * 1024 < size <= 10 * 1024 * 1024
    small, small_size = upload(512, 512)
    unseen, _ = upload(640, 640)
    config = root / 'private.toml'
    config.write_text(f'auto_update = false\nlanguage = "en"\n[veranda]\nname = "Rich test"\nkey = "{secrets.token_hex(32)}"\n', encoding='utf-8')
    alice_dir, bob_dir = root / 'alice', root / 'bob'
    with peer(binary, alice_dir, config=config, request_timeout=120) as alice:
        addr = until(lambda: (s := alice()['status']).startswith('local peer ') and s[11:], 'seed address')
        alice('rooms', {'name': 'Rich messages', 'history': True})
        room = alice()['room']
        assert alice()['rich_messages']
        corrupt = image(3, 2)
        corrupt = corrupt[:-1] + bytes([corrupt[-1] ^ 1])
        try:
            alice('send', {'text': 'corrupt image', 'rich': {'image': {
                'mime': 'image/png', 'data': base64.b64encode(corrupt).decode('ascii'),
            }}})
        except HTTPError as error:
            assert error.code == 400
            assert b'turn off metadata removal for this attachment' in error.read()
        else:
            raise AssertionError('API accepted a PNG with a damaged CRC')
        assert not alice()['messages']
        alice('send', {'text': '', 'rich': {'image': large}})
        post, = alice()['messages']
        descriptor = post['rich']['image']
        assert set(descriptor) == {'mime', 'hash', 'size'} and descriptor['size'] == size
        assert len(descriptor['hash']) == 64 and descriptor['mime'] == 'image/png'
        assert alice('image', {'id': post['id']}) == large
        preview = alice('thumbnail', {'id': post['id']})
        jpeg = base64.b64decode(preview['data'])
        assert preview['mime'] == 'image/jpeg' and jpeg.startswith(b'\xff\xd8') and len(jpeg) <= 16 * 1024
        with peer(binary, bob_dir, addr, config=config, request_timeout=120) as bob:
            until(lambda: any(r['id'] == room for r in bob()['rooms']), 'room discovered')
            bob('join', {'id': room})
            received = until(lambda: next((m for m in bob()['messages'] if m['id'] == post['id']), None),
                             'late join signed image metadata history')
            assert received['rich'] == post['rich']
            assert cached(bob_dir, room, post['id']) is None, 'history must not download image bytes'
            assert cached(bob_dir, room, post['id'], 'thumbnails') is None
            assert bob('thumbnail', {'id': post['id']}) == preview
            assert cached(bob_dir, room, post['id'], 'thumbnails') is not None
            assert cached(bob_dir, room, post['id']) is None, 'preview must not download the original'
            bob('send', {'text': 'Thanks https://example.com', 'rich': {
                'reply_to': post['id'], 'mentions': [post['sender_key']], 'image': small}})
            reply = until(lambda: next((m for m in alice()['messages'] if m['text'].startswith('Thanks')), None),
                          'reply delivered')
            assert reply['rich']['reply_to'] == post['id'] and reply['mentioned']
            assert cached(alice_dir, room, reply['id']) is None
            reply_preview = alice('thumbnail', {'id': reply['id']})
            assert reply_preview == bob('thumbnail', {'id': reply['id']})
            assert cached(alice_dir, room, reply['id']) is None
            # Both peers request bytes at once; neither model may block its provider lookup.
            with ThreadPoolExecutor(max_workers=2) as pool:
                to_bob = pool.submit(bob, 'image', {'id': post['id']})
                to_alice = pool.submit(alice, 'image', {'id': reply['id']})
                assert to_bob.result(timeout=120) == large
                assert to_alice.result(timeout=120) == small
            assert cached(bob_dir, room, post['id']) == (size,)
            assert cached(alice_dir, room, reply['id']) == (small_size,)
            bob('send', {'text': '', 'rich': {'repost_of': post['id']}})
            until(lambda: any(m.get('rich', {}).get('repost_of') == post['id'] for m in alice()['messages']),
                  'repost delivered')
            bob('moderate', {'room': room, 'action': 'mute', 'value': post['sender_key']})
            denied(bob, 'image', {'id': post['id']})
            denied(bob, 'thumbnail', {'id': post['id']})
            bob('moderate', {'room': room, 'action': 'allow', 'value': post['sender_key']})
            assert bob('image', {'id': post['id']}) == large
            assert bob('thumbnail', {'id': post['id']}) == preview
            alice('retract', {'id': post['id']})
            until(lambda: all(m['id'] != post['id'] for m in bob()['messages']), 'image withdrawal delivered')
            denied(bob, 'image', {'id': post['id']})
            assert cached(bob_dir, room, post['id']) is None
            denied(bob, 'thumbnail', {'id': post['id']})
            assert cached(bob_dir, room, post['id'], 'thumbnails') is None
            alice('send', {'text': 'Unfetched', 'rich': {'image': unseen}})
            missing = until(lambda: next((m for m in bob()['messages'] if m['text'] == 'Unfetched'), None), 'metadata without fetch')
            assert cached(bob_dir, room, missing['id']) is None
            denied(bob, 'send', {'text': 'invalid', 'rich': {'mentions': ['not a key']}})
    # The original sender is offline. Explicitly fetched images survive a retained-room restart;
    # metadata alone is not a local copy of the bytes.
    with peer(binary, alice_dir, config=config, request_timeout=120) as alice:
        alice('join', {'id': room})
        assert alice('image', {'id': reply['id']}) == small
        assert alice('thumbnail', {'id': reply['id']}) == reply_preview
        addr = until(lambda: (s := alice()['status']).startswith('local peer ') and s[11:], 'cache holder address')
        with peer(binary, root / 'charlie', addr, config=config, request_timeout=120) as charlie:
            until(lambda: any(r['id'] == room for r in charlie()['rooms']), 'retained room discovered')
            charlie('join', {'id': room})
            until(lambda: any(m['id'] == reply['id'] for m in charlie()['messages']), 'cached image descriptor')
            assert cached(root / 'charlie', room, reply['id']) is None
            assert charlie('thumbnail', {'id': reply['id']}) == reply_preview
            assert cached(root / 'charlie', room, reply['id']) is None
            assert charlie('image', {'id': reply['id']}) == small
    with peer(binary, bob_dir, config=config, request_timeout=120) as bob:
        bob('join', {'id': room})
        denied(bob, 'image', {'id': missing['id']})


def run_legacy(binary, legacy, root):
    config = root / 'compat.toml'
    config.write_text(f'auto_update = false\n[veranda]\nname = "Compatibility"\nkey = "{secrets.token_hex(32)}"\n', encoding='utf-8')
    attachment, _ = upload(320, 240)
    with peer(binary, root / 'new', config=config, request_timeout=120) as new:
        addr = until(lambda: (s := new()['status']).startswith('local peer ') and s[11:], 'seed address')
        new('rooms', {'name': 'Compatible images', 'history': True})
        room = new()['room']
        new('send', {'text': 'new client image', 'rich': {'image': attachment}})
        post, = new()['messages']
        with peer(legacy, root / 'old', addr, config=config, request_timeout=120) as old:
            until(lambda: any(r['id'] == room for r in old()['rooms']), 'legacy discovery')
            old('join', {'id': room})
            same = until(lambda: next((m for m in old()['messages'] if m['id'] == post['id']), None), 'legacy receives unchanged record')
            assert same['rich'] == post['rich']
            assert old('image', {'id': post['id']}) == attachment
            old('send', {'text': 'legacy image', 'rich': {'image': attachment}})
            old_post = until(lambda: next((m for m in new()['messages'] if m['text'] == 'legacy image'), None), 'new client receives legacy image')
            denied(new, 'thumbnail', {'id': old_post['id']})
            assert new('image', {'id': old_post['id']}) == attachment


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        binary = str(Path(sys.argv[1]).resolve())
        run(binary, root)
        if len(sys.argv) > 2:
            run_legacy(binary, str(Path(sys.argv[2]).resolve()), root)
    print('PASS: signed thumbnails, preview-only cache, original image transfers, cached redistribution, moderation and withdrawal')
