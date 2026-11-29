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
    config.write_text('auto_update = false\n', encoding='utf-8')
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

        daemon = subprocess.Popen([*args, 'peer'], env=env, stdin=subprocess.DEVNULL)
        stack.callback(stop, daemon)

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
        monitor = subprocess.Popen([*args, 'watch', room_id, '--jsonl'], env=env, stdout=subprocess.PIPE, text=True, encoding='utf-8')
        stack.callback(monitor.stdout.close)
        stack.callback(stop, monitor)
        lines = queue.Queue()
        def collect():
            for line in monitor.stdout:
                lines.put(json.loads(line))
        threading.Thread(target=collect, daemon=True).start()
        assert lines.get(timeout=35)['type'] == 'snapshot'
        editor('send', {'text': 'live update'})
        while True:
            event = lines.get(timeout=35)
            if event['type'] == 'message' and event['message']['text'] == 'live update':
                break
        assert editor()['room'] == room_id
        assert len(result('read', room_id, '--limit', '1')['messages']) == 1


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as temp:
        run(str(Path(sys.argv[1]).resolve()), Path(temp))
    print('PASS: live CLI discovery, retained read, remote receipt, JSONL updates, and editor session isolation')
