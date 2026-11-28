"""Opt-in real relay smoke: python tests/browser_invite.py <engawa executable>.

Requires a built invite site, Python Playwright with WebKit, and relay access.
The host uses a random room and does not announce it to the public lobby.
"""
import argparse
from contextlib import ExitStack
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import tempfile
import threading
from urllib.parse import parse_qs, urlsplit

from playwright.sync_api import expect, sync_playwright


class Static(SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


def stop_node(node):
    node.stdin.close()
    try:
        node.wait(timeout=8)
    except subprocess.TimeoutExpired:
        node.kill()
        node.wait()
    finally:
        node.stdout.close()


def check_lobby(engine, host, guest, lobby_url, desktop_room):
    guest.locator('#open-lobby').click()
    expect(guest.locator('#directory')).to_be_visible(timeout=60000)
    guest.locator('#rooms button').filter(has_text=desktop_room).click(timeout=60000)
    expect(guest.locator('#messages')).to_contain_text('Before the phone joined', timeout=60000)
    guest.locator('#back-to-lobby').click()
    expect(guest.locator('#directory')).to_be_visible()

    other = engine.new_page(viewport={'width': 390, 'height': 844}, is_mobile=True, has_touch=True)
    try:
        other.goto(lobby_url)
        other.locator('#join').click()
        expect(other.locator('#directory')).to_be_visible(timeout=60000)
        other.locator('#rooms button').filter(has_text='もくもく').click()
        expect(other.locator('#room-name')).to_contain_text('もくもく')
        other.locator('#back-to-lobby').click()
        # Create the room on a phone: its advertised endpoint is not the inviting PC.
        phone_room = 'from-phone-' + secrets.token_hex(5)
        if not guest.locator('#name').is_visible():
            guest.locator('#directory details > summary').click()
        guest.locator('#name').fill(phone_room)
        guest.locator('#history').select_option('on')
        guest.locator('#create button[type=submit]').click()
        other.locator('#rooms button').filter(has_text=phone_room).click(timeout=60000)
        expect(host.locator('#title')).to_contain_text(desktop_room)
        other.locator('#draft').fill('a different mobile peer joined')
        other.locator('#send').click()
        expect(guest.locator('#messages')).to_contain_text('a different mobile peer joined', timeout=30000)
        expect(host.locator('#messages')).not_to_contain_text('a different mobile peer joined')
        host.locator('#rooms button').filter(has_text=phone_room).click(timeout=60000)
        expect(host.locator('#title')).to_contain_text(phone_room)
        expect(host.locator('#messages')).to_contain_text('a different mobile peer joined', timeout=60000)
        host.locator('#draft').fill('desktop joined the phone-created room')
        host.locator('#compose button').click()
        expect(other.locator('#messages')).to_contain_text('desktop joined the phone-created room', timeout=30000)
        guest.locator('#back-to-lobby').click()
        expect(guest.locator('#directory')).to_be_visible()
        expect(guest.locator('#messages li')).to_have_count(0)
        guest.locator('#leave').click()
    finally:
        other.close()


def smoke(binary, relay):
    site = Path(__file__).resolve().parents[1] / 'target/invite-site'
    if not (site / 'pkg/engawa_browser_bg.wasm').is_file():
        raise SystemExit('Run python browser/build.py first')
    with ExitStack() as stack:
        server = stack.enter_context(ThreadingHTTPServer(('127.0.0.1', 0), partial(Static, directory=str(site))))
        threading.Thread(target=server.serve_forever, daemon=True).start()
        stack.callback(server.shutdown)
        base = f'http://127.0.0.1:{server.server_port}/'
        env = {**os.environ, 'ENGAWA_INVITE_BASE': base, 'ENGAWA_INVITE_RELAY': relay, 'ENGAWA_NO_AUTOUPDATE': '1'}
        env.pop('ENGAWA_PEER', None)
        profile = stack.enter_context(tempfile.TemporaryDirectory())
        node = subprocess.Popen([str(binary.resolve()), '--data-dir', profile, 'serve', '--stdio'],
                                env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        stack.callback(stop_node, node)
        session = json.loads(node.stdout.readline())
        pw = stack.enter_context(sync_playwright())
        engine = pw.webkit.launch()
        stack.callback(engine.close)
        host = engine.new_page()
        guest = engine.new_page(viewport={'width': 390, 'height': 844}, is_mobile=True, has_touch=True)
        guest.on('pageerror', lambda err: print('Guest script error:', err, flush=True))
        guest.on('console', lambda msg: print('Guest:', msg.text, flush=True) if msg.type == 'error' else None)
        guest.set_default_timeout(60000)
        requests = []
        guest.on('request', lambda req: requests.append(req.url))
        host.goto(session['url'] + '/#token=' + session['token'])
        host.locator('#rooms button').first.wait_for()
        host.locator('#lobby-invite-details > summary').click()
        field = host.locator('#lobby-invite-url')
        expect(field).to_have_value(re.compile('^http://.+#.+'), timeout=60000)
        lobby_url = field.input_value()
        fields = parse_qs(urlsplit(lobby_url).fragment)
        assert set(fields) == {'v', 'kind', 'peer', 'relay'} and fields['kind'] == ['lobby']
        assert lobby_url.startswith(base + '#') and session['token'] not in lobby_url
        host.locator('#create').locator('..').locator('summary').click()
        name = 'phone-' + secrets.token_hex(6)
        host.locator('#name').fill(name)
        host.locator('#policy').select_option('on')
        host.locator('#create button').click()
        host.locator('#draft').fill('Before the phone joined')
        host.locator('#compose button').click()
        host.locator('#chat details > summary').click()
        expect(host.locator('#invite-link')).to_have_value(re.compile('^http://.+#.+'), timeout=60000)
        invite = host.locator('#invite-link').input_value()
        assert invite.startswith(base + '#') and session['token'] not in invite
        guest.goto(invite)
        expect(guest.locator('#room-name')).to_contain_text(name, timeout=30000)
        guest.locator('#join').click()
        try:
            expect(guest.locator('#messages')).to_contain_text('Before the phone joined', timeout=60000)
            guest.locator('#draft').fill('こんにちは from the phone')
            guest.locator('#send').click()
            remote = host.locator('#messages li').filter(has_text='こんにちは from the phone')
            expect(remote).to_be_visible(timeout=20000)
            expect(remote.locator('.retract')).to_be_hidden()
            host.locator('#draft').fill('Hello from the desktop')
            host.locator('#compose button').click()
            expect(guest.locator('#messages')).to_contain_text('Hello from the desktop', timeout=20000)
            guest.locator('#messages li').filter(has_text='こんにちは from the phone').locator('.retract').click()
            expect(remote).to_have_count(0, timeout=20000)
            guest.locator('#leave').click()
            check_lobby(engine, host, guest, lobby_url, name)
            assert not any(urlsplit(url).netloc == urlsplit(session['url']).netloc for url in requests)
        except Exception:
            print('Guest page:', guest.locator('body').inner_text(), flush=True)
            raise
    print('PASS: direct invite, mobile lobby, empty-room entry, independent room selection, mobile creation and cross-peer chat')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--relay', default='https://aps1-1.relay.n0.iroh.link/')
    args = parser.parse_args()
    smoke(args.binary, args.relay)
