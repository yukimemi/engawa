"""Private cross-browser smoke: python tests/browser_rich_messages.py <built engawa>."""
import argparse
from contextlib import ExitStack
from functools import partial
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
import struct
import subprocess
import tempfile
import threading
from urllib.parse import parse_qs, urlsplit
import zlib

from playwright.sync_api import expect, sync_playwright

from browser_actions import copy_room_invite, create_room, open_sender_actions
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


def rich_action(message, action):
    menu = message.locator('.rich-actions')
    menu.locator('summary').click()
    menu.locator(f'[data-action={action}]').click()


def sender_key(message):
    menu = open_sender_actions(message)
    key = menu.locator('code').inner_text()
    menu.locator('summary').click()
    return key


def repost(page, message):
    rich_action(message, 'reply_to')
    draft = page.locator('#rich-draft')
    expect(draft).to_contain_text('Reply to:')
    rich_action(message, 'repost_of')
    expect(draft).to_contain_text('Repost of:')
    expect(draft).not_to_contain_text('Reply to:')
    page.locator('#send').click()


def png_with_text(raw):
    chunk = b'tEXtComment\0private test metadata'
    text = struct.pack('>I', len(chunk) - 4) + chunk + struct.pack('>I', zlib.crc32(chunk))
    # Insert the text before the final 12-byte IEND chunk.
    return raw[:-12] + text + raw[-12:]


def attach_with_metadata(page, name, raw):
    page.bring_to_front()
    expect(page.locator('#pick-image')).to_be_enabled(timeout=30000)
    page.locator('#image-file').set_input_files({'name': name, 'mimeType': 'image/png', 'buffer': raw})
    remove = page.locator('#remove-image-metadata')
    expect(remove).to_be_visible()
    expect(remove).to_be_enabled()
    expect(remove).to_be_checked()
    return remove


def send_and_check_image(sender, receiver, caption, expected):
    sender.locator('#draft').fill(caption)
    sender.locator('#send').click()
    receiver.bring_to_front()
    received = receiver.locator('#messages li').filter(has=receiver.get_by_text(caption, exact=True))
    # Read the actual display Blob without fetching its URL, which CSP blocks.
    capture = receiver.evaluate_handle('''() => {
      const create = URL.createObjectURL, blobs = new Map();
      URL.createObjectURL = function (blob) {
        const url = create.call(this, blob);
        blobs.set(url, blob);
        return url;
      };
      return { blobs, restore: () => { URL.createObjectURL = create; } };
    }''')
    try:
        received.locator('.image-toggle').click()
        rendered = received.locator('.message-image')
        expect(rendered).to_be_visible(timeout=90000)
        actual = bytes(rendered.evaluate('''async (img, capture) => {
          await img.decode();
          return Array.from(new Uint8Array(await capture.blobs.get(img.src).arrayBuffer()));
        }''', capture))
    finally:
        capture.evaluate('capture => capture.restore()')
        capture.dispose()
    assert actual == expected, f'{caption}: retrieved image bytes differ'


