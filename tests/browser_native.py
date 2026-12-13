"""Native dashboard regression in WebKit: python tests/browser_native.py."""
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

from playwright.sync_api import expect, sync_playwright

from browser_actions import rename_room


def run():
    root = Path(__file__).resolve().parents[1]
    html = (root / 'site/index.html').read_text(encoding='utf-8').replace(
        '<head>', '<head><meta name="engawa-native" content="en">', 1)
    token = 'a' * 32
    rooms = [dict(id=c * 64, name=name, history=True, visibility='normal',
                  managed=True, owned=True, active=True)
             for c, name in [('b', 'First'), ('c', 'Second')]]
    current = rooms[0]
    pending = []
    hold_state = False

    def reply_state(route):
        invitation = None if current is None else dict(
            v=3, room=current['id'], name=current['name'], history=current['history'],
            peer='d' * 64, relay='https://example.test/', owner={'closed': False})
        moderation = dict(muted=[], blocked=[], words=[]) if current else None
        route.fulfill(json=dict(rooms=rooms, room=current['id'] if current else None,
                                messages=[], status='Connected', language='en',
                                network_online=True, invite=invitation, moderation=moderation))

    def serve(route):
        nonlocal current, hold_state
        request = route.request
        path = urlsplit(request.url).path
        if path == '/':
            route.fulfill(content_type='text/html', body=html)
        elif path == '/api/state':
            assert request.headers['authorization'] == f'Bearer {token}'
            if hold_state:
                pending.append(route)
            else:
                reply_state(route)
        elif path in ('/api/rename', '/api/join', '/api/close'):
            data = request.post_data_json
            if path == '/api/rename':
                current['name'] = data['name']
            elif path == '/api/join':
                current = next(room for room in rooms if room['id'] == data['id'])
            else:
                rooms.remove(current)
                current = None
            hold_state = True
            route.fulfill(status=200)
        else:
            base = root if path.startswith('/assets/') else root / 'site'
            route.fulfill(path=base / path.lstrip('/'))

    def release_state():
        nonlocal hold_state
        hold_state = False
        for route in pending:
            reply_state(route)
        pending.clear()

    with sync_playwright() as pw:
        browser = pw.webkit.launch()
        page = browser.new_page(viewport={'width': 1280, 'height': 800})
        page.set_default_timeout(4000)
        page.route('http://localhost/**', serve)
        page.add_init_script("Object.defineProperty(AbortSignal, 'any', {value: undefined})")
        page.on('dialog', lambda dialog: dialog.accept())
        page.goto(f'http://localhost/#token={token}')
        loc = page.locator
        expect(loc('#rooms li')).to_have_count(2)
        expect(loc('#room-name')).to_have_text('#First')

        def assert_invite(room):
            loc('#share-room').click()
            fields = parse_qs(urlsplit(loc('#room-link').input_value()).fragment)
            assert fields['room'] == [room['id']] and fields['name'] == [room['name']]

        loc('#open-settings').click()
        assert_invite(current)
        loc('#close-settings').click()

        def refreshing_state(request):
            return hold_state and urlsplit(request.url).path == '/api/state'

        with page.expect_request(refreshing_state):
            rename_room(page, 'Renamed')
        loc('#manage-done').click()
        expect(loc('#room-name')).to_have_text('#First')
        expect(loc('#share-room')).to_be_hidden()
        expect(loc('#room-link')).to_have_value('')
        release_state()
        expect(loc('#room-name')).to_have_text('#Renamed')
        assert_invite(current)
        loc('#close-settings').click()

        second = rooms[1]['id']
        with page.expect_request(refreshing_state):
            loc(f'#rooms button[data-room-id="{second}"]').click()
        loc('#open-settings').click()
        expect(loc('#room-name')).to_have_text('#Renamed')
        expect(loc('#share-room')).to_be_hidden()
        release_state()
        expect(loc('#room-name')).to_have_text('#Second')
        loc('#open-settings').click()
        assert_invite(current)

        loc('#room-management').click()
        with page.expect_request(refreshing_state):
            loc('#close-room').click()
        loc('#manage-done').click()
        expect(loc('#room-name')).to_have_text('#Second')
        expect(loc('#share-room')).to_be_hidden()
        expect(loc('#room-link')).to_have_value('')
        release_state()
        expect(loc('#room-prompt')).to_be_visible()
        expect(loc('#rooms li')).to_have_count(1)
        browser.close()


if __name__ == '__main__':
    run()
