"""Private cross-browser smoke: python tests/browser_rich_messages.py <built engawa>."""
import argparse
from contextlib import ExitStack
from functools import partial
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
import subprocess
import tempfile
import threading
from urllib.parse import parse_qs, urlsplit

from playwright.sync_api import expect, sync_playwright

from browser_invite import Static, stop_node
from rich_messages import image


def cached_size(page, room, post):
    return page.evaluate('''([room, post]) => new Promise((resolve, reject) => {
      const request = indexedDB.open('engawa-guest-history', 3);
      request.onerror = () => reject(request.error);
      request.onsuccess = () => {
        const db = request.result, tx = db.transaction('blobs', 'readonly');
        const get = tx.objectStore('blobs').get([room, post]);
        tx.oncomplete = () => { db.close(); resolve(get.result?.size ?? null); };
        tx.onabort = () => { db.close(); reject(tx.error); };
      };
    })''', [room, post])


def smoke(binary, relay):
    site = Path(__file__).resolve().parents[1] / 'target/invite-site'
    assert (site / 'pkg/engawa_browser_bg.wasm').is_file(), 'Run python browser/build.py first'
    with ExitStack() as stack:
        server = stack.enter_context(ThreadingHTTPServer(('127.0.0.1', 0), partial(Static, directory=str(site))))
        threading.Thread(target=server.serve_forever, daemon=True).start()
        stack.callback(server.shutdown)
        base = f'http://127.0.0.1:{server.server_port}/'
        env = {**os.environ, 'ENGAWA_INVITE_BASE': base, 'ENGAWA_INVITE_RELAY': relay, 'ENGAWA_NO_AUTOUPDATE': '1'}
        env.pop('ENGAWA_PEER', None)
        env.pop('ENGAWA_LANGUAGE', None)
        profile = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        conf = profile / 'engawa.toml'
        conf.write_text(f'language = "en"\n[veranda]\nname = "Rich test"\nkey = "{secrets.token_hex(32)}"\n', encoding='utf-8')
        node = subprocess.Popen([str(binary.resolve()), '--config', str(conf), '--data-dir', str(profile), 'serve', '--stdio'],
                                env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        stack.callback(stop_node, node)
        session = json.loads(node.stdout.readline())
        pw = stack.enter_context(sync_playwright())
        engine = pw.webkit.launch()
        stack.callback(engine.close)
        host = engine.new_page()
        guest = engine.new_page(viewport={'width': 390, 'height': 844}, is_mobile=True, has_touch=True)
        host.set_default_timeout(30000)
        guest.set_default_timeout(30000)
        host.goto(session['url'] + '/#token=' + session['token'])
        host.locator('#create').locator('..').locator('summary').click()
        host.locator('#name').fill('Rich messages')
        host.locator('#policy').select_option('on')
        host.locator('#create button').click()
        host.locator('#draft').fill('See https://example.com <script>')
        host.locator('#compose button[type=submit]').click()
        host.locator('#invite-link').locator('xpath=ancestor::details[1]').locator('summary').click()
        expect(host.locator('#invite-link')).not_to_have_value('', timeout=60000)
        invite = host.locator('#invite-link').input_value()
        room = parse_qs(urlsplit(invite).fragment)['room'][0]
        guest.goto(invite)
        guest.locator('#join').click()
        original = guest.locator('#messages li').filter(has=guest.get_by_text('See https://example.com <script>', exact=True))
        expect(original.locator('p a')).to_have_attribute('href', 'https://example.com/', timeout=60000)
        expect(original.locator('p a')).to_have_attribute('rel', 'noopener noreferrer')
        original.locator('.rich-actions > summary').click()
        original.locator('.rich-actions button').nth(0).click()
        expect(guest.locator('#rich-draft')).to_be_visible()
        guest.locator('#draft').fill('A reply')
        guest.locator('#send').click()
        reply = host.locator('#messages li').filter(has=host.get_by_text('A reply', exact=True))
        expect(reply.locator('.rich-context:not(.image-status)')).to_contain_text('See https://example.com')
        reply.locator('.rich-actions button').nth(1).click()
        host.locator('#draft').fill('A mention')
        host.locator('#compose button[type=submit]').click()
        expect(guest.locator('#messages li').filter(has=guest.get_by_text('A mention', exact=True)).locator('.mentioned')).to_be_visible()
        original.locator('.rich-actions > summary').click()
        original.locator('.rich-actions button').nth(0).click()
        original.locator('.rich-actions > summary').click()
        original.locator('.rich-actions button').nth(2).click()
        expect(guest.locator('#rich-draft')).not_to_contain_text('Reply to')
        guest.locator('#send').click()
        expect(host.locator('#messages li .rich-context').filter(has_text='See https://example.com')).to_have_count(2)
        raw = image()
        assert len(raw) > 1024 * 1024
        host.locator('#image-file').set_input_files({'name': 'fixture.png', 'mimeType': 'image/png', 'buffer': raw})
        host.locator('#draft').fill('Image test')
        host.locator('#compose button[type=submit]').click()
        received = guest.locator('#messages li').filter(has=guest.get_by_text('Image test', exact=True))
        expect(received.locator('.image-toggle')).to_be_visible()
        expect(received.locator('.message-image')).to_be_hidden()
        post = received.get_attribute('data-id')
        assert cached_size(guest, room, post) is None, 'metadata must not download attachment bytes'
        assert received.locator('.message-image').get_attribute('src') is None
        received.locator('.image-toggle').click()
        expect(received.locator('.message-image')).to_be_visible(timeout=90000)
        assert received.locator('.message-image').evaluate('(img) => img.decode().then(() => img.naturalWidth)') == 768
        assert cached_size(guest, room, post) == len(raw)
        received.locator('.image-toggle').click()
        expect(received.locator('.message-image')).to_be_hidden()
        guest.locator('#image-file').set_input_files({'name': 'fixture.png', 'mimeType': 'image/png', 'buffer': raw})
        guest.locator('#draft').fill('Mobile image')
        guest.locator('#send').click()
        mobile = host.locator('#messages li').filter(has=host.get_by_text('Mobile image', exact=True))
        mobile.get_by_role('button', name='Show image').click()
        expect(mobile.locator('.message-image')).to_be_visible(timeout=90000)
        assert mobile.locator('.message-image').evaluate('(img) => img.decode().then(() => img.naturalWidth)') == 768
    print('PASS: desktop and mobile browser links, replies, mentions, reposts and lazy 1+ MiB image transfers in both directions')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--relay', default='https://aps1-1.relay.n0.iroh.link/')
    args = parser.parse_args()
    smoke(args.binary, args.relay)
