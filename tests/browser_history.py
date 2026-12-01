"""Browser history traversal regression in real WebKit (mobile and desktop viewports).

Build the site first with python browser/build.py. Drives page.go_back()/go_forward(), which is
what the browser Back/Forward buttons do; the platform swipe gesture itself is not automated.
"""
from contextlib import ExitStack
from functools import partial
from http.server import ThreadingHTTPServer
from pathlib import Path
import threading

from playwright.sync_api import expect, sync_playwright

from browser_picker import Quiet

VIEWPORTS = {
    'mobile': dict(viewport={'width': 390, 'height': 844}, is_mobile=True, has_touch=True),
    'desktop': dict(viewport={'width': 1280, 'height': 800}),
}


def scenario(browser, base, name, options):
    context = browser.new_context(**options)
    context.set_default_timeout(60000)
    page = context.new_page()
    sockets = []
    page.on('websocket', lambda ws: sockets.append(ws))
    loc = page.locator
    page.goto('about:blank')
    page.goto(base)
    loc('#new-veranda-name').fill(f'History {name}')
    loc('#new-veranda button[type=submit]').click()
    expect(loc('#directory')).to_be_visible()
    expect(loc('#rooms li')).to_have_count(0)
    expect(loc('#no-rooms')).to_be_visible()

    def create_room(label, history):
        loc('#open-create').click()
        loc('#name').fill(label)
        loc('#history').select_option('on' if history else 'off')
        loc('#create button[type=submit]').click()
        expect(loc('#room-name')).to_have_text('#' + label)

    create_room('居間', True)
    if name == 'desktop':
        create_room('作業場', False)
    page.goto('about:blank')
    page.goto(base)
    loc('#verandas li').filter(has_text=f'History {name}').locator('[data-action=open]').click()
    expect(loc('#directory')).to_be_visible()
    base_len = page.evaluate('history.length')

    def room(label):
        return loc('#rooms button').filter(has_text=label)

    def enter(label):
        room(label).click()
        expect(loc('#room-name')).to_have_text('#' + label)
        expect(loc('#chat')).to_be_visible()

    def in_lobby():
        expect(loc('#chat')).to_be_hidden()
        expect(loc('#directory')).to_be_visible()
        expect(loc('#veranda-name')).to_contain_text(f'History {name}')

    def state():
        return page.evaluate('history.state')

    def at(pos):
        for _ in range(100):
            if (state() or {}).get('pos') == pos:
                return
            page.wait_for_timeout(50)
        raise AssertionError(f'history position is {state()}, expected {pos}')

    # Picker: Back closes it, Forward reopens it, the close button leaves no extra entry.
    loc('#show-picker').click()
    expect(loc('#picker-dialog')).to_be_visible()
    assert page.evaluate('history.length') == base_len + 1
    page.go_back()
    expect(loc('#picker-dialog')).to_be_hidden()
    in_lobby()
    page.go_forward()
    expect(loc('#picker-dialog')).to_be_visible()
    loc('#close-picker').click()
    expect(loc('#picker-dialog')).to_be_hidden()
    assert page.evaluate('history.length') == base_len + 1  # the entry stays, as a Forward target
    assert '#' not in page.url

    # Room: Back returns to the room list without reconnecting; Forward cannot resurrect the room.
    enter('居間')
    assert page.evaluate('history.length') == base_len + 1
    saved = state()
    assert set(saved) == {'engawa', 'view', 'pos', 'kind', 'index'} and saved['kind'] == 'room' and saved['pos'] == 1
    assert '#' not in page.url
    page.go_back()
    in_lobby()
    page.go_forward()
    in_lobby()
    expect(loc('#chat')).to_be_hidden()
    assert page.evaluate('history.length') == base_len + 1

    # Switching rooms reuses the entry; repeated enter/back cycles do not grow history.
    for _ in range(3):
        enter('居間')
        page.go_back()
        in_lobby()
    enter('居間')
    if name == 'desktop':
        room('作業場').click()
        expect(loc('#room-name')).to_have_text('#作業場')
        assert page.evaluate('history.length') == base_len + 1
        assert state()['pos'] == 1
    assert page.evaluate('history.length') == base_len + 1

    # Settings over a room: Back closes the sheet, then leaves the room.
    loc('#open-settings').click()
    expect(loc('#settings-dialog')).to_be_visible()
    assert state()['kind'] == 'settings' and state()['pos'] == 2
    page.go_back()
    expect(loc('#settings-dialog')).to_be_hidden()
    expect(loc('#chat')).to_be_visible()
    page.go_forward()
    expect(loc('#settings-dialog')).to_be_visible()
    loc('#close-settings').click()
    expect(loc('#settings-dialog')).to_be_hidden()
    expect(loc('#chat')).to_be_visible()
    at(1)

    # The picker opened from settings replaces the settings entry.
    loc('#open-settings').click()
    expect(loc('#settings-dialog')).to_be_visible()
    loc('#show-picker').click()
    expect(loc('#picker-dialog')).to_be_visible()
    assert state()['kind'] == 'picker' and state()['pos'] == 2
    assert page.evaluate('history.length') == base_len + 2
    page.go_back()
    expect(loc('#picker-dialog')).to_be_hidden()
    expect(loc('#chat')).to_be_visible()
    page.go_back()
    in_lobby()

    # An unsent draft survives sheets but is dropped with the room, as with the in-app back button.
    enter('居間')
    loc('#draft').fill('まだ送らない')
    loc('#open-settings').click()
    expect(loc('#settings-dialog')).to_be_visible()
    page.go_back()
    expect(loc('#settings-dialog')).to_be_hidden()
    expect(loc('#draft')).to_have_value('まだ送らない')
    page.go_back()
    in_lobby()

    # Rapid traversal settles without reconnecting.
    enter('居間')
    sockets_before = len(sockets)
    loc('#open-settings').click()
    expect(loc('#settings-dialog')).to_be_visible()
    page.go_back()
    page.go_back()
    in_lobby()
    page.go_forward()
    page.go_forward()
    in_lobby()
    assert len(sockets) == sockets_before

    def update_during_traversal():
        # Force controls() (also called by incoming snapshots) between the
        # history.go request and its real asynchronous popstate.
        page.evaluate("""() => {
            const go = history.go;
            history.go = function(delta) {
                history.go = go;
                go.call(this, delta);
                document.getElementById('draft').dispatchEvent(new Event('input'));
            };
        }""")

    # Switch from a room with a picker open while the old room is still active.
    enter('居間')
    loc('#open-settings').click()
    loc('#show-picker').click()
    at(2)
    update_during_traversal()
    loc('#new-veranda-name').fill(f'History {name} B')
    page.once('dialog', lambda dialog: dialog.accept())
    loc('#new-veranda button[type=submit]').click()
    expect(loc('#veranda-name')).to_contain_text(f'History {name} B')
    in_lobby()
    expect(loc('#rooms li')).to_have_count(0)
    base_state = state()
    assert base_state['index'] == 0
    assert page.evaluate('history.length') == base_len + 2
    page.go_forward()
    at(0)
    assert state() == base_state
    expect(loc('#picker-dialog')).to_be_hidden()
    create_room('居間', True)
    page.go_back()
    in_lobby()
    at(0)

    # Invalid and declined invitations must return to the original room entry,
    # rather than stamping the rejected fragment as another copy of that room.
    loc('#share-veranda').click()
    invite = loc('#share-link').input_value()
    enter('居間')
    loc('#draft').fill('keep this draft')
    room_state = state()
    page.evaluate("location.hash = 'invalid'")
    expect(loc('#error')).to_be_visible()
    at(1)
    assert state() == room_state and page.url == base
    expect(loc('#draft')).to_have_value('keep this draft')
    page.once('dialog', lambda dialog: dialog.dismiss())
    page.evaluate('(url) => { location.href = url; }', invite)
    at(1)
    assert state() == room_state and page.url == base
    expect(loc('#draft')).to_have_value('keep this draft')
    page.go_back()
    in_lobby()
    at(0)

    # The in-app back button and the browser agree: the entry is dropped, Back then leaves the page.
    enter('居間')
    loc('#back-to-lobby').click()
    in_lobby()
    at(0)

    # Disconnect from settings with the same reconciliation race.
    enter('居間')
    loc('#open-settings').click()
    loc('#session-menu summary').click()
    update_during_traversal()
    page.once('dialog', lambda dialog: dialog.accept())
    loc('#leave').click()
    expect(loc('#picker')).to_be_visible()
    expect(loc('#chat')).to_be_hidden()
    at(0)
    assert state()['index'] == 0
    page.go_back()
    expect(page).to_have_url('about:blank')

    context.close()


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
        base = f'http://127.0.0.1:{server.server_port}/'
        for name, options in VIEWPORTS.items():
            scenario(browser, base, name, options)


if __name__ == '__main__':
    run()
