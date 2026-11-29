"""Exercise the picker and a real relay with two isolated phone browsers, no native node.

python tests/browser_picker.py [--site https://your-host/engawa/]
"""
import argparse
from contextlib import ExitStack
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import threading
from urllib.parse import urlsplit, parse_qs

from playwright.sync_api import expect, sync_playwright


class Quiet(SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


def run(base):
    with ExitStack() as stack:
        if not base:
            site = Path(__file__).resolve().parents[1] / 'target/invite-site'
            if not (site / 'pkg/engawa_browser_bg.wasm').exists():
                raise SystemExit('Build the site with python browser/build.py first')
            server = stack.enter_context(ThreadingHTTPServer(('127.0.0.1', 0), partial(Quiet, directory=str(site))))
            threading.Thread(target=server.serve_forever, daemon=True).start()
            stack.callback(server.shutdown)
            base = f'http://127.0.0.1:{server.server_port}/'
        pw = stack.enter_context(sync_playwright())
        browser = pw.webkit.launch()
        stack.callback(browser.close)
        def phone():
            page = browser.new_page(viewport={'width': 390, 'height': 844}, is_mobile=True, has_touch=True)
            page.set_default_timeout(60000)
            return page
        def select(page, name):
            page.locator('#verandas li').filter(has_text=name).locator('[data-action=open]').click()
            expect(page.locator('#directory')).to_be_visible(timeout=60000)
        def make(name):
            home.locator('#new-veranda-name').fill(name)
            home.locator('#new-veranda button[type=submit]').click()
            expect(home.locator('#directory')).to_be_visible(timeout=60000)
            expect(home.locator('#veranda-name')).to_contain_text(name)
        def lounge(page):
            page.locator('#rooms button').filter(has_text='雑談').click()
            expect(page.locator('#room-name')).to_contain_text('雑談')
        home, friend = phone(), phone()
        home.goto(base)
        expect(home.locator('#picker')).to_be_visible()
        make('庭の縁側')
        assert not urlsplit(home.url).fragment
        home.locator('#share-veranda').click()
        invite = home.locator('#share-link').input_value()
        fields = parse_qs(urlsplit(invite).fragment)
        assert set(fields) == {'v', 'kind', 'peer', 'relay', 'veranda', 'key'} and fields['v'] == ['2']
        lounge(home)
        friend.goto(invite)
        friend.locator('#join').click()
        expect(friend.locator('#directory')).to_be_visible(timeout=60000)
        friend.locator('#save-veranda').click()
        lounge(friend)
        friend.locator('#draft').fill('スマホから庭へ')
        friend.locator('#send').click()
        expect(home.locator('#messages')).to_contain_text('スマホから庭へ', timeout=30000)
        friend.goto('about:blank')
        home.bring_to_front()
        home.locator('#show-picker').click()
        make('海の縁側')
        lounge(home)
        expect(home.locator('#messages li')).to_have_count(0)
        home.locator('#show-picker').click()
        row = home.locator('#verandas li').filter(has_text='庭の縁側')
        home.once('dialog', lambda d: d.accept('うちの庭'))
        row.locator('[data-action=rename]').click()
        expect(home.locator('#verandas').get_by_text('うちの庭', exact=True)).to_be_visible()
        home.goto('about:blank'); home.goto(base)
        select(home, 'うちの庭')
        home.locator('#share-veranda').click()
        assert parse_qs(urlsplit(home.locator('#share-link').input_value()).fragment) == fields
        lounge(home)
        friend.goto(base)
        select(friend, '庭の縁側')
        lounge(friend)
        home.locator('#draft').fill('同じ招待先で再開')
        home.locator('#send').click()
        expect(friend.locator('#messages')).to_contain_text('同じ招待先で再開', timeout=30000)
        friend.locator('#show-picker').click()
        friend.once('dialog', lambda d: d.accept())
        friend.locator('#verandas li').filter(has_text='庭の縁側').locator('[data-action=forget]').click()
        expect(friend.locator('#no-verandas')).to_be_visible()
        friend.goto('about:blank'); friend.goto(base)
        expect(friend.locator('#no-verandas')).to_be_visible()
        friend.goto(invite)
        friend.locator('#join').click()
        expect(friend.locator('#directory')).to_be_visible(timeout=60000)
    print('PASS: two phones, create/invite/chat, switch, isolation, rename, stable rehost, saved guest, forget and rejoin')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--site')
    run(parser.parse_args().site)
