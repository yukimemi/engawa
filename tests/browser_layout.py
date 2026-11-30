"""Responsive lobby regression in real WebKit; build with python browser/build.py first."""
from contextlib import ExitStack
from datetime import datetime, timedelta, timezone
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
        expect(loc('#connection-indicator')).to_have_text('ピアなし')
        expect(loc('#status')).to_contain_text('他の参加者を待っています')
        expect(prompt).to_be_hidden()
        side_by_side(chat)
        expect(loc('#back-to-lobby')).to_have_text('選択を解除')
        assert room('雑談').evaluate('(el) => getComputedStyle(el).backgroundColor') != room('もくもく').evaluate('(el) => getComputedStyle(el).backgroundColor')
        assert loc('#messages').bounding_box()['height'] > 500
        expect(room('雑談')).to_contain_text('履歴あり')
        expect(room('もくもく')).to_contain_text('その場だけ')
        settings_button = loc('#rooms li').filter(has_text='雑談').locator('.room-settings')
        expect(settings_button).to_have_accessible_name('「#雑談」の自分用表示設定')
        settings_button.focus()
        page.keyboard.press('Enter')
        expect(loc('#room-prefs')).to_be_visible()
        page.keyboard.press('Escape')
        expect(loc('#room-prefs')).to_be_hidden()
        expect(settings_button).to_be_focused()
        room_buttons = loc('#rooms button[data-room-id]')
        room_buttons.first.focus()
        page.keyboard.press('ArrowDown')
        expect(room_buttons.nth(1)).to_be_focused()
        page.keyboard.press('ArrowUp')
        expect(room_buttons.first).to_be_focused()
        room('雑談').focus()
        room('雑談').press('Shift+F10')
        expect(loc('#room-prefs')).to_be_visible()
        expect(loc('#pref-official-name')).to_have_text('雑談')
        loc('#pref-alias').fill('Local alias')
        loc('#pref-save-alias').click()
        expect(loc('#room-name')).to_have_text('#Local alias')
        loc('#pref-mute').click()
        expect(loc('#hidden-count')).to_have_text('1')
        loc('#pref-done').click()
        loc('#hidden-room-list summary').click()
        hidden = loc('#hidden-rooms li').filter(has_text='Local alias')
        hidden.locator('.room-settings').click()
        loc('#pref-show').click()
        expect(loc('#hidden-count')).to_have_text('0')
        loc('#pref-alias').fill('')
        loc('#pref-save-alias').click()
        expect(loc('#room-name')).to_have_text('#雑談')
        loc('#pref-done').click()
        expect(room('雑談')).to_have_attribute('aria-current', 'true')
        loc('#open-settings').click()
        expect(loc('#current-room-prefs')).to_be_hidden()
        expect(loc('#room-management')).to_be_hidden()
        loc('#close-settings').click()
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
        # Keep the burst below the posting limit of five messages per ten seconds.
        stamp = datetime.now(timezone.utc) - timedelta(minutes=2)

        def advance_post_clock():
            nonlocal stamp
            stamp += timedelta(seconds=3)
            page.clock.set_system_time(stamp)

        for i in range(15):
            advance_post_clock()
            text = f'{i}: ' + '\n'.join(['long history line'] * 5)
            draft.fill(text)
            expect(loc('#send')).to_be_enabled()
            draft.press('Control+Enter')
            expect(loc('#messages').get_by_text(text, exact=True)).to_have_count(1)
            expect(draft).to_have_value('')
        messages = loc('#messages')
        assert messages.evaluate('(el) => el.scrollHeight > el.clientHeight')
        messages.evaluate('(el) => el.scrollTop = 0')
        advance_post_clock()
        draft.fill('while reading older posts')
        loc('#send').click()
        expect(messages).to_contain_text('while reading older posts')
        assert messages.evaluate('(el) => el.scrollTop') < 8
        expect(draft).to_have_value('')
        loc('#open-settings').click()
        loc('#close-settings').click()
        assert messages.evaluate('(el) => el.scrollTop') < 8
        for i in range(8):
            advance_post_clock()
            text = f'Short post {i}'
            draft.fill(text)
            expect(loc('#send')).to_be_enabled()
            draft.press('Control+Enter')
            expect(loc('#messages').get_by_text(text, exact=True)).to_have_count(1)
            expect(draft).to_have_value('')
        page.clock.set_system_time(datetime.now(timezone.utc))
        messages.evaluate('(el) => el.scrollTop = el.scrollHeight')
        for width, height in ((320, 568), (360, 640), (360, 780), (360, 803), (390, 844), (640, 360), (390, 400)):
            page.set_viewport_size({'width': width, 'height': height})
            expect(loc('#send')).to_be_in_viewport(ratio=1)
            expect(loc('#open-settings')).to_be_in_viewport(ratio=1)
            header_height = loc('#room-header').bounding_box()['height']
            composer_height = loc('#compose').bounding_box()['height']
            assert header_height <= 64
            assert page.evaluate('document.documentElement.scrollWidth <= innerWidth')
            assert messages.bounding_box()['height'] > 100
            if height >= 568:
                visible = messages.locator('li').evaluate_all('''rows => rows.filter(row => {
                    const bounds = row.getBoundingClientRect();
                    const list = row.parentElement.getBoundingClientRect();
                    return bounds.top >= list.top && bounds.bottom <= list.bottom;
                }).length''')
                assert visible >= 3, (width, height, visible)
                assert composer_height < 130, (width, height, composer_height)
                assert messages.bounding_box()['height'] > height * .4
                print(f'{width}x{height}: {visible} visible posts, header {header_height:.1f}px, composer {composer_height:.1f}px')
            one_line = draft.bounding_box()['height']
            draft.fill('日' * 307)
            expect(loc('#size')).not_to_have_class('near-limit')
            draft.fill('日' * 308)
            expect(loc('#size')).to_have_class('near-limit')
            expect(loc('#send')).to_be_enabled()
            draft.fill('日' * 350)
            expect(loc('#send')).to_be_disabled()
            expect(loc('#size')).to_have_text('1050 / 1024 バイト')
            expect(loc('#size')).to_have_class('over-limit')
            draft.fill('one\n two\n three')
            assert one_line < draft.bounding_box()['height'] <= height * .3 + 1
            expect(loc('#send')).to_be_in_viewport(ratio=1)
            expect(draft).to_be_focused()
            draft.fill('')
            expect(loc('#size')).not_to_have_class('near-limit')
            loc('#open-settings').click()
            expect(loc('#settings-dialog')).to_be_visible()
            expect(loc('#room-policy')).to_be_visible()
            expect(loc('#current-room-prefs')).to_be_visible()
            loc('#language').select_option('en')
            expect(loc('#settings-title')).to_have_text('Room settings')
            loc('#language').select_option('ja')
            page.keyboard.press('Escape')
            expect(loc('#settings-dialog')).to_be_hidden()
            expect(loc('#open-settings')).to_be_focused()
        page.set_viewport_size({'width': 1280, 'height': 800})
        # Measuring a tall draft must not clamp a reader near (but not at) the tail.
        draft.fill('line\n' * 40)
        messages.evaluate('(el) => el.scrollTop = el.scrollHeight - el.clientHeight - 24')
        list_top = messages.evaluate('(el) => el.scrollTop')
        draft.fill('line\n' * 41)
        assert abs(messages.evaluate('(el) => el.scrollTop') - list_top) < 2
        draft.fill('')
        messages.evaluate('(el) => el.scrollTop = el.scrollHeight')
        draft.fill('line\n' * 40)
        assert messages.evaluate('(el) => el.scrollHeight - el.clientHeight - el.scrollTop') < 8
        draft.fill('')
        loc('#posting-identity').click()
        expect(loc('#handle')).to_be_focused()
        loc('#handle').fill('Layout handle')
        loc('#save-identity').click()
        loc('#close-settings').click()
        expect(loc('#posting-identity')).to_contain_text('Layout handle')
        expect(loc('#posting-identity')).to_be_focused()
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
        loc('#open-create').click()
        loc('#name').fill('New layout room')
        loc('#history').select_option('on')
        loc('#create button').click()
        expect(loc('#room-name')).to_have_text('#New layout room')
        expect(room('New layout room')).to_have_attribute('aria-current', 'true')
        loc('#open-settings').click()
        expect(loc('#room-management')).to_be_visible()
        loc('#room-management').click()
        expect(loc('#room-manage')).to_be_visible()
        expect(loc('#rename-name')).to_be_focused()
        loc('#rename-name').fill('Renamed layout room')
        loc('#rename-room').click()
        expect(loc('#room-name')).to_have_text('#Renamed layout room')
        page.once('dialog', lambda d: d.dismiss())
        loc('#close-room').click()
        expect(loc('#room-name')).to_have_text('#Renamed layout room')
        loc('#rename-name').fill('New layout room')
        loc('#rename-room').click()
        expect(loc('#room-name')).to_have_text('#New layout room')
        page.keyboard.press('Escape')
        expect(loc('#room-manage')).to_be_hidden()
        expect(loc('#room-management')).to_be_focused()
        loc('#share-room').click()
        invitation = loc('#room-link').input_value()
        invited = browser.new_page(viewport={'width': 1280, 'height': 800})
        try:
            invited.goto(invitation)
            loc('#close-settings').click()
            invited.locator('#join').click()
            expect(invited.locator('#room-name')).to_have_text('#New layout room', timeout=60000)
            expect(invited.locator('#directory')).to_be_hidden()
            invited.locator('#open-settings').click()
            expect(invited.locator('#room-management')).to_be_hidden()
            expect(invited.locator('#current-room-prefs')).to_be_visible()
            invited.locator('#close-settings').click()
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
        enter('New layout room')
        phone = browser.new_page(viewport={'width': 360, 'height': 803}, is_mobile=True, has_touch=True)
        try:
            phone.goto(invitation)
            phone.locator('#join').click()
            expect(phone.locator('#room-name')).to_have_text('#New layout room', timeout=60000)
            expect(phone.locator('#connection-indicator')).to_have_text('Connected')
            expect(loc('#connection-indicator')).to_have_text('接続済み')
            for i in range(3):
                text = f'Mobile post {i}'
                phone.locator('#draft').fill(text)
                phone.locator('#send').tap()
                expect(phone.locator('#messages').get_by_text(text, exact=True)).to_have_count(1)
                expect(phone.locator('#draft')).to_have_value('')
                expect(phone.locator('#draft')).to_be_focused()
            phone.locator('#open-settings').tap()
            phone.locator('#room-moderation > summary').tap()
            phone.locator('#filter-word').fill('Mobile post 1')
            phone.locator('#add-word').tap()
            expect(phone.locator('#messages li')).to_have_count(2)
            phone.locator('#moderation-rules [data-action=remove_word]').tap()
            expect(phone.locator('#messages li')).to_have_count(3)
            phone.locator('#close-settings').tap()
            phone.locator('#messages li').filter(has_text='Mobile post 1').locator('.retract').tap()
            expect(phone.locator('#messages li')).to_have_count(2)
            loc('#open-settings').click()
            loc('#session-menu > summary').click()
            page.once('dialog', lambda d: d.accept())
            loc('#leave').click()
            expect(phone.locator('#connection-indicator')).to_have_text('No peers', timeout=60000)
            expect(phone.locator('#status')).to_be_visible()
            expect(phone.locator('#retry')).to_be_in_viewport(ratio=1)
            expect(phone.locator('#send')).to_be_disabled()
            expect(phone.locator('#messages li')).to_have_count(2)
            expect(phone.locator('#draft')).to_be_in_viewport(ratio=1)
            phone.locator('#open-settings').click()
            expect(phone.locator('#status')).to_be_visible()
            phone.locator('#close-settings').click()
            expect(phone.locator('#retry')).to_be_in_viewport(ratio=1)
            phone.set_viewport_size({'width': 360, 'height': 400})
            expect(phone.locator('#retry')).to_be_in_viewport(ratio=1)
            expect(phone.locator('#draft')).to_be_in_viewport(ratio=1)
            phone.locator('#retry').tap()
            expect(phone.locator('#status')).to_contain_text('Connecting')
            loc('#verandas li').filter(has_text='Layout test').locator('[data-action=open]').click()
            expect(directory).to_be_visible(timeout=60000)
            enter('New layout room')
            expect(phone.locator('#room-name')).to_have_text('#New layout room', timeout=60000)
            expect(phone.locator('#connection-indicator')).to_have_text('Connected')
            loc('#open-settings').click()
            loc('#room-management').click()
            page.once('dialog', lambda d: d.accept())
            loc('#close-room').click()
            expect(chat).to_be_hidden()
            expect(room('New layout room')).to_have_count(0)
            expect(phone.locator('#chat')).to_be_hidden(timeout=60000)
        finally:
            phone.close()
    print('PASS: responsive lobby, room switching, drafts, scrolling and compose')


if __name__ == '__main__':
    run()
