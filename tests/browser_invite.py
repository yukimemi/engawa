"""Opt-in real relay smoke: python tests/browser_invite.py <engawa executable>.

Requires a built invite site, Python Playwright with WebKit, and relay access.
The host uses a random room and does not announce it to the public veranda.
"""
import argparse
from contextlib import ExitStack
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import tempfile
import threading
import tomllib
from urllib.parse import parse_qs, urlencode, urlsplit

from playwright.sync_api import expect, sync_playwright

from browser_actions import assert_not_room_owner, copy_room_invite, create_room, open_sender_actions, rename_room


class Static(SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


def stop_node(node):
    node.stdin.close()
    try:
        node.wait(timeout=8)
    except subprocess.TimeoutExpired:
        node.kill()
        node.wait()
    finally:
        node.stdout.close()


def disconnect(page):
    if page.locator('#chat').is_visible():
        page.locator('#open-settings').click()
    page.locator('#session-menu > summary').click()
    page.locator('#leave').click()
    expect(page.locator('#picker')).to_be_visible()
    assert not urlsplit(page.url).fragment


def check_retention(writer, reader, lobby_url, phone_label, *, private=False):
    def reconnect(page):
        disconnect(page)
        page.goto('about:blank')  # Drop the Wasm instance; keep only the browser profile.
        page.goto(lobby_url)
        page.locator('#join').click()
        expect(page.locator('#directory')).to_be_visible(timeout=60000)

    def enter(page, name):
        page.locator('#rooms button').filter(has_text=name).click()
        expect(page.locator('#room-name')).to_contain_text(name)

    def post(page, text):
        page.locator('#draft').fill(text)
        page.locator('#send').click()
        expect(page.locator('#messages').get_by_text(text, exact=True)).to_have_count(1)

    retained_name = 'retention-history' if private else '質問'
    live_name = 'retention-live' if private else 'もくもく'
    if private:
        create_room(writer, retained_name, history=True)
    else:
        enter(writer, retained_name)
    post(writer, 'A wrote this alone')
    if private:
        expect(reader.locator('#rooms button').filter(has_text=retained_name)).to_have_count(1, timeout=60000)
    reconnect(writer)
    enter(reader, retained_name)
    post(reader, 'B wrote while A was away')
    expect(reader.locator('#messages')).not_to_contain_text('A wrote this alone')
    enter(writer, retained_name)
    owned = writer.locator('#messages li').filter(has_text='A wrote this alone')
    expect(owned.locator('.retract')).to_be_visible()
    for page in (reader, writer):
        for text in ('A wrote this alone', 'B wrote while A was away'):
            expect(page.get_by_text(text, exact=True)).to_have_count(1, timeout=60000)
    post(writer, 'Same trip after restart in another room')
    synced = reader.locator('#messages li').filter(has_text='Same trip after restart in another room')
    expect(synced.locator('small')).to_have_text(phone_label, timeout=30000)
    writer.locator('#posting-identity').click()
    writer.locator('#handle').fill('つばめ')
    writer.locator('#trip').uncheck()
    writer.locator('#save-identity').click()
    writer.locator('#close-settings').click()
    post(writer, 'Just a name')
    expect(reader.locator('#messages li').filter(has_text='Just a name').locator('small')).to_have_text('つばめ', timeout=30000)
    expect(synced.locator('small')).to_have_text(phone_label)
    owned.locator('.retract').click()
    expect(reader.get_by_text('A wrote this alone', exact=True)).to_have_count(0, timeout=30000)
    reconnect(writer)
    reconnect(reader)
    enter(writer, retained_name)
    expect(writer.get_by_text('B wrote while A was away', exact=True)).to_be_visible()
    expect(writer.get_by_text('A wrote this alone', exact=True)).to_have_count(0)
    writer.locator('#back-to-lobby').click()

    if private:
        create_room(reader, live_name, history=False)
    else:
        enter(reader, live_name)
    post(reader, 'Live only, never restored')
    reader.locator('#back-to-lobby').click()
    enter(reader, live_name)
    expect(reader.get_by_text('Live only, never restored', exact=True)).to_be_visible()
    reconnect(reader)
    enter(reader, live_name)
    expect(reader.locator('#empty')).to_be_visible()
    expect(reader.get_by_text('Live only, never restored', exact=True)).to_have_count(0)
    reader.locator('#back-to-lobby').click()


def check_lobby(engine, host, guest, room_url, lobby_url, desktop_room, phone_label, *, private=False):
    back = guest.locator('#back-to-lobby')
    expect(back).to_have_text('← 部屋一覧')
    back.click()
    expect(guest.locator('#directory')).to_be_visible(timeout=60000)
    guest.locator('#rooms button').filter(has_text=desktop_room).click(timeout=60000)
    expect(guest.locator('#messages')).to_contain_text('Before the phone joined', timeout=60000)
    guest.locator('#back-to-lobby').click()
    expect(guest.locator('#directory')).to_be_visible()

    other = engine.new_page(viewport={'width': 390, 'height': 844}, is_mobile=True, has_touch=True)
    try:
        other.goto(room_url)
        other.locator('#language').select_option('ja')
        expect(other.locator('#invite-target')).to_contain_text(parse_qs(urlsplit(room_url).fragment)['name'][0])
        other.locator('#open-lobby').click()
        expect(other.locator('#directory')).to_be_visible(timeout=60000)
        check_retention(guest, other, lobby_url, phone_label, private=private)
        # Create the room on a phone: its advertised endpoint is not the inviting PC.
        phone_room = 'from-phone-' + secrets.token_hex(5)
        create_room(guest, phone_room, history=True)
        phone_invite = copy_room_invite(guest)
        phone_fields = parse_qs(urlsplit(phone_invite).fragment)
        assert phone_fields['v'] in (['3'], ['4'])
        assert set(json.loads(phone_fields['owner'][0])) == {'key', 'revision', 'closed', 'signature'}
        other.locator('#rooms button[data-room-id]').filter(has_text=phone_room).click(timeout=60000)
        expect(host.locator('#room-name')).to_have_text('#' + desktop_room)
        other.locator('#draft').fill('a different mobile peer joined')
        other.locator('#send').click()
        expect(guest.locator('#messages')).to_contain_text('a different mobile peer joined', timeout=30000)
        expect(host.locator('#messages')).not_to_contain_text('a different mobile peer joined')
        host.locator('#rooms button[data-room-id]').filter(has_text=phone_room).click(timeout=60000)
        expect(host.locator('#room-name')).to_have_text('#' + phone_room)
        expect(host.locator('#messages')).to_contain_text('a different mobile peer joined', timeout=60000)
        host.locator('#draft').fill('desktop joined the phone-created room')
        host.locator('#send').click()
        expect(other.locator('#messages')).to_contain_text('desktop joined the phone-created room', timeout=30000)
        for page in (host, other):
            assert_not_room_owner(page)
        renamed = phone_room + '-renamed'
        rename_room(guest, renamed)
        expect(other.locator('#room-name')).to_have_text('#' + renamed, timeout=60000)
        expect(host.locator('#room-name')).to_have_text('#' + renamed, timeout=60000)
        expect(other.locator('#messages')).to_contain_text('desktop joined the phone-created room')
        guest.once('dialog', lambda d: d.dismiss())
        guest.locator('#close-room').click()
        expect(guest.locator('#room-name')).to_have_text('#' + renamed)
        room_id = phone_fields['room'][0]
        room_row = f'#rooms [data-id="{room_id}"]'
        for page in (host, guest, other):
            expect(page.locator(room_row)).to_have_count(1)
        guest.once('dialog', lambda d: d.accept())
        guest.locator('#close-room').click()
        expect(other.locator('#directory')).to_be_visible(timeout=60000)
        for page in (host, guest, other):
            expect(page.locator(room_row)).to_have_count(0)
        # A participant that learned the close cannot reopen even the original signed invite.
        other.goto('about:blank')
        other.goto(phone_invite)
        other.locator('#join').click()
        expect(other.locator('#error')).to_contain_text('閉じられて', timeout=60000)
        expect(other.locator('#chat')).to_be_hidden()
        expect(guest.locator('#directory')).to_be_visible()
        expect(guest.locator('#messages li')).to_have_count(0)
        disconnect(guest)
    finally:
        other.close()


def check_private_invite(engine, invite, lobby_url, key, name):
    # A copied endpoint/room ID without the correct key cannot be used as a room invite.
    probe = engine.new_page()
    try:
        for malformed in (invite.replace('#', '?key=not-a-real-secret#', 1),
                          invite.replace('v=4', 'v=2', 1)):
            probe.goto(malformed)
            expect(probe.locator('#error')).to_be_visible(timeout=30000)
            expect(probe.locator('#join')).to_be_disabled()
            assert key not in probe.locator('body').inner_text()
        for wrong in (secrets.token_hex(32), None):
            fields = {k: v[0] for k, v in parse_qs(urlsplit(invite).fragment).items()}
            if wrong is None:
                fields.pop('key')
                fields.pop('veranda')
                fields['v'] = '1'
            else:
                fields['key'] = wrong
            probe.goto(invite.split('#')[0] + '#' + urlencode(fields))
            expect(probe.locator('#error')).to_be_visible(timeout=30000)
            expect(probe.locator('#join')).to_be_disabled()
        # With a different valid key and the right sign/endpoint, even the lobby
        # bootstrap fails: no private room list or history is available.
        probe.goto(lobby_url.replace(key, secrets.token_hex(32)))
        probe.locator('#join').click()
        expect(probe.locator('#retry')).to_be_visible(timeout=55000)
        expect(probe.locator('#directory')).to_be_hidden()
        expect(probe.locator('#messages li')).to_have_count(0)
        expect(probe.locator('#veranda-name')).to_contain_text(name)
    finally:
        probe.close()


def open_room_filters(page):
    page.locator('#open-settings').click()
    panel = page.locator('#room-moderation')
    if panel.get_attribute('open') is None:
        panel.locator('summary').click()
    return panel.locator('#moderation-rules')


def desktop_filters(host, guest):
    message = 'Same handle, another device'
    original = host.locator('#messages li').filter(has_text=message)
    open_sender_actions(original).locator('[data-action=mute]').click()
    expect(original).to_have_count(0)
    expect(guest.locator('#messages')).to_contain_text(message)
    expect(host.locator('#messages')).to_contain_text('Hello from the desktop')
    rules = open_room_filters(host)
    rules.locator('[data-kind=muted] [data-action=allow]').click()
    expect(original).to_be_visible()
    host.locator('#filter-word').fill('another device')
    host.locator('#add-word').click()
    expect(original).to_have_count(0)
    rules.locator('[data-action=remove_word]').click()
    expect(original).to_be_visible()
    host.locator('#close-settings').click()
    sender = open_sender_actions(original)
    host.once('dialog', lambda dialog: dialog.accept())
    sender.locator('[data-action=block]').click()
    expect(original).to_have_count(0)
    guest.locator('#draft').fill('Not stored by the blocking profile')
    guest.locator('#send').click()
    expect(guest.locator('#messages')).to_contain_text('Not stored by the blocking profile')
    # Withdraw a previously archived post while blocked. Seeing it disappear after
    # allowing this key proves that a block did not discard the withdrawal.
    guest.locator('#messages li').filter(has_text=message).locator('.retract').click()
    expect(guest.locator('#messages li').filter(has_text=message)).to_have_count(0)
    rules = open_room_filters(host)
    rules.locator('[data-kind=blocked] [data-action=allow]').click()
    expect(rules.locator('li')).to_have_count(0)
    host.locator('#close-settings').click()
    expect(original).to_have_count(0)


def phone_filters(host, guest):
    body = 'Before the phone joined'
    row = guest.locator('#messages li').filter(has_text=body)
    open_sender_actions(row).locator('[data-action=mute]').click()
    expect(row).to_have_count(0)
    expect(host.locator('#messages')).to_contain_text(body)
    rules = open_room_filters(guest)
    rules.locator('[data-action=allow]').click()
    expect(row).to_be_visible()
    guest.locator('#filter-word').fill('phone joined')
    guest.locator('#add-word').click()
    expect(row).to_have_count(0)
    rules.locator('[data-action=remove_word]').click()
    expect(row).to_be_visible()
    guest.locator('#close-settings').click()
    sender = open_sender_actions(row)
    guest.once('dialog', lambda dialog: dialog.accept())
    sender.locator('[data-action=block]').click()
    expect(row).to_have_count(0)
    rules = open_room_filters(guest)
    # No untrusted user data or another profile's rules should change with language.
    guest.locator('#language').select_option('en')
    expect(rules.locator('[data-kind=blocked]')).to_have_count(1)
    guest.locator('#language').select_option('ja')
    rules.locator('[data-action=allow]').click()
    guest.locator('#close-settings').click()
    expect(row).to_be_visible()


def portable_identity(host, guest, invite, code, native_label, local_label):
    def settings():
        guest.locator('#posting-identity').click()

    def post(text, label):
        guest.locator('#draft').fill(text)
        guest.locator('#send').click()
        item = host.locator('#messages li').filter(has_text=text)
        expect(item.locator('small')).to_have_text(label, timeout=30000)
        expect(item.locator('.retract')).to_be_hidden()

    settings()
    field = guest.locator('#trip-code')
    guest.locator('#generate-trip').click()
    expect(field).to_have_value(re.compile(r'^engawa-trip-v1-'))
    guest.locator('#clear-trip').click()
    expect(field).to_have_attribute('type', 'password')
    field.fill(code)
    guest.locator('#import-trip').click()
    expect(field).to_have_value('')
    guest.goto('about:blank')
    guest.goto(invite)
    guest.locator('#join').click()
    expect(guest.locator('#messages')).to_contain_text('Same handle, another device')
    post('Using the desktop trip', native_label)
    original = guest.locator('#messages li').filter(has_text='Before the phone joined')
    expect(original.locator('.retract')).to_be_hidden()
    settings()
    guest.locator('#forget-trip').click()
    guest.locator('#portable-status:not(:empty)').wait_for()
    guest.locator('#close-settings').click()
    post('Back to my original trip', local_label)
    expect(host.locator('#messages li').filter(has_text='Using the desktop trip').locator('small')).to_have_text(native_label)


def check_device_counts(host, guest, lobby_url):
    def room(page, name):
        return page.locator('#rooms button[data-room-id]').filter(has=page.get_by_text('#' + name, exact=True))

    def count(page, name):
        return room(page, name).locator('small')

    def en(devices):
        suffix = 'device' if devices == 1 else 'devices'
        return f'History · Connection confirmed: {devices} {suffix}'

    first, second = 'First room', 'Second room'
    create_room(host, first, history=True)
    expect(count(host, first)).to_have_text('履歴あり · 接続確認：1端末')
    expect(host.locator('#directory-hint')).to_contain_text('P2Pで観測')
    # The guest's Live announcements reach the desktop ahead of their signed time.
    guest.add_init_script('const now = Date.now.bind(Date); Date.now = () => now() + 2000;')
    guest.goto(lobby_url)
    guest.locator('#language').select_option('en')
    guest.locator('#join').click()
    expect(count(guest, first)).to_be_visible()
    expect(count(guest, first)).to_have_text(en(1))
    expect(guest.locator('#directory-hint')).to_contain_text('not people or a complete total')

    room(guest, first).click()
    expect(guest.locator('#room-name')).to_have_text('#' + first)
    expect(count(host, first)).to_have_text('履歴あり · 接続確認：2端末')
    create_room(host, second, history=True)
    expect(count(host, first)).to_have_text('履歴あり · 接続確認：1端末')
    expect(count(host, second)).to_have_text('履歴あり · 接続確認：1端末')
    guest.locator('#back-to-lobby').click()
    expect(count(guest, first)).to_be_visible()
    expect(count(guest, first)).to_have_text(en(1))
    expect(count(guest, second)).to_have_text(en(1))
    room(guest, second).click()
    expect(guest.locator('#room-name')).to_have_text('#' + second)
    expect(count(host, second)).to_have_text('履歴あり · 接続確認：2端末')
    guest.locator('#back-to-lobby').click()
    expect(count(guest, second)).to_be_visible()
    expect(count(guest, second)).to_have_text(en(1))

    # Both displays age the other endpoint's final Live notice without user input.
    expect(count(host, first)).to_have_text('履歴あり · 接続確認：0端末', timeout=100000)
    expect(count(guest, first)).to_have_text(en(0), timeout=100000)
    print('PASS: native and phone room counts update on join, switch, leave, and expiry')


def smoke(binary, relay, base=None, private=False, *, portable=False, check_preferences=False,
          presence=False):
    with ExitStack() as stack:
        if not base:
            site = Path(__file__).resolve().parents[1] / 'target/invite-site'
            if not (site / 'pkg/engawa_browser_bg.wasm').is_file():
                raise SystemExit('Run python browser/build.py first')
            server = stack.enter_context(ThreadingHTTPServer(('127.0.0.1', 0), partial(Static, directory=str(site))))
            threading.Thread(target=server.serve_forever, daemon=True).start()
            stack.callback(server.shutdown)
            base = f'http://127.0.0.1:{server.server_port}/'
        invite_pattern = re.compile('^' + re.escape(base) + '#.+')
        env = {**os.environ, 'ENGAWA_INVITE_BASE': base, 'ENGAWA_INVITE_RELAY': relay, 'ENGAWA_NO_AUTOUPDATE': '1'}
        env.pop('ENGAWA_PEER', None)
        profile = stack.enter_context(tempfile.TemporaryDirectory())
        conf = Path(profile) / 'engawa.toml'
        key = None
        veranda = 'テストさん家の縁側'
        if private:
            subprocess.run([str(binary.resolve()), 'veranda', 'new', veranda, '--out', str(conf)], check=True)
            key = tomllib.loads(conf.read_text(encoding='utf-8'))['veranda']['key']
        else:
            conf.touch()
        trip_config = ''
        if portable:
            recovery = Path(profile) / 'fixture.trip'
            subprocess.run([str(binary.resolve()), 'trip', 'new', '--out', str(recovery)], check=True)
            code = recovery.read_text(encoding='utf-8').strip()
            trip_config = 'trip_file = "fixture.trip"\n'
        conf.write_text('language = "ja"\n' + conf.read_text(encoding='utf-8') +
                        '\n[identity]\nname = "ゆき"\ntrip = true\n' + trip_config, encoding='utf-8')
        env.pop('ENGAWA_LANGUAGE', None)
        node = subprocess.Popen([str(binary.resolve()), '--config', str(conf), '--data-dir', profile, 'serve', '--stdio'],
                                env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        stack.callback(stop_node, node)
        session = json.loads(node.stdout.readline())
        pw = stack.enter_context(sync_playwright())
        engine = pw.webkit.launch()
        stack.callback(engine.close)
        host = engine.new_page()
        phone_profile = engine.new_context(viewport={'width': 390, 'height': 844}, is_mobile=True, has_touch=True)
        stack.callback(phone_profile.close)
        guest = phone_profile.new_page()
        guest.set_default_timeout(60000)
        requests = []
        guest.on('request', lambda req: requests.append(req.url))
        host.add_init_script('AbortSignal.any = undefined; AbortSignal.timeout = undefined;')
        host.goto(session['url'] + '/#token=' + session['token'])
        expect(host.locator('#directory')).to_be_visible(timeout=30000)
        assert host.url == session['url'] + '/', 'dashboard did not clear the session fragment'
        expect(host.locator('html')).to_have_attribute('lang', 'ja')
        expect(host.locator('#show-picker')).to_be_hidden()
        expect(host.locator('#language-setting')).to_be_hidden()
        assert session['token'] not in host.content()
        if private:
            host.set_viewport_size({'width': 390, 'height': 700})
            expect(host.locator('#directory')).to_be_visible()
            expect(host.locator('#room-prompt')).to_be_hidden()
            host.set_viewport_size({'width': 1100, 'height': 800})
            expect(host.locator('#prompt-create')).to_be_visible(timeout=30000)
            expect(host.locator('#rooms li')).to_have_count(0)
            assert key not in host.content()
        else:
            expect(host.locator('#rooms li')).to_have_count(3, timeout=30000)
        host.locator('#share-veranda').click()
        field = host.locator('#share-link')
        expect(field).to_have_value(invite_pattern, timeout=60000)
        lobby_url = field.input_value()
        fields = parse_qs(urlsplit(lobby_url).fragment)
        expected = {'v', 'kind', 'peer', 'relay'}
        if private:
            expected.update({'key', 'veranda'})
            assert fields['key'] == [key] and fields['veranda'] == [veranda]
        assert set(fields) == expected and fields['kind'] == ['lobby'] and fields['v'] == ['2' if private else '1']
        assert lobby_url.startswith(base + '#') and session['token'] not in lobby_url
        if presence:
            check_device_counts(host, guest, lobby_url)
            return
        name = 'phone-' + secrets.token_hex(6)
        create_room(host, name, history=True)
        host.locator('#open-settings').click()
        expect(host.locator('#room-management')).to_be_visible()
        for control in ('#show-picker', '#language-setting', '#identity-settings', '#session-menu'):
            expect(host.locator(control)).to_be_hidden()
        host.locator('#close-settings').click()
        expect(host.locator('#posting-as')).to_contain_text('ゆき')
        host.set_viewport_size({'width': 1100, 'height': 800})
        expect(host.locator('#directory')).to_be_visible()
        host.locator('#draft').fill('Before the phone joined')
        host.set_viewport_size({'width': 390, 'height': 700})
        expect(host.locator('#directory')).to_be_hidden()
        expect(host.locator('#status')).to_be_in_viewport()
        expect(host.locator('#draft')).to_be_in_viewport()
        expect(host.locator('#draft')).to_have_value('Before the phone joined')
        host.set_viewport_size({'width': 1100, 'height': 800})
        expect(host.locator('#directory')).to_be_visible()
        host.locator('#send').click()
        invite = copy_room_invite(host, invite_pattern)
        assert invite.startswith(base + '#') and session['token'] not in invite
        fields = parse_qs(urlsplit(invite).fragment)
        assert fields['v'] == ['4' if private else '3']
        assert set(json.loads(fields['owner'][0])) == {'key', 'revision', 'closed', 'signature'}
        if private and not check_preferences:
            check_private_invite(engine, invite, lobby_url, key, veranda)
        guest.goto(invite)
        expect(guest.locator('#language')).to_have_value('en')
        expect(guest.locator('#invite-title')).to_have_text('Veranda invitation')
        guest.locator('#language').select_option('ja')
        target = guest.locator('#invite-target')
        expect(target).to_be_visible(timeout=30000)
        expect(target).to_contain_text(name)
        policy = guest.locator('#policy')
        expect(policy).to_be_visible()
        expect(policy).to_contain_text('履歴あり')
        expect(guest.locator('#visibility')).to_contain_text('招待制' if private else '公開')
        expect(guest.locator('#join')).to_be_enabled()
        expect(guest.locator('#directory')).to_be_hidden()
        expect(guest.locator('#chat')).to_be_hidden()
        guest.locator('#join').click()
        expect(guest.locator('#messages')).to_contain_text('Before the phone joined', timeout=60000)
        if check_preferences:
            from room_preferences import check
            check(host, guest, invite, name, fields['room'][0])
            print('PASS: private room aliases, mute, block, hidden list, cross-tab exit and invite recovery')
            return
        guest.locator('#draft').fill('こんにちは from the phone')
        guest.locator('#send').click()
        remote = host.locator('#messages li').filter(has_text='こんにちは from the phone')
        expect(remote).to_be_visible(timeout=20000)
        expect(remote.locator('.retract')).to_be_hidden()
        expect(remote.locator('small')).to_have_text('名無しさん')
        native = guest.locator('#messages li').filter(has_text='Before the phone joined').locator('small')
        trip = re.compile(r'^ゆき ◆[a-z2-7]{16}$')
        expect(native).to_have_text(trip)
        native_label = native.inner_text()
        guest.locator('#posting-identity').click()
        guest.locator('#handle').fill('ゆき')
        guest.locator('#trip').check()
        guest.locator('#save-identity').click()
        guest.locator('#close-settings').click()
        guest.locator('#draft').fill('Same handle, another device')
        guest.locator('#send').click()
        phone = host.locator('#messages li').filter(has_text='Same handle, another device').locator('small')
        expect(phone).to_have_text(trip, timeout=30000)
        assert phone.inner_text() != native_label
        if portable:
            portable_identity(host, guest, invite, code, native_label, phone.inner_text())
            assert all(code not in url for url in requests)
            print('PASS: phone imports the native trip, reloads, posts without taking ownership, and restores its original trip')
            return
        host.locator('#draft').fill('Hello from the desktop')
        host.locator('#send').click()
        expect(guest.locator('#messages')).to_contain_text('Hello from the desktop', timeout=20000)
        guest.locator('#messages li').filter(has_text='こんにちは from the phone').locator('.retract').click()
        expect(remote).to_have_count(0, timeout=20000)
        phone_label = phone.inner_text()
        desktop_filters(host, guest)
        phone_filters(host, guest)
        renamed = name + '-native-rename'
        rename_room(host, renamed)
        expect(host.locator('#room-name')).to_have_text('#' + renamed)
        host.locator('#manage-done').click()
        host.locator('#close-settings').click()
        expect(guest.locator('#room-name')).to_have_text('#' + renamed, timeout=60000)
        assert_not_room_owner(guest)
        expect(guest.locator('#messages')).to_contain_text('Before the phone joined')
        # Restart from the original direct link; the known revision, not the URL label, wins.
        guest.goto('about:blank')
        guest.goto(invite)
        guest.locator('#join').click()
        expect(guest.locator('#room-name')).to_have_text('#' + renamed, timeout=60000)
        check_lobby(engine, host, guest, invite, lobby_url, renamed, phone_label, private=private)
        assert not any(urlsplit(url).netloc == urlsplit(session['url']).netloc for url in requests)
        if private:
            assert all(key not in u.split('#')[0] for u in requests)
    print('PASS: mobile veranda,  solo posts after reload, offline histories merge once, withdrawal survives restart, live-only isolation, cross-peer chat')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--relay', default='https://aps1-1.relay.n0.iroh.link/')
    parser.add_argument('--site', help='Test an already-deployed invite site instead of the local bundle')
    parser.add_argument('--private', action='store_true', help='Use a new private veranda and test membership isolation')
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--room-preferences', action='store_true', help='Check private room preferences on a desktop and two phone tabs')
    mode.add_argument('--portable-trip', action='store_true', help='Verify cross-device trip import in a new private veranda')
    mode.add_argument('--presence', action='store_true', help='Check observed device counts on a desktop and phone')
    args = parser.parse_args()
    smoke(args.binary, args.relay, args.site,
          args.private or args.room_preferences or args.portable_trip or args.presence,
          portable=args.portable_trip, check_preferences=args.room_preferences, presence=args.presence)
