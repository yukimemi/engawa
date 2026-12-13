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
                  managed=True, owned=True, confirmed_devices=0)
             for c, name in [('b', 'First'), ('c', 'Second')]]
    current = rooms[0]
    pending = []
    posts = []
    hold_state = False

    def reply_state(route):
        invitation = None if current is None else dict(
            v=3, room=current['id'], name=current['name'], history=current['history'],
            peer='d' * 64, relay='https://example.test/', owner={'closed': False})
        moderation = dict(muted=[], blocked=[], words=[]) if current else None
        rows = [dict(room, confirmed_devices=room['confirmed_devices'] + (room is current)) for room in rooms]
        route.fulfill(json=dict(rooms=rows, room=current['id'] if current else None,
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
        elif path in ('/api/rename', '/api/join', '/api/close', '/api/leave'):
            data = request.post_data_json
            if path == '/api/rename':
                current['name'] = data['name']
            elif path == '/api/join':
                current = next(room for room in rooms if room['id'] == data['id'])
            else:
                if path == '/api/close':
                    rooms.remove(current)
                current = None
            hold_state = True
            route.fulfill(status=200)
        elif path == '/api/send':
            posts.append((current['id'], request.post_data_json))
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
        context = browser.new_context(viewport={'width': 1280, 'height': 800})
        context.set_default_timeout(4000)
        context.route('http://localhost/**', serve)
        context.add_init_script("Object.defineProperty(AbortSignal, 'any', {value: undefined})")
        url = f'http://localhost/#token={token}'
        other = context.new_page()
        other.goto(url)
        page = context.new_page()
        page.on('dialog', lambda dialog: dialog.accept())
        page.goto('about:blank')
        page.goto(url)
        loc = page.locator
        expect(loc('#rooms li')).to_have_count(2)
        expect(loc('#room-name')).to_have_text('#First')
        first_count = loc('#rooms li').nth(0).locator('small')
        second_count = loc('#rooms li').nth(1).locator('small')
        expect(first_count).to_have_text('History · Connection confirmed: 1 device')
        expect(second_count).to_have_text('History · Connection confirmed: 0 devices')
        rooms[0]['confirmed_devices'] = 1
        expect(first_count).to_have_text('History · Connection confirmed: 2 devices')
        rooms[0]['confirmed_devices'] = 0

        other_draft = other.locator('#draft')
        expect(other.locator('#room-name')).to_have_text('#First')
        other_draft.fill('Keep this draft when the other tab goes back')
        loc('#open-settings').click()
        page.go_back()
        expect(loc('#settings-dialog')).to_be_hidden()
        expect(loc('#room-name')).to_have_text('#First')
        page.go_forward()
        expect(loc('#settings-dialog')).to_be_visible()
        page.go_back()
        expect(loc('#settings-dialog')).to_be_hidden()
        page.go_back()
        expect(page).to_have_url('about:blank')
        other.wait_for_event('response', predicate=lambda response: response.url.endswith('/api/state'))
        assert current is rooms[0]
        expect(other.locator('#room-name')).to_have_text('#First')
        expect(other_draft).to_have_value('Keep this draft when the other tab goes back')
        page.go_forward()
        expect(loc('#room-name')).to_have_text('#First')

        def assert_invite(room):
            loc('#share-room').click()
            fields = parse_qs(urlsplit(loc('#room-link').input_value()).fragment)
            assert fields['room'] == [room['id']] and fields['name'] == [room['name']]

        loc('#open-settings').click()
        assert_invite(current)
        loc('#close-settings').click()

        def is_state(request):
            return urlsplit(request.url).path == '/api/state'

        def refreshing_state(request):
            return hold_state and is_state(request)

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
        expect(first_count).to_have_text('History · Connection confirmed: 0 devices')
        expect(second_count).to_have_text('History · Connection confirmed: 1 device')
        loc('#open-settings').click()
        assert_invite(current)
        loc('#close-settings').click()

        draft, send = loc('#draft'), loc('#send')
        draft.fill('Only for the second room')
        expect(send).to_be_enabled()
        held = []
        page.route('**/api/state', lambda route: held.append(route))

        def resume_tab():
            # Deliver the visibility notification deterministically in headless WebKit.
            page.evaluate("document.dispatchEvent(new Event('visibilitychange'))")

        with page.expect_request(is_state):
            resume_tab()
        expect(send).to_be_disabled()
        expect(draft).to_have_value('Only for the second room')
        reply_state(held.pop())
        expect(send).to_be_enabled()
        expect(draft).to_have_value('Only for the second room')

        # Leave a pre-resume poll in flight while the other tab changes the room.
        stale = page.wait_for_event('request', predicate=is_state)
        first = rooms[0]['id']
        with other.expect_request(refreshing_state):
            other.locator(f'#rooms button[data-room-id="{first}"]').click()
        release_state()
        expect(other.locator('#room-name')).to_have_text('#Renamed')

        with page.expect_event('requestfailed', predicate=lambda request: request == stale):
            with page.expect_request(is_state):
                resume_tab()
        expect(loc('#room-name')).to_have_text('#Second')
        expect(draft).to_have_value('Only for the second room')
        expect(send).to_be_disabled()
        draft.press('Control+Enter')
        reply_state(held[-1])
        page.unroute('**/api/state')
        expect(loc('#room-name')).to_have_text('#Renamed')
        expect(draft).to_have_value('')
        assert not posts

        draft.fill('For the newly selected room')
        expect(send).to_be_enabled()
        with page.expect_response('**/api/send'):
            send.click()
        assert posts == [(first, {'room': first, 'text': 'For the newly selected room'})]
        expect(draft).to_have_value('')

        loc('#open-settings').click()
        assert_invite(current)
        loc('#room-management').click()
        with page.expect_request(refreshing_state):
            loc('#close-room').click()
        loc('#manage-done').click()
        expect(loc('#room-name')).to_have_text('#Renamed')
        expect(loc('#share-room')).to_be_hidden()
        expect(loc('#room-link')).to_have_value('')
        release_state()
        expect(loc('#room-prompt')).to_be_visible()
        expect(loc('#rooms li')).to_have_count(1)

        with page.expect_request(refreshing_state):
            loc(f'#rooms button[data-room-id="{second}"]').click()
        release_state()
        expect(loc('#room-name')).to_have_text('#Second')
        expect(other.locator('#room-name')).to_have_text('#Second')
        with page.expect_request('**/api/leave') as leave:
            with page.expect_request(refreshing_state):
                loc('#back-to-lobby').click()
        assert leave.value.post_data_json == {'room': second}
        release_state()
        expect(loc('#room-prompt')).to_be_visible()
        expect(other.locator('#room-prompt')).to_be_visible()
        expect(loc('#rooms li')).to_have_count(1)
        browser.close()


if __name__ == '__main__':
    run()
