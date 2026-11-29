"""Responsive lobby regression in real WebKit; build with python browser/build.py first."""
from contextlib import ExitStack
from functools import partial
from http.server import ThreadingHTTPServer
from pathlib import Path
import threading

from playwright.sync_api import expect, sync_playwright

from browser_picker import Quiet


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
        page = browser.new_page(viewport={'width': 1280, 'height': 800})
        page.set_default_timeout(60000)
        page.goto(f'http://127.0.0.1:{server.server_port}/')
        loc = page.locator
        loc('#new-veranda-name').fill('Layout test')
        loc('#new-veranda button[type=submit]').click()
        directory, chat, prompt = map(loc, ('#directory', '#chat', '#room-prompt'))
        expect(prompt).to_be_visible()
        expect(prompt.get_by_role('heading')).to_have_text('Choose a room')
        loc('#language').select_option('ja')
        expect(prompt.get_by_role('heading')).to_have_text('部屋を選んでください')
        expect(chat).to_be_hidden()

        def side_by_side(right):
            expect(directory).to_be_visible()
            expect(right).to_be_visible()
            left, panel = directory.bounding_box(), right.bounding_box()
            assert left['x'] + left['width'] <= panel['x']
            assert abs(left['y'] - panel['y']) < 2

        def room(name):
            return loc('#rooms button').filter(has_text=name)

        def enter(name):
            room(name).click()
            expect(loc('#room-name')).to_have_text('#' + name)
            expect(room(name)).to_have_attribute('aria-current', 'true')

        side_by_side(prompt)
        enter('雑談')
        expect(prompt).to_be_hidden()
        side_by_side(chat)
        expect(loc('#back-to-lobby')).to_have_text('選択を解除')
        assert room('雑談').evaluate('(el) => getComputedStyle(el).backgroundColor') != room('もくもく').evaluate('(el) => getComputedStyle(el).backgroundColor')
        draft = loc('#draft')
        draft.fill('draft survives')
        room('雑談').click()
        expect(draft).to_have_value('draft survives')
        draft.focus()
        for width, height in ((1024, 768), (820, 1180), (390, 844), (1280, 800)):
            page.set_viewport_size({'width': width, 'height': height})
            if width < 768:
                expect(directory).to_be_hidden()
            else:
                side_by_side(chat)
            expect(chat).to_be_visible()
            expect(draft).to_have_value('draft survives')
            expect(draft).to_be_focused()
            if width >= 768:
                expect(loc('#send')).to_be_in_viewport()
        # Overflow the panel without hitting the five-post flood limit.
        for i in range(4):
            text = f'{i}: ' + '\n'.join(['long history line'] * 20)
            draft.fill(text)
            draft.press('Control+Enter')
            expect(loc('#messages p').last).to_have_text(text)
        messages = loc('#messages')
        assert messages.evaluate('(el) => el.scrollHeight > el.clientHeight')
        messages.evaluate('(el) => el.scrollTop = 0')
        draft.fill('while reading older posts')
        loc('#send').click()
        expect(messages).to_contain_text('while reading older posts')
        assert messages.evaluate('(el) => el.scrollTop') < 8
        enter('もくもく')
        expect(loc('#back-to-lobby')).to_have_text('退室して選択を解除')
        draft.fill('do not discard')
        page.once('dialog', lambda d: d.dismiss())
        room('雑談').click()
        expect(loc('#room-name')).to_have_text('#もくもく')
        expect(draft).to_have_value('do not discard')
        page.once('dialog', lambda d: d.accept())
        enter('雑談')
        expect(draft).to_have_value('')
        assert messages.evaluate('(el) => el.scrollHeight - el.clientHeight - el.scrollTop') < 8
        loc('#create').locator('..').locator('summary').click()
        loc('#name').fill('New layout room')
        loc('#history').select_option('on')
        loc('#create button').click()
        expect(loc('#room-name')).to_have_text('#New layout room')
        expect(room('New layout room')).to_have_attribute('aria-current', 'true')
        loc('#share-room').click()
        invited = browser.new_page(viewport={'width': 1280, 'height': 800})
        try:
            invited.goto(loc('#room-link').input_value())
            invited.locator('#join').click()
            expect(invited.locator('#room-name')).to_have_text('#New layout room', timeout=60000)
            expect(invited.locator('#directory')).to_be_hidden()
            expect(invited.locator('#back-to-lobby')).to_have_text('← Rooms')
            invited.locator('#back-to-lobby').click()
            expect(invited.locator('#room-prompt')).to_be_visible()
            expect(invited.locator('#directory')).to_be_visible()
        finally:
            invited.close()
        page.set_viewport_size({'width': 390, 'height': 844})
        expect(directory).to_be_hidden()
        expect(loc('#back-to-lobby')).to_have_text('← 部屋一覧')
        loc('#back-to-lobby').click()
        expect(directory).to_be_visible()
        expect(chat).to_be_hidden()
        expect(prompt).to_be_hidden()
        page.set_viewport_size({'width': 1280, 'height': 800})
        side_by_side(prompt)
    print('PASS: responsive lobby, room switching, drafts, scrolling and compose')


if __name__ == '__main__':
    run()