def metadata_smoke(host, guest):
    # Use a fresh room so these posts don't share the rich-message burst limit.
    create_room(host, 'Image metadata', history=True)
    invite = copy_room_invite(host)
    guest.goto('about:blank')
    guest.goto(invite)
    guest.locator('#join').click()
    expect(guest.locator('#room-name')).to_have_text('#Image metadata', timeout=60000)

    kept = png_with_text(image(2, 2))
    stripped = image(3, 2)
    replacement = png_with_text(stripped)
    for sender, receiver, name in ((guest, host, 'Guest'), (host, guest, 'Host')):
        remove = attach_with_metadata(sender, 'original.png', kept)
        note = sender.locator('#image-metadata-note')
        expect(note).to_be_visible()
        expect(remove).to_have_accessible_description(
            "Removes EXIF, XMP and text metadata. Image orientation may change if it depends on EXIF. "
            "Uncheck to share only this attachment's file unchanged.")
        remove.uncheck()
        send_and_check_image(sender, receiver, f'{name} keeps metadata', kept)
        expect(remove).to_be_hidden()

        # A new attachment after sending and a replacement before sending
        # must both default to removal, even after the previous opt-out.
        attach_with_metadata(sender, 'original.png', kept).uncheck()
        attach_with_metadata(sender, 'replacement.png', replacement)
        send_and_check_image(sender, receiver, f'{name} strips metadata', stripped)

        # Corrupt the IEND CRC without invalidating the upload's image header.
        corrupt = replacement[:-1] + bytes([replacement[-1] ^ 1])
        remove = attach_with_metadata(sender, 'corrupt.png', corrupt)
        caption = f'{name} corrupt image'
        sender.locator('#draft').fill(caption)
        sender.locator('#send').click()
        expect(sender.locator('#error')).to_contain_text('turn off metadata removal for this attachment')
        expect(remove).to_be_checked()
        expect(sender.locator('#messages').get_by_text(caption, exact=True)).to_have_count(0)
        expect(receiver.locator('#messages').get_by_text(caption, exact=True)).to_have_count(0)
        sender.locator('#clear-rich').click()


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
        guest = engine.new_page(viewport={'width': 390, 'height': 844}, is_mobile=True, has_touch=True, locale='en-US')
        host.set_default_timeout(30000)
        guest.set_default_timeout(30000)
        host.goto(session['url'] + '/#token=' + session['token'])
        create_room(host, 'Rich messages', history=True)
        host.locator('#draft').fill('See https://example.com <script>')
        host.locator('#send').click()
        invite = copy_room_invite(host)
        room = parse_qs(urlsplit(invite).fragment)['room'][0]
        guest.goto(invite)
        guest.locator('#join').click()
        original = guest.locator('#messages li').filter(has=guest.get_by_text('See https://example.com <script>', exact=True))
        expect(original.locator('p a')).to_have_attribute('href', 'https://example.com/', timeout=60000)
        expect(original.locator('p a')).to_have_attribute('rel', 'noopener noreferrer')
        rich_action(original, 'reply_to')
        expect(guest.locator('#rich-draft')).to_contain_text('Reply to:')
        guest.locator('#draft').fill('A reply')
        guest.locator('#send').click()
        reply = host.locator('#messages li').filter(has=host.get_by_text('A reply', exact=True))
        expect(reply.locator('.rich-context:not([role=status])')).to_contain_text('See https://example.com')
        rich_action(reply, 'reply_to')
        host.locator('#draft').fill('A reply from the desktop')
        host.locator('#send').click()
        desktop_reply = guest.locator('#messages li').filter(has=guest.get_by_text('A reply from the desktop', exact=True))
        expect(desktop_reply.locator('.rich-context').filter(has_text='Reply to:')).to_contain_text('A reply')
        rich_action(reply, 'mentions')
        host.locator('#draft').fill('A mention')
        host.locator('#send').click()
        expect(guest.locator('#messages li').filter(has=guest.get_by_text('A mention', exact=True)).locator('.mentioned')).to_be_visible()
        guest_key = sender_key(reply)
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
        host.locator('#send').click()
        expect(guest.locator('#messages li').filter(has_text='Desktop mention').locator('.mentioned')).to_be_visible()
        host_key = sender_key(original)
        # Select a participant directly from the mobile composer.
        guest.locator('#draft').fill('@')
        options = guest.locator('#mention-suggestions:not([hidden]) [role=option]')
        expect(options.first).to_be_visible()
        guest.locator('#draft').fill('@' + host_key[:12])
        option = guest.locator(f'#mention-suggestions [data-key="{host_key}"]')
        expect(option).to_be_visible()
        option.tap()
        expect(guest.locator('#rich-draft')).to_be_visible()
        guest.locator('#draft').press('End')
        guest.locator('#draft').press_sequentially('Mobile mention')
        guest.locator('#send').click()
        expect(host.locator('#messages li').filter(has_text='Mobile mention').locator('.mentioned')).to_be_visible()
        repost(guest, original)
        expect(host.locator('#messages li .rich-context').filter(has_text='Repost of:')).to_contain_text('See https://example.com')
        repost(host, reply)
        expect(guest.locator('#messages li .rich-context').filter(has_text='Repost of:').filter(has_text='A reply')).to_have_count(1)
        raw = image()
        assert len(raw) > 1024 * 1024
        host.locator('#image-file').set_input_files({'name': 'fixture.png', 'mimeType': 'image/png', 'buffer': raw})
        host.locator('#draft').fill('Image test')
        host.locator('#send').click()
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
        metadata_smoke(host, guest)
    print('PASS: cross-browser replies, reposts, mentions, automatic thumbnails, explicit original transfers and image metadata choices')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--relay', default='https://aps1-1.relay.n0.iroh.link/')
    args = parser.parse_args()
    smoke(args.binary, args.relay)
