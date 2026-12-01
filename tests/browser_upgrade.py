"""Check moderation's IndexedDB upgrade using two built site directories on the same origin."""
import argparse
from contextlib import ExitStack
from http.server import ThreadingHTTPServer
from pathlib import Path
from threading import Thread

from playwright.sync_api import expect, sync_playwright

from browser_picker import Quiet


def upgrade(previous, current):
    for site in (previous, current):
        if not (site / 'pkg/engawa_browser_bg.wasm').is_file():
            raise SystemExit(f'Not a built Engawa site: {site}')
    active = previous

    class Site(Quiet):
        def __init__(self, *args, **kwargs):
            super().__init__(*args, directory=str(active), **kwargs)

        def end_headers(self):
            self.send_header('Cache-Control', 'no-store')
            super().end_headers()

    with ExitStack() as stack:
        server = stack.enter_context(ThreadingHTTPServer(('127.0.0.1', 0), Site))
        Thread(target=server.serve_forever, daemon=True).start()
        stack.callback(server.shutdown)
        base = f'http://127.0.0.1:{server.server_port}/'
        pw = stack.enter_context(sync_playwright())
        browser = pw.webkit.launch()
        stack.callback(browser.close)
        page = browser.new_page()
        page.set_default_timeout(30000)
        page.goto(base)
        page.locator('#new-veranda-name').fill('Upgrade fixture')
        page.locator('#new-veranda button[type=submit]').click()
        page.locator('#rooms button').filter(has_text='質問').click()
        body = 'Saved by the previous client'
        page.locator('#draft').fill(body)
        page.locator('#send').click()
        post = page.locator('#messages li').filter(has_text=body)
        expect(post.locator('.retract')).to_be_visible()
        # Never synthesize records: it must be the old client that signed and stored the post.
        page.goto('about:blank')
        active = current
        page.goto(base)
        page.locator('#verandas li').filter(has_text='Upgrade fixture').locator('[data-action=open]').click()
        expect(page.locator('#rooms li')).to_have_count(1)
        page.locator('#rooms button').filter(has_text='質問').click()
        expect(post.locator('.retract')).to_be_visible()
        page.locator('#open-settings').click()
        page.locator('#room-moderation > summary').click()
        page.locator('#filter-word').fill('previous client')
        page.locator('#add-word').click()
        expect(post).to_have_count(0)
        page.locator('#moderation-rules [data-action=remove_word]').click()
        page.locator('#close-settings').click()
        expect(post.locator('.retract')).to_be_visible()
        post.locator('.retract').click()
        expect(post).to_have_count(0)
    print('PASS: old browser archive and signing key survive upgrade, filtering and withdrawal')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('previous', type=Path, help='built v0.7.0 site using IndexedDB version 1')
    parser.add_argument('current', type=Path, help='built site with moderation')
    args = parser.parse_args()
    upgrade(args.previous.resolve(), args.current.resolve())
