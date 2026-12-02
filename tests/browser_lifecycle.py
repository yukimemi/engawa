"""Lifecycle, selected-room reconnect, and cancellation in two real WebKit contexts.

Build the browser site with python browser/build.py, then run this script.
"""
from contextlib import ExitStack
from functools import partial
from http.server import ThreadingHTTPServer
from pathlib import Path
import threading

from playwright.sync_api import expect, sync_playwright

from browser_picker import Quiet


def scenario(browser, base):
    with ExitStack() as stack:
        def phone():
            context = browser.new_context(viewport={'width': 390, 'height': 844},
                                          is_mobile=True, has_touch=True, locale='en-US')
            stack.callback(context.close)
            context.set_default_timeout(60_000)
            return context.new_page()

        host, guest = phone(), phone()
        h, g = host.locator, guest.locator
        host.goto(base)
        h('#new-veranda-name').fill('Lifecycle test')
        h('#new-veranda button').click()
        expect(h('#directory')).to_be_visible()
        h('#open-create').click()
        h('#name').fill('Selected room')
        h('#history').select_option('on')
        h('#create button[type=submit]').click()
        expect(h('#chat')).to_be_visible()
        h('#open-settings').click()
        h('#share-veranda').click()
        invite = h('#share-link').input_value()
        h('#close-settings').click()

        guest.goto(invite)
        g('#join').click()
        g('#rooms button').filter(has_text='Selected room').click()
        expect(g('#connection-indicator')).to_have_text('Connected')
        g('#draft').fill('Keep this draft during suspension')
        state = guest.evaluate('history.state')

        # Simulate the events issued when a document enters/restores from BFCache.
        # The old implementation stopped the session on pagehide and rebuilt the view
        # via prepare() on pageshow, losing both selection and draft.
        guest.evaluate("""() => {
            window.dispatchEvent(new PageTransitionEvent('pagehide', {persisted: true}));
            window.dispatchEvent(new PageTransitionEvent('pageshow', {persisted: true}));
            document.dispatchEvent(new Event('visibilitychange'));
            window.dispatchEvent(new Event('online'));
            navigator.connection?.dispatchEvent(new Event('change'));
        }""")
        expect(g('#room-name')).to_have_text('#Selected room')
        expect(g('#draft')).to_have_value('Keep this draft during suspension')
        assert guest.evaluate('history.state') == state
        expect(g('#send')).to_be_enabled()
        g('#send').click()
        expect(h('#messages').get_by_text('Keep this draft during suspension', exact=True)).to_have_count(1)

        def disconnect_host():
            h('#open-settings').click()
            h('#session-menu summary').click()
            host.once('dialog', lambda d: d.accept())
            h('#leave').click()
            expect(h('#picker')).to_be_visible()
            expect(g('#retry')).to_be_visible()
            expect(g('#connection-indicator')).to_have_text('No peers')

        def reconnect_host():
            h('#verandas li').filter(has_text='Lifecycle test').locator('[data-action=open]').click()
            h('#rooms button').filter(has_text='Selected room').click()
            expect(h('#chat')).to_be_visible()

        # Replacing a failed endpoint must restore the previously selected room, not
        # drop the user in the directory or submit the draft to a different room.
        disconnect_host()
        g('#draft').fill('Keep this draft during reconnect')
        g('#retry').click()
        expect(g('#draft')).to_have_value('Keep this draft during reconnect')
        expect(g('#send')).to_be_disabled()
        reconnect_host()
        expect(g('#connection-indicator')).to_have_text('Connected')
        expect(g('#room-name')).to_have_text('#Selected room')
        expect(g('#draft')).to_have_value('Keep this draft during reconnect')
        assert guest.evaluate('history.state') == state
        g('#send').click()
        expect(h('#messages').get_by_text('Keep this draft during reconnect', exact=True)).to_have_count(1)

        # An explicit room exit while retrying cancels restoration and its draft.
        disconnect_host()
        g('#draft').fill('Never post this')
        g('#retry').click()
        g('#back-to-lobby').click()
        expect(g('#chat')).to_be_hidden()
        reconnect_host()
        expect(g('#rooms button').filter(has_text='Selected room')).to_be_enabled()
        expect(g('#chat')).to_be_hidden()
        expect(g('#draft')).to_have_value('')
        guest.wait_for_function('history.state?.pos === 0')
        g('#rooms button').filter(has_text='Selected room').click()
        expect(g('#connection-indicator')).to_have_text('Connected')
        expect(g('#draft')).to_have_value('')
        expect(h('#messages').get_by_text('Never post this', exact=True)).to_have_count(0)


def run():
    site = Path(__file__).resolve().parents[1] / 'target/invite-site'
    if not (site / 'pkg/engawa_browser_bg.wasm').exists():
        raise SystemExit('Build the site with python browser/build.py first')
    with ExitStack() as stack:
        server = stack.enter_context(ThreadingHTTPServer(('127.0.0.1', 0), partial(Quiet, directory=str(site))))
        threading.Thread(target=server.serve_forever, daemon=True).start()
        stack.callback(server.shutdown)
        pw = stack.enter_context(sync_playwright())
        browser = pw.webkit.launch()
        stack.callback(browser.close)
        scenario(browser, f'http://127.0.0.1:{server.server_port}/')
    print('PASS: BFCache/visibility/online resume, draft-preserving reconnect, and cancelled room restoration')


if __name__ == '__main__':
    run()
