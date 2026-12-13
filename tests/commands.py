"""Exercise the CLI with two real loopback iroh peers, no public announcements."""
import base64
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
    recovery = root / 'shared.trip'
    generated = subprocess.run([binary, 'trip', 'new', '--out', str(recovery)], capture_output=True, check=True)
    assert recovery.read_bytes().strip() not in generated.stdout + generated.stderr, 'trip new printed the recovery code'
    config.write_text('auto_update = false\n'
                      '[identity]\nname = "fixture"\ntrip = true\ntrip_file = "shared.trip"\n'
                      '[[favorites]]\nname = "duplicate"\nhistory = true\n'
                      '[[favorites]]\nname = "duplicate"\nhistory = false\n', encoding='utf-8')
    os.environ.update(ENGAWA_CONFIG=str(config), ENGAWA_NO_AUTOUPDATE='1')
    os.environ.pop('ENGAWA_INVITE_RELAY', None)
    with ExitStack() as stack:
        editor_stack = stack.enter_context(ExitStack())
        editor = editor_stack.enter_context(peer(binary, root / 'editor', config=config))
        prefix = 'local peer '
        seed = until(lambda: (s := editor()['status']).startswith(prefix) and s[len(prefix):], 'seed route')
        editor('rooms', {'name': 'exact room', 'history': True})
        room_id = editor()['room']
        editor('send', {'text': 'before the first CLI read'})
        args = [binary, '--data-dir', str(root / 'operator'), '--veranda', 'public']
        env = {**os.environ, 'ENGAWA_PEER': seed, 'ENGAWA_LANGUAGE': 'en'}

        def invoke(*command, check=True):
            return subprocess.run([*args, *command], env=env, capture_output=True, text=True,
                                  encoding='utf-8', timeout=130, check=check)

        def result(*command):
            return json.loads(invoke(*command, '--json').stdout)

        def start_peer():
            proc = subprocess.Popen([*args, 'peer'], env=env, stdin=subprocess.DEVNULL)
            stack.callback(stop, proc)
            return proc

        def watch(target=room_id):
            proc = subprocess.Popen([*args, 'watch', target, '--jsonl'], env=env,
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

        def listed(target=room_id, hidden=False, *, starting=False):
            flags = ['--hidden'] if hidden else []
            listed = invoke('rooms', *flags, '--json', check=not starting)
            if listed.returncode:
                assert daemon.poll() is None, 'CLI peer exited before becoming available'
                return False
            state = json.loads(listed.stdout)
            assert state['complete'] is False
            return next((r for r in state['rooms'] if r['id'] == target), None)
        until(lambda: listed(starting=True), 'discovered the exact room')
        until(lambda: any(m['text'] == 'before the first CLI read' for m in result('read', '#exact room', '--limit', '3')['messages']), 'read remote history')
        receipt = result('send', room_id, 'sent by script')
        assert receipt['status'] == 'queued_locally'
        until(lambda: any(m['text'] == 'sent by script' and not m['mine'] for m in editor()['messages']), 'other peer actually received post')
        messages, lines = watch()
        local = next(m for m in messages if m['text'] == 'sent by script')
        remote = next(m for m in messages if m['text'] == 'before the first CLI read')
        assert local['author'].startswith('fixture ◆') and local['author'] == remote['author']
        assert local['mine'] and not remote['mine'] and local['sender_key'] != remote['sender_key']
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
        until(lambda: listed(starting=True), 'rediscovered the room after restarting CLI peer')
        assert moderate('list') == {**empty, 'blocked': [sender]}
        messages, _ = watch()
        assert all(m['sender_key'] != sender for m in messages)
        assert any(m['text'] == 'sent by script' for m in messages)
        assert moderate('allow', sender) == empty

        def pref(target, *action):
            return result('room-pref', target, *action)['room']

        alias = 'my private label'
        assert pref('#exact room', 'alias', alias)['alias'] == alias
        assert f'#{alias} (#exact room)' in invoke('rooms').stdout
        muted = pref(alias, 'mute')
        assert (muted['id'], muted['name'], muted['visibility']) == (room_id, 'exact room', 'muted')
        assert not listed() and listed(hidden=True)['alias'] == alias
        assert all(r['visibility'] != 'normal' for r in result('rooms', '--hidden')['rooms'])
        owner_row = next(r for r in editor()['rooms'] if r['id'] == room_id)
        assert owner_row['alias'] is None and owner_row['visibility'] == 'normal'
        assert editor()['room'] == room_id

        # Alias/official-name collisions across ordinary and hidden rooms require an id.
        assert pref(other, 'alias', 'exact room')['id'] == other
        collision = invoke('read', '#exact room', check=False)
        assert collision.returncode and 'ambiguous' in collision.stderr
        assert pref(other, 'alias', alias)['id'] == other
        collision = invoke('room-pref', alias, 'show', check=False)
        assert collision.returncode and 'ambiguous' in collision.stderr
        assert pref(other, 'alias', '')['alias'] is None
        assert result('read', alias)['room']['id'] == room_id
        assert result('send', '#' + alias, 'explicitly sent while muted')['room']['id'] == room_id
        until(lambda: any(m['text'] == 'explicitly sent while muted' for m in editor()['messages']),
              'explicit send to muted room')

        source = root / 'upload.gif'
        output = root / 'download.gif'
        gif = base64.b64decode('R0lGODlhAQABAIAAAP///wAAACH5BAEAAAAALAAAAAABAAEAAAICRAEAOw==')
        # A valid large GIF comment, beyond the old inline attachment limit.
        tagged = gif[:-1] + b'\x21\xfe' + (b'\xff' + b'x' * 255) * 1024 + b'\x00\x3b'
        source.write_bytes(tagged)
        missing_image = invoke('send', alias, 'no attachment', '--keep-image-metadata', check=False)
        assert missing_image.returncode and '--image' in missing_image.stderr
        corrupt = root / 'corrupt.gif'
        corrupt.write_bytes(tagged[:-1])
        refused = invoke('send', alias, 'corrupt image', '--image', str(corrupt), check=False)
        assert refused.returncode and 'turn off metadata removal for this attachment' in refused.stderr
        assert all(m['text'] != 'corrupt image' for m in result('read', alias)['messages'])
        assert result('send', alias, 'image reply', '--reply-to', remote['id'],
                      '--mention', sender, '--image', str(source))['status'] == 'queued_locally'
        attached = until(lambda: next((m for m in editor()['messages'] if m['text'] == 'image reply'), None),
                         'CLI image and reply delivered')
        assert attached['mentioned'] and attached['rich'] == {
            'reply_to': remote['id'], 'mentions': [sender],
            'image': {'mime': 'image/gif', 'size': len(gif), 'hash': attached['rich']['image']['hash']},
        }
        assert len(attached['rich']['image']['hash']) == 64
        assert all(c in '0123456789abcdef' for c in attached['rich']['image']['hash'])
        invoke('image', alias, attached['id'], '--out', str(output))
        assert output.read_bytes() == gif
        output.write_bytes(b'keep this')
        assert invoke('image', alias, attached['id'], '--out', str(output), check=False).returncode
        assert output.read_bytes() == b'keep this'
        assert result('send', alias, 'keep image', '--image', str(source),
                      '--keep-image-metadata')['status'] == 'queued_locally'
        kept = until(lambda: next((m for m in editor()['messages'] if m['text'] == 'keep image'), None),
                     'CLI image with metadata delivered')
        kept_output = root / 'kept.gif'
        invoke('image', alias, kept['id'], '--out', str(kept_output))
        assert kept_output.read_bytes() == tagged
        editor('send', {'text': 'remote image', 'rich': {'image': {
            'mime': 'image/gif', 'data': base64.b64encode(tagged).decode('ascii'),
        }}})
        remote_image = until(lambda: next((m for m in result('read', alias)['messages']
                                          if m['text'] == 'remote image'), None), 'remote image descriptor')
        assert remote_image['rich']['image'] == attached['rich']['image']
        remote_output = root / 'remote.gif'
        invoke('image', alias, remote_image['id'], '--out', str(remote_output))
        assert remote_output.read_bytes() == gif
        assert result('send', alias, '--repost-of', attached['id'])['status'] == 'queued_locally'
        repost = until(lambda: next((m for m in editor()['messages'] if
                                      m.get('rich', {}).get('repost_of') == attached['id']), None),
                       'CLI repost without duplicate body')
        assert repost['text'] == ''

        editor('rename', {'id': room_id, 'name': 'renamed by owner'})
        until(lambda: listed(hidden=True)['name'] == 'renamed by owner', 'signed rename while muted')
        assert result('read', '#renamed by owner')['room']['id'] == room_id
        messages, lines = watch(alias)
        assert any(m['text'] == 'sent by script' for m in messages)
        blocked = pref(room_id, 'block')
        assert blocked['alias'] == alias and blocked['visibility'] == 'blocked'
        editor('send', {'text': 'posted after room block'})
        ended(lines, forbidden='posted after room block')
        assert not listed() and listed(hidden=True)['visibility'] == 'blocked'
        for command in [('read', room_id), ('send', alias, 'must not be sent'),
                        ('watch', '#renamed by owner', '--jsonl'),
                        ('image', alias, attached['id'], '--out', str(root / 'blocked.gif'))]:
            denied = invoke(*command, check=False)
            assert denied.returncode and 'blocked' in denied.stderr.lower()
            assert not denied.stdout

        # This live-only room was never joined. Its hidden record must survive with
        # no owner online, without making its chat history durable.
        editor('rooms', {'name': 'live only', 'history': False})
        live = editor()['room']
        until(lambda: listed(live), 'discover live-only room')
        assert pref(live, 'mute')['visibility'] == 'muted'
        editor_stack.close()
        stop(daemon)
        env['ENGAWA_PEER'] = ''  # isolated loopback, no seed and no public discovery
        daemon = start_peer()
        until(lambda: listed(live, hidden=True, starting=True), 'restore offline live-only room')
        assert not listed(live) and not listed()
        assert listed(hidden=True)['alias'] == alias
        denied = invoke('read', alias, check=False)
        assert denied.returncode and 'blocked' in denied.stderr.lower()
        assert invoke('room-pref', room_id, 'mute', check=False).returncode
        assert pref(room_id, 'alias', alias)['visibility'] == 'blocked'
        assert pref(live, 'show')['visibility'] == 'normal'
        restored = pref(room_id, 'show')
        assert (restored['alias'], restored['visibility']) == (alias, 'normal')
        assert not listed(hidden=True)
        texts = [m['text'] for m in result('read', alias)['messages']]
        assert 'sent by script' in texts and 'posted after room block' not in texts
        assert pref(room_id, 'alias', '')['alias'] is None
        assert invoke('read', alias, check=False).returncode


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as temp:
        run(str(Path(sys.argv[1]).resolve()), Path(temp))
    print('PASS: loopback CLI discovery, read/send/watch, offline room preferences, local moderation and editor isolation')
