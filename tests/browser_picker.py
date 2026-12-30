"""Exercise the picker and a real relay with two isolated phone browsers, no native node.

python tests/browser_picker.py [--site https://your-host/engawa/]
"""
import argparse
from contextlib import ExitStack
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import re
import threading
from datetime import datetime, timedelta, timezone
from urllib.parse import urlsplit, parse_qs

from playwright.sync_api import expect, sync_playwright


class Quiet(SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


def host_warning(page, click, *, accept=False):
    with page.expect_event('dialog') as warning:
        page.once('dialog', lambda d: d.accept() if accept else d.dismiss())
        click()
    assert warning.value.type == 'confirm' and 'ホスト' in warning.value.message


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
            context = browser.new_context(viewport={'width': 390, 'height': 844}, is_mobile=True,
                                          has_touch=True, locale='ja-JP')
            stack.callback(context.close)
            context.set_default_timeout(60000)
            return context.new_page()

        def row(page, name):
            return page.locator('#verandas li').filter(has_text=name)

        def select(page, name):
            row(page, name).locator('[data-action=open]').click()
            expect(page.locator('#directory')).to_be_visible(timeout=60000)

        def create_room(page, name, history):
            page.locator('#open-create').click()
            page.locator('#name').fill(name)
            page.locator('#history').select_option('on' if history else 'off')
            page.locator('#create button[type=submit]').click()
            expect(page.locator('#room-name')).to_contain_text(name)
            expect(page.locator('#chat')).to_be_visible()

        def enter(page, name):
            page.locator('#rooms button').filter(has_text=name).click()
            expect(page.locator('#room-name')).to_contain_text(name)
            expect(page.locator('#chat')).to_be_visible()

        def post(page, text):
            page.locator('#draft').fill(text)
            page.locator('#send').click()

        def open_picker(page):
            if page.locator('#chat').is_visible() and not page.locator('#settings-dialog').is_visible():
                page.locator('#open-settings').click()
            page.locator('#show-picker').click()
            expect(page.locator('#picker-dialog')).to_be_visible()

        def permanent_public(page):
            built_in = page.locator('#verandas > li[data-id=public]')
            expect(built_in).to_have_count(1)
            expect(page.locator('#verandas > li').first).to_have_attribute('data-id', 'public')
            expect(built_in).to_contain_text('みんなの縁側')
            expect(built_in.locator('[data-action=open]')).to_be_enabled()
            expect(built_in.locator('[data-action=forget], [data-action=rename]')).to_have_count(0)

        home, friend = phone(), phone()
        home.goto(base)
        expect(home.locator('#picker')).to_be_visible()
        expect(home.locator('#language')).to_have_value('en')
        expect(home.locator('html')).to_have_attribute('lang', 'en')
        expect(home.get_by_role('heading', name='Choose a veranda')).to_be_visible()
        expect(home.get_by_role('button', name='Join みんなの縁側')).to_be_visible()
        home.get_by_label('Language', exact=True).select_option('ja')
        expect(home.get_by_role('heading', name='縁側を選ぶ')).to_be_visible()
        permanent_public(home)
        settings = home.locator('#device-history')
        settings.locator('summary').click()
        days, posts = home.locator('#archive-days'), home.locator('#archive-posts')
        expect(days).to_have_value('30'); expect(posts).to_have_value('1000')
        days.fill('366'); posts.fill('199')
        home.locator('#save-archive').click()
        assert not days.evaluate('(el) => el.validity.valid') and not posts.evaluate('(el) => el.validity.valid')
        days.fill('60'); posts.fill('2000'); home.locator('#save-archive').click()
        expect(home.locator('#archive-status')).to_contain_text('保存しました')
        home.reload()
        expect(home.locator('#language')).to_have_value('ja')
        expect(home.get_by_label('言語', exact=True)).to_be_visible()
        settings.locator('summary').click()
        expect(days).to_have_value('60'); expect(posts).to_have_value('2000')
        settings.locator('summary').click()
        home.locator('#new-veranda-name').fill('海の縁側')
        create = home.locator('#new-veranda button[type=submit]')
        create.click()
        expect(home.locator('#veranda-name')).to_contain_text('海の縁側', timeout=60000)
        expect(home.locator('#directory')).to_be_visible(timeout=60000)
        expect(home.locator('#rooms li')).to_have_count(0)
        expect(home.locator('#no-rooms')).to_be_visible()
        open_picker(home)
        home.locator('#new-veranda-name').fill('庭の縁側')
        host_warning(home, create.click, accept=True)
        expect(home.locator('#veranda-name')).to_contain_text('庭の縁側', timeout=60000)
        expect(home.locator('#directory')).to_be_visible(timeout=60000)
        expect(home.locator('#rooms li')).to_have_count(0)
        expect(home.locator('#no-rooms')).to_be_visible()
        assert not urlsplit(home.url).fragment
        home.locator('#share-veranda').click()
        invite = home.locator('#share-link').input_value()
        fields = parse_qs(urlsplit(invite).fragment)
        assert set(fields) == {'v', 'kind', 'peer', 'relay', 'veranda', 'key'} and fields['v'] == ['2']

        create_room(home, '作業場', False)
        home.locator('#open-settings').click()
        expect(home.locator('#room-management')).to_be_visible()
        home.locator('#share-room').click()
        live_direct = home.locator('#room-link').input_value()
        live_id = parse_qs(urlsplit(live_direct).fragment)['room'][0]
        home.locator('#close-settings').click()
        draft, incoming = 'まだ送らない下書き', 'スマホから庭へ'
        home.locator('#draft').fill(draft)
        open_picker(home)
        current = home.locator('#verandas li[aria-current=true]')
        expect(current).to_contain_text('庭の縁側')
        expect(current).to_contain_text('この端末がホスト')
        friend.goto(invite)
        expect(friend.locator('#visibility')).to_contain_text('entire veranda')
        friend.locator('#language').select_option('ja')
        expect(friend.locator('#connection')).to_be_visible()
        expect(friend.locator('#invite-target')).to_contain_text('庭の縁側')
        expect(friend.locator('#visibility')).to_contain_text('招待制')
        expect(friend.locator('#directory')).to_be_hidden()
        expect(friend.locator('#chat')).to_be_hidden()
        friend.locator('#join').click()
        expect(friend.locator('#directory')).to_be_visible(timeout=60000)
        open_picker(friend)
        unsaved = friend.locator('#verandas li[aria-current=true]')
        expect(unsaved).to_contain_text('庭の縁側')
        expect(unsaved).to_contain_text('未保存')
        friend.go_back()
        expect(friend.locator('#picker-dialog')).to_be_hidden()
        expect(friend.locator('#directory')).to_be_visible()
        assert friend.url == invite
        friend.locator('#save-veranda').click()
        expect(friend.locator('#save-veranda')).to_be_disabled()
        enter(friend, '作業場')
        friend.locator('#open-settings').click()
        expect(friend.locator('#room-management')).to_be_hidden()
        friend.locator('#close-settings').click()
        # A live-only post made before the room peers meet is not replayed.
        expect(friend.locator('#status')).to_contain_text('部屋に接続しました', timeout=60000)
        # This signed handle is also the Japanese anonymous fallback. It is user data.
        friend.locator('#posting-identity').click()
        friend.locator('#handle').fill('名無しさん')
        friend.locator('#save-identity').click()
        friend.locator('#close-settings').click()
        post(friend, incoming)
        home.bring_to_front()
        expect(home.locator('#messages')).to_contain_text(incoming, timeout=30000)
        expect(home.locator('#picker-dialog')).to_be_visible()

        def still_hosting():
            expect(home.locator('#picker-dialog')).to_be_hidden()
            expect(home.locator('#chat')).to_be_visible()
            expect(home.locator('#room-name')).to_contain_text('作業場')
            expect(home.locator('#messages').get_by_text(incoming, exact=True)).to_be_visible()
            expect(home.locator('#draft')).to_have_value(draft)
            assert home.locator('#share-link').input_value() == invite

        home.locator('#language').select_option('en')
        expect(current).to_contain_text('Hosting on this device')
        home.keyboard.press('Escape')
        still_hosting()
        expect(home.locator('#send')).to_have_text('Send')
        expect(home.locator('#status')).to_have_text(re.compile(r'^[A-Za-z]'), timeout=30000)
        received = home.locator('#messages li').filter(has_text=incoming)
        expect(received.locator('small')).to_have_text('名無しさん')
        home.locator('#open-settings').click()
        home.locator('#language').select_option('ja')
        home.locator('#close-settings').click()
        still_hosting()
        expect(home.locator('#send')).to_have_text('送信')
        open_picker(home)
        current.locator('[data-action=open]').click()
        still_hosting()
        open_picker(home)
        home.locator('#new-veranda-name').fill('庭' * 33)  # 99 UTF-8 bytes
        create.click()
        expect(home.locator('#picker-error')).to_be_visible()
        home.locator('#close-picker').click()
        still_hosting()
        open_picker(home)
        host_warning(home, row(home, '海の縁側').locator('[data-action=open]').click)
        if home.locator('#picker-dialog').is_visible():
            home.locator('#close-picker').click()
        still_hosting()
        home.locator('#open-settings').click()
        expect(home.locator('#leave')).to_be_hidden()
        home.locator('#session-menu > summary').click()
        host_warning(home, home.locator('#leave').click)
        home.locator('#close-settings').click()
        still_hosting()
        open_picker(home)
        home.once('dialog', lambda d: d.accept('うちの庭'))
        current.locator('[data-action=rename]').click()
        expect(current).to_contain_text('うちの庭')
        home.locator('#close-picker').click()
        expect(home.locator('#veranda-name')).to_contain_text('うちの庭')
        still_hosting()

        back = home.locator('#back-to-lobby')
        expect(back).to_have_text('退室して部屋一覧へ')
        home.locator('#open-settings').click()
        expect(home.locator('#live-exit-note')).to_be_visible()
        expect(home.locator('#live-exit-note')).to_contain_text('不在中は受信せず')
        home.locator('#close-settings').click()
        back.click()
        expect(home.locator('#directory')).to_be_visible()
        post(friend, '不在中の発言')
        expect(friend.locator('#messages')).to_contain_text('不在中の発言')
        enter(home, '作業場')
        expect(home.locator('#messages')).to_contain_text(incoming)
        expect(home.locator('#messages')).not_to_contain_text('不在中の発言')
        # A direct invite promotes to the same veranda session, without rejoining the room in the background.
        probe = phone()
        try:
            probe.goto(live_direct)
            probe.locator('#join').click()
            post(probe, '直接招待での発言')
            expect(probe.locator('#messages')).to_contain_text('直接招待での発言')
            # An absent history DB or an initialized DB with no entries for this room
            # are both valid. Do not create an empty database just to inspect it.
            assert probe.evaluate('''room => new Promise((resolve, reject) => {
                const open = indexedDB.open('engawa-guest-history');
                open.onupgradeneeded = () => { open.transaction.abort(); resolve(true); };
                open.onblocked = () => reject(new Error('History inspection blocked'));
                open.onerror = () => reject(open.error);
                open.onsuccess = () => {
                    const db = open.result;
                    if (!['records', 'floors', 'keys'].every(s => db.objectStoreNames.contains(s))) {
                        db.close(); reject(new Error('Unexpected history schema')); return;
                    }
                    const tx = db.transaction(['records', 'floors', 'keys']);
                    const posts = tx.objectStore('records').count(IDBKeyRange.bound([room], [room, []]));
                    const floor = tx.objectStore('floors').count(room);
                    const key = tx.objectStore('keys').count(room);
                    tx.oncomplete = () => { db.close(); resolve(!posts.result && !floor.result && !key.result); };
                    tx.onabort = () => { db.close(); reject(tx.error); };
                };
            })''', live_id)
            probe.locator('#back-to-lobby').click()
            expect(probe.locator('#directory')).to_be_visible()
            enter(probe, '作業場')
            direct_row = probe.locator('#messages li').filter(has_text='直接招待での発言')
            expect(direct_row.locator('.retract')).to_be_visible()
            probe.locator('#open-settings').click()
            probe.locator('#session-menu > summary').click()
            probe.locator('#leave').click()
            probe.goto(live_direct)
            probe.locator('#join').click()
            expect(probe.locator('#chat')).to_be_visible()
            expect(probe.locator('#messages li')).to_have_count(0)
        finally:
            probe.close()
        back.click()
        create_room(home, '居間', True)
        expect(home.locator('#room-policy')).to_contain_text('60日・最大2000件')
        archive = '三十一日前にこの端末だけで受信した発言'
        current_time = datetime.now(timezone.utc)
        home.clock.set_system_time(current_time - timedelta(days=31))
        post(home, archive)
        expect(home.get_by_text(archive, exact=True)).to_be_visible()
        home.clock.set_system_time(datetime.now(timezone.utc))
        home.locator('#posting-identity').click()
        home.locator('#handle').fill('すずめ')
        home.locator('#trip').check()
        home.locator('#save-identity').click()
        home.locator('#close-settings').click()
        retained = 'この庭だけに残る話'
        post(home, retained)
        expect(home.locator('#messages')).to_contain_text(retained)
        trip = re.compile(r'^すずめ ◆[a-z2-7]{16}$')
        author = home.locator('#messages li').filter(has_text=retained).locator('small')
        expect(author).to_have_text(trip)
        garden_mark = author.inner_text()
        # Friend is still looking at the live room. Require a durable copy of the
        # retained post before opening the retained room on that phone.
        expect(friend.locator('#room-name')).to_contain_text('作業場')
        home.locator('#open-settings').click()
        home.locator('#share-room').click()
        retained_id = parse_qs(urlsplit(home.locator('#room-link').input_value()).fragment)['room'][0]
        home.locator('#close-settings').click()
        friend.wait_for_function('''room => new Promise((resolve, reject) => {
            const open = indexedDB.open('engawa-guest-history');
            open.onupgradeneeded = () => { open.transaction.abort(); resolve(false); };
            open.onerror = () => reject(open.error);
            open.onsuccess = () => {
                const db = open.result;
                const tx = db.transaction('records');
                const records = tx.objectStore('records').count(IDBKeyRange.bound([room], [room, []]));
                tx.oncomplete = () => { db.close(); resolve(records.result > 0); };
                tx.onabort = () => { db.close(); reject(tx.error); };
            };
        })''', arg=retained_id, timeout=60000)
        expect(friend.locator('#room-name')).to_contain_text('作業場')
        expect(back).to_have_text('← 部屋一覧')
        expect(home.locator('#live-exit-note')).to_be_hidden()
        back.click()
        expect(home.locator('#directory')).to_be_visible()
        enter(home, '居間')
        expect(home.locator('#messages')).to_contain_text(retained)
        back.click()
        home.locator('#open-create').click()
        empty_room = '発言のない部屋'
        home.locator('#name').fill(empty_room)
        home.locator('#history').select_option('off')
        home.locator('#create button').click()
        home.locator('#open-settings').click()
        expect(home.locator('#room-management')).to_be_visible()
        home.locator('#share-room').click()
        original_direct = home.locator('#room-link').input_value()
        initial_room = parse_qs(urlsplit(original_direct).fragment)
        assert initial_room['v'] == ['4'] and initial_room['history'] == ['0']

        friend.goto('about:blank')
        open_picker(home)
        host_warning(home, row(home, '海の縁側').locator('[data-action=open]').click, accept=True)
        expect(home.locator('#directory')).to_be_visible(timeout=60000)
        expect(home.locator('#rooms li')).to_have_count(0)
        expect(home.locator('#rooms button').filter(has_text=empty_room)).to_have_count(0)
        create_room(home, '居間', True)
        expect(home.locator('#messages')).not_to_contain_text(archive)
        expect(home.locator('#messages li')).to_have_count(0)
        post(home, '別の縁側での署名')
        sea_author = home.locator('#messages li').filter(has_text='別の縁側での署名').locator('small')
        expect(sea_author).to_have_text(trip)
        assert sea_author.inner_text() != garden_mark
        home.goto('about:blank'); home.goto(base)
        select(home, 'うちの庭')
        home.locator('#share-veranda').click()
        assert parse_qs(urlsplit(home.locator('#share-link').input_value()).fragment) == fields
        enter(home, '作業場')
        expect(home.locator('#messages li')).to_have_count(0)
        home.locator('#back-to-lobby').click()
        enter(home, empty_room)
        home.locator('#open-settings').click()
        expect(home.locator('#room-management')).to_be_visible()
        expect(home.locator('#empty')).to_be_visible()
        home.locator('#language').select_option('en')
        home.locator('#room-management').click()
        expect(home.get_by_role('dialog', name='Room owner controls')).to_be_visible()
        home.get_by_label('New room name (up to 96 bytes)').fill('再開した部屋')
        expect(home.locator('#room-name')).to_have_text('#' + empty_room)
        home.locator('#rename-room').click()
        expect(home.locator('#room-name')).to_have_text('#再開した部屋')
        home.locator('#manage-done').click()
        home.locator('#language').select_option('ja')
        home.locator('#share-room').click()
        revised_room = parse_qs(urlsplit(home.locator('#room-link').input_value()).fragment)
        assert revised_room['room'] == initial_room['room'] and revised_room['owner'] != initial_room['owner']
        # Same site's room key, fresh guest endpoint, no veranda host seed.
        second_tab = home.context.new_page()
        try:
            second_tab.goto(original_direct)
            second_tab.locator('#join').click()
            expect(second_tab.locator('#room-name')).to_have_text('#再開した部屋', timeout=60000)
            second_tab.locator('#open-settings').click()
            expect(second_tab.locator('#host-note')).to_be_hidden()
            expect(second_tab.locator('#room-management')).to_be_visible()
            second_tab.locator('#room-management').click()
            second_tab.once('dialog', lambda d: d.accept())
            second_tab.locator('#close-room').click()
            expect(second_tab.locator('#chat')).to_be_hidden()
            expect(home.locator('#directory')).to_be_visible(timeout=60000)
            expect(home.locator(f'#rooms [data-id="{initial_room["room"][0]}"]')).to_have_count(0)
            second_tab.reload()
            second_tab.locator('#join').click()
            expect(second_tab.locator('#error')).to_contain_text('閉じられて', timeout=60000)
        finally:
            second_tab.close()
        enter(home, '居間')
        archived_row = home.locator('#messages li').filter(has_text=archive)
        expect(archived_row).to_be_visible()
        expect(archived_row.locator('.mine')).to_be_visible()
        expect(archived_row.locator('.retract')).to_be_hidden()
        friend.goto(base)
        select(friend, '庭の縁側')
        enter(friend, '居間')
        post(home, '同じ招待先で再開')
        expect(friend.locator('#messages')).to_contain_text('同じ招待先で再開', timeout=30000)
        expect(friend.locator('#room-policy')).to_contain_text('30日・最大1000件')
        expect(friend.locator('#messages')).not_to_contain_text(archive)
        verified = friend.locator('#messages li').filter(has_text='同じ招待先で再開').locator('small')
        expect(verified).to_have_text(garden_mark)
        open_picker(home)
        settings.locator('summary').click()
        expect(days).to_have_value('60')
        days.fill('7'); posts.fill('200'); home.locator('#save-archive').click()
        expect(home.locator('#archive-status')).to_contain_text('保存しました')
        home.locator('#close-picker').click()
        expect(archived_row).to_have_count(0)
        expect(home.locator('#room-policy')).to_contain_text('7日・最大200件')
        home.locator('#posting-identity').click()
        home.locator('#handle').fill('')
        expect(home.locator('#trip')).to_be_disabled()
        home.locator('#save-identity').click()
        home.locator('#close-settings').click()
        post(home, '名乗らずに投稿')
        anon = friend.locator('#messages li').filter(has_text='名乗らずに投稿').locator('small')
        expect(anon).to_have_text('名無しさん', timeout=30000)
        friend.locator('#open-settings').click()
        friend.locator('#language').select_option('en')
        expect(anon).to_have_text('Anonymous')
        expect(verified).to_have_text(garden_mark)
        friend.locator('#language').select_option('ja')
        expect(anon).to_have_text('名無しさん')
        expect(verified).to_have_text(garden_mark)
        friend.locator('#close-settings').click()
        friend.bring_to_front()
        open_picker(friend)
        friend.once('dialog', lambda d: d.accept())
        row(friend, '庭の縁側').locator('[data-action=forget]').click()
        expect(unsaved).to_contain_text('未保存')
        friend.locator('#close-picker').click()
        expect(friend.locator('#picker-dialog')).to_be_hidden()
        expect(friend.locator('#room-name')).to_have_text('#居間')
        post(friend, '忘れても退室しない')
        expect(home.locator('#messages')).to_contain_text('忘れても退室しない', timeout=30000)
        friend.locator('#open-settings').click()
        friend.locator('#session-menu > summary').click()
        friend.locator('#leave').click()
        expect(friend.locator('#no-verandas')).to_be_visible()
        permanent_public(friend)
        friend.goto('about:blank'); friend.goto(base)
        expect(friend.locator('#no-verandas')).to_be_visible()
        permanent_public(friend)
        friend.goto(invite)
        friend.locator('#join').click()
        expect(friend.locator('#directory')).to_be_visible(timeout=60000)
        home.locator('#open-settings').click()
        home.locator('#session-menu > summary').click()
        host_warning(home, home.locator('#leave').click, accept=True)
        expect(home.locator('#picker')).to_be_visible()
        expect(home.locator('#chat')).to_be_hidden()
    print('PASS: two phones, live picker, room policies, host warnings, isolation, rename, stable rehost, forget and rejoin')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--site')
    run(parser.parse_args().site)
