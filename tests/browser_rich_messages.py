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


def cached_size(page, room, post, store='blobs'):
    return page.evaluate('''([room, post, store]) => new Promise((resolve, reject) => {
      const request = indexedDB.open('engawa-guest-history');
      request.onerror = () => reject(request.error);
      request.onsuccess = () => {
        const db = request.result, tx = db.transaction(store, 'readonly');
        const get = tx.objectStore(store).get([room, post]);
        tx.oncomplete = () => { db.close(); resolve(get.result?.size ?? null); };
        tx.onabort = () => { db.close(); reject(tx.error); };
      };
    })''', [room, post, store])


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
        host.locator('#open-create').click()
        host.locator('#name').fill('Rich messages')
        host.locator('#policy').select_option('on')
        host.locator('#create button').click()
        host.locator('#draft').fill('See https://example.com <script>')
        host.locator('#compose button[type=submit]').click()
        host.locator('#room-options').click()
        host.locator('#invite-link').locator('xpath=ancestor::details[1]').locator('summary').click()
        expect(host.locator('#invite-link')).not_to_have_value('', timeout=60000)
        invite = host.locator('#invite-link').input_value()
        host.locator('#close-room-options').click()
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
        expect(reply.locator('.rich-context:not([role=status])')).to_contain_text('See https://example.com')
        reply.locator('.rich-actions button').nth(1).click()
        host.locator('#draft').fill('A mention')
        host.locator('#compose button[type=submit]').click()
        expect(guest.locator('#messages li').filter(has=guest.get_by_text('A mention', exact=True)).locator('.mentioned')).to_be_visible()
        guest_key = reply.get_attribute('data-sender')
        host.locator('#draft').fill('@' + guest_key[:12])
        expect(host.locator(f'#mention-suggestions [data-key="{guest_key}"]')).to_be_visible()
        host.locator('#draft').press('Escape')
        expect(host.locator('#mention-suggestions')).to_be_hidden()
        host.locator('#draft').fill('@' + guest_key[:16])
        host.locator('#draft').press('ArrowDown')
        host.locator('#draft').press('Enter')
        expect(host.locator('#rich-draft')).to_be_visible()
        host.locator('#draft').press('End')
        host.locator('#draft').press_sequentially('Desktop mention')
        host.locator('#compose button[type=submit]').click()
        expect(guest.locator('#messages li').filter(has_text='Desktop mention').locator('.mentioned')).to_be_visible()
        # Select a participant directly from the mobile composer, without opening a post menu.
        guest.locator('#draft').fill('@')
        options = guest.locator('#mention-suggestions:not([hidden]) [role=option]')
        expect(options.first).to_be_visible()
        host_key = host.locator('#messages li').filter(has=host.get_by_text('See https://example.com <script>', exact=True)).get_attribute('data-sender')
        guest.locator('#draft').fill('@' + host_key[:12])
        option = guest.locator(f'#mention-suggestions [data-key="{host_key}"]')
        expect(option).to_be_visible()
        option.tap()
        expect(guest.locator('#rich-draft')).to_be_visible()
        guest.locator('#draft').press('End')
        guest.locator('#draft').press_sequentially('Mobile mention')
        guest.locator('#send').click()
        expect(host.locator('#messages li').filter(has_text='Mobile mention').locator('.mentioned')).to_be_visible()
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
        guest.bring_to_front()
        received.scroll_into_view_if_needed()
        preview = received.locator('.thumbnail-image')
        expect(preview).to_be_visible(timeout=30000)
        assert preview.evaluate('(img) => img.decode().then(() => Math.max(img.naturalWidth, img.naturalHeight))') <= 256
        assert cached_size(guest, room, post, 'thumbnails') is not None
        assert cached_size(guest, room, post) is None, 'automatic thumbnail must not download the original'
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
        host.bring_to_front()
        mobile.scroll_into_view_if_needed()
        expect(mobile.locator('.thumbnail-image')).to_be_visible(timeout=30000)
        mobile.locator('.image-toggle').click()
        expect(mobile.locator('.message-image')).to_be_visible(timeout=90000)
        assert mobile.locator('.message-image').evaluate('(img) => img.decode().then(() => img.naturalWidth)') == 768
        # A failed optional cache write must not abort the guest's signed post
        # or its original attachment transaction.
        guest.evaluate('''() => {
          const put = IDBObjectStore.prototype.put;
          IDBObjectStore.prototype.put = function (...args) {
            if (this.name === 'thumbnails') throw new DOMException('Preview quota', 'QuotaExceededError');
            return put.apply(this, args);
          };
        }''')
        guest.locator('#image-file').set_input_files({'name': 'fixture.png', 'mimeType': 'image/png', 'buffer': raw})
        guest.locator('#draft').fill('Image without preview')
        guest.locator('#send').click()
        fallback = host.locator('#messages li').filter(has=host.get_by_text('Image without preview', exact=True))
        expect(fallback.locator('.image-toggle')).to_be_visible(timeout=30000)
        post = fallback.get_attribute('data-id')
        assert cached_size(guest, room, post, 'thumbnails') is None
        assert cached_size(guest, room, post) == len(raw)
        fallback.locator('.image-toggle').click()
        expect(fallback.locator('.message-image')).to_be_visible(timeout=90000)
    print('PASS: desktop and mobile browser rich messages, direct mention completion, automatic thumbnails and explicit original transfers')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--relay', default='https://aps1-1.relay.n0.iroh.link/')
    args = parser.parse_args()
    smoke(args.binary, args.relay)
