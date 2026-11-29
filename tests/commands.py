"""Exercise the CLI with two real loopback iroh peers, no public announcements."""
import json
import os
from pathlib import Path
import queue
import subprocess
import sys
import tempfile
import threading
from contextlib import ExitStack

from peers import peer, until


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
    try:
        proc.wait(timeout=8)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def run(binary, root):
    config = root / 'config.toml'
    config.write_text('auto_update = false\n'
                      '[[favorites]]\nname = "duplicate"\nhistory = true\n'
                      '[[favorites]]\nname = "duplicate"\nhistory = false\n', encoding='utf-8')
    os.environ.update(ENGAWA_CONFIG=str(config), ENGAWA_NO_AUTOUPDATE='1')
    os.environ.pop('ENGAWA_INVITE_RELAY', None)
    with ExitStack() as stack:
        editor = stack.enter_context(peer(binary, root / 'editor'))
        prefix = 'local peer '
        seed = until(lambda: (s := editor()['status']).startswith(prefix) and s[len(prefix):], 'seed route')
        editor('rooms', {'name': 'exact room', 'history': True})
        room_id = editor()['room']
        editor('send', {'text': 'before the first CLI read'})
        args = [binary, '--data-dir', str(root / 'operator'), '--veranda', 'public']
        env = {**os.environ, 'ENGAWA_PEER': seed}

        def invoke(*command, check=True):
            return subprocess.run([*args, *command], env=env, capture_output=True, text=True,
                                  encoding='utf-8', timeout=35, check=check)

        def result(*command):
            return json.loads(invoke(*command, '--json').stdout)

        def start_peer():
            proc = subprocess.Popen([*args, 'peer'], env=env, stdin=subprocess.DEVNULL)
            stack.callback(stop, proc)
            return proc

        def watch():
            proc = subprocess.Popen([*args, 'watch', room_id, '--jsonl'], env=env,
                                    stdout=subprocess.PIPE, text=True, encoding='utf-8')
            stack.callback(proc.stdout.close)
            stack.callback(stop, proc)
            lines = queue.Queue()
            def collect():
                for line in proc.stdout:
                    lines.put(line)
                lines.put(None)
            threading.Thread(target=collect, daemon=True).start()
            snapshot = json.loads(lines.get(timeout=35))
            assert snapshot['type'] == 'snapshot'
            return snapshot['messages'], lines

        def next_message(lines, text, forbidden=None):
            while True:
                line = lines.get(timeout=35)
                assert line is not None, 'watch ended before visible message arrived'
                event = json.loads(line)
                if forbidden is not None:
                    assert forbidden not in line, 'watch leaked a filtered body'
                if event['type'] == 'message' and event['message']['text'] == text:
                    return event['message']

        def ended(lines, forbidden=None):
            while (line := lines.get(timeout=35)) is not None:
                if forbidden is not None:
                    assert forbidden not in line, 'invalidated watch leaked a filtered body'

        def moderate(*action):
            reply = result('moderate', '#exact room', *action)
            assert reply['room']['id'] == room_id
            return reply['moderation']

        daemon = start_peer()

        def listed():
            listed = invoke('rooms', '--json', check=False)
            if listed.returncode:
                assert daemon.poll() is None, 'CLI peer exited before becoming available'
                return False
            state = json.loads(listed.stdout)
            assert state['complete'] is False
            return any(r['id'] == room_id for r in state['rooms'])
        until(listed, 'discovered the exact room')
        until(lambda: any(m['text'] == 'before the first CLI read' for m in result('read', '#exact room', '--limit', '3')['messages']), 'read remote history')
        receipt = result('send', room_id, 'sent by script')
        assert receipt['status'] == 'queued_locally'
        until(lambda: any(m['text'] == 'sent by script' and not m['mine'] for m in editor()['messages']), 'other peer actually received post')
        messages, lines = watch()
        assert any(m['text'] == 'sent by script' for m in messages)
        editor('send', {'text': 'live update'})
        sender = next_message(lines, 'live update')['sender_key']
        assert len(sender) == 64 and all(c in '0123456789abcdef' for c in sender)
        assert len(result('read', room_id, '--limit', '1')['messages']) == 1

        empty = {'muted': [], 'blocked': [], 'words': []}
        assert moderate('list') == empty
        unknown = invoke('moderate', 'unknown room', 'mute', sender, check=False)
        assert unknown.returncode and 'not known' in unknown.stderr
        ambiguous = invoke('moderate', '#duplicate', 'block', sender, check=False)
        assert ambiguous.returncode and 'ambiguous room name' in ambiguous.stderr
        other = next(r['id'] for r in result('rooms')['rooms'] if r['id'] != room_id)
        pinned = invoke('moderate', other, 'mute', sender, check=False)
        assert pinned.returncode and 'being watched' in pinned.stderr
        for bad in [('mute', 'short-key'), ('block',), ('list', sender), ('add-word', '')]:
            assert invoke('moderate', room_id, *bad, check=False).returncode != 0
        assert moderate('mute', sender) == {**empty, 'muted': [sender]}
        ended(lines)
        assert [m['text'] for m in result('read', room_id)['messages']] == ['sent by script']
        assert editor()['room'] == room_id and editor()['moderation'] == empty
        assert any(m['text'] == 'live update' for m in editor()['messages'])
        assert moderate('allow', sender) == empty
        assert any(m['sender_key'] == sender for m in result('read', room_id)['messages'])

        hidden = 'offer: hidden from the CLI only'
        visible = 'Offer: case-sensitive control'
        assert moderate('add-word', 'offer:') == {**empty, 'words': ['offer:']}
        _, lines = watch()
        editor('send', {'text': hidden})
        editor('send', {'text': visible})
        next_message(lines, visible, forbidden=hidden)
        texts = [m['text'] for m in result('read', room_id)['messages']]
        assert visible in texts and hidden not in texts
        assert any(m['text'] == hidden for m in editor()['messages'])
        assert moderate('remove-word', 'offer:') == empty
        ended(lines, forbidden=hidden)
        until(lambda: any(m['text'] == hidden for m in result('read', room_id)['messages']),
              'reveal retained word-filtered message')

        assert moderate('block', sender) == {**empty, 'blocked': [sender]}
        stop(daemon)
        daemon = start_peer()
        until(listed, 'rediscovered the room after restarting CLI peer')
        assert moderate('list') == {**empty, 'blocked': [sender]}
        messages, _ = watch()
        assert all(m['sender_key'] != sender for m in messages)
        assert any(m['text'] == 'sent by script' for m in messages)
        assert moderate('allow', sender) == empty


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as temp:
        run(str(Path(sys.argv[1]).resolve()), Path(temp))
    print('PASS: loopback CLI discovery, read/send/watch, persistent local moderation and editor isolation')
