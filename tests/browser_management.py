"""Managed-room capacity and live-session storage-failure resilience in real WebKit.

Build the browser site with python browser/build.py, then run this script.
"""
from contextlib import ExitStack
from functools import partial
from http.server import ThreadingHTTPServer
from pathlib import Path
import threading

from playwright.sync_api import expect, sync_playwright

from browser_actions import create_room, rename_room
from browser_picker import Quiet


ROOT = Path(__file__).resolve().parents[1]


def storage_capacity_scenario(browser, base):
    context = browser.new_context(viewport={'width': 390, 'height': 844},
                                  is_mobile=True, has_touch=True, locale='en-US')
    try:
        context.set_default_timeout(30_000)
        page = context.new_page()
        page.route(base, lambda route: route.fulfill(body='<!doctype html>', content_type='text/html'))
        page.route(base + 'storage.js', lambda route: route.fulfill(
            path=ROOT / 'browser/src/storage.js', content_type='text/javascript'))
        page.goto(base)
        page.evaluate("""async () => {
            const {saveManaged, getManaged} = await import('./storage.js');
            const assert = (cond, msg) => {
                if (!cond) throw new Error(msg);
            };
            const roomJson = (id, name, revision, closed, signature) => JSON.stringify({
                id,
                name,
                history: false,
                owner: {key: 'aa'.repeat(32), revision, closed, signature},
            });
            const scope = 'cap-scope';
            const seed = hex => hex.repeat(32);

            // Fill local capacity (2) with two open locally managed rooms.
            const l1 = await saveManaged(scope, 'l1', null, roomJson('l1', 'Local 1', 1, false, 'sig-l1-1'), seed('11'), 2);
            const l2 = await saveManaged(scope, 'l2', null, roomJson('l2', 'Local 2', 1, false, 'sig-l2-1'), seed('22'), 2);
            assert(l1 !== null && l2 !== null, 'initial local rooms should save');

            // Local creation is rejected at capacity.
            const l3Full = await saveManaged(scope, 'l3', null, roomJson('l3', 'Local 3', 1, false, 'sig-l3-1'), seed('33'), 2);
            assert(l3Full === null, 'new local room should be rejected when local capacity is full');

            // Updating an existing room succeeds even at full capacity and preserves its management key.
            const l1Renamed = await saveManaged(scope, 'l1', 'sig-l1-1', roomJson('l1', 'Local 1 renamed', 2, false, 'sig-l1-2'), null, 2);
            assert(l1Renamed !== null, 'renaming an existing room must bypass capacity');
            assert(JSON.parse(l1Renamed).seed === seed('11'), 'rename must preserve management key');

            // Closing an existing local room retains the signed tombstone and management key.
            const l1Closed = await saveManaged(scope, 'l1', 'sig-l1-2', roomJson('l1', 'Local 1 renamed', 3, true, 'sig-l1-3'), null, 2);
            assert(l1Closed !== null, 'closing an existing room must bypass capacity');
            const parsedClosed = JSON.parse(l1Closed);
            assert(parsedClosed.room.owner.closed === true, 'closed record must remain closed');
            assert(parsedClosed.seed === seed('11'), 'close must preserve management key');

            // Signed closure record remains durable for replay protection.
            const replayCheck = await saveManaged(scope, 'l1', null, roomJson('l1', 'Local 1 replay', 1, false, 'sig-l1-1'), null, 2);
            assert(replayCheck !== null && JSON.parse(replayCheck).room.owner.signature === 'sig-l1-3',
                'closed tombstone must remain retained for CAS replay protection');
            const storedL1 = await getManaged(scope, 'l1', 'stale-sig', false);
            assert(storedL1 !== null && JSON.parse(storedL1).room.owner.closed === true,
                'getManaged must still return the retained closure record');

            // Closing a local room frees local creation capacity without deleting the tombstone.
            const l3 = await saveManaged(scope, 'l3', null, roomJson('l3', 'Local 3', 1, false, 'sig-l3-1'), seed('33'), 2);
            assert(l3 !== null, 'closing a local room must free local creation capacity');

            // Two open local rooms (l2, l3) are now active, so another local creation is rejected.
            const l4Full = await saveManaged(scope, 'l4', null, roomJson('l4', 'Local 4', 1, false, 'sig-l4-1'), seed('44'), 2);
            assert(l4Full === null, 'two open local rooms must again reach local capacity');

            // Close l2 as well: scope now holds 2 closed local tombstones + 1 open local room (3 total).
            const l2Closed = await saveManaged(scope, 'l2', 'sig-l2-1', roomJson('l2', 'Local 2', 2, true, 'sig-l2-2'), null, 2);
            assert(l2Closed !== null, 'closing l2 should succeed');

            // Remote discovery (capacity 2) succeeds despite 3 local rows (including 2 tombstones).
            const r1 = await saveManaged(scope, 'r1', null, roomJson('r1', 'Remote 1', 1, false, 'sig-r1-1'), null, 2);
            assert(r1 !== null, 'local rows and tombstones must not consume remote discovery quota');

            // Two concurrent transactions compete for the last remote slot; exactly one may take it.
            const competing = await Promise.all(['r2', 'r3'].map(id =>
                saveManaged(scope, id, null, roomJson(id, id, 2, true, `sig-${id}-2`), null, 2)));
            assert(competing.filter(row => row !== null).length === 1,
                'concurrent remote registrations must serialize admission to the last slot');

            // Remote discovery remains bounded (closed remote rows still count toward remote quota).
            const r4 = await saveManaged(scope, 'r4', null, roomJson('r4', 'Remote 4', 1, false, 'sig-r4-1'), null, 2);
            assert(r4 === null, 'remote discovery must stop at remote capacity including closed remote rows');

            // Existing remote entry updates still work when remote capacity is full.
            const r1Updated = await saveManaged(scope, 'r1', 'sig-r1-1', roomJson('r1', 'Remote 1 renamed', 2, false, 'sig-r1-2'), null, 2);
            assert(r1Updated !== null && JSON.parse(r1Updated).seed === null,
                'updating an existing remote room must bypass remote capacity');

            // Remote rows (open or closed) do not consume local creation capacity (only l3 is open local).
            const l4 = await saveManaged(scope, 'l4', null, roomJson('l4', 'Local 4', 1, false, 'sig-l4-1'), seed('44'), 2);
            assert(l4 !== null, 'remote rows must not consume local creation capacity');

            // Capacity is isolated per scope.
            const otherScope = await saveManaged('other-scope', 'r1', null, roomJson('r1', 'Other', 1, false, 'sig-o1'), null, 1);
            assert(otherScope !== null, 'other scopes must have independent capacity');
        }""")
    finally:
        context.close()


def wait_fault(page, field, timeout_ms=30_000):
    deadline = timeout_ms // 100
    for _ in range(deadline):
        if page.evaluate('(key) => window.__faults[key] >= 1', field):
            return
        page.wait_for_timeout(100)
    count = page.evaluate('(key) => window.__faults[key]', field)
    raise AssertionError(f'Timed out waiting for fault {field} >= 1 (got {count})')


def live_session_resilience_scenario(browser, base):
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
        h('#new-veranda-name').fill('Resilience test')
        h('#new-veranda button').click()
        expect(h('#directory')).to_be_visible()
        create_room(host, 'Active live', history=False)
        h('#open-settings').click()
        h('#share-veranda').click()
        invite = h('#share-link').input_value()
        h('#close-settings').click()

        guest.goto(invite)
        g('#join').click()
        g('#rooms button').filter(has_text='Active live').click()
        expect(g('#connection-indicator')).to_have_text('Connected')

        h('#draft').fill('Baseline live message')
        h('#send').click()
        expect(g('#messages').get_by_text('Baseline live message', exact=True)).to_have_count(1)

        # Install fault-injection switches on the guest's IndexedDB prototype methods.
        guest.evaluate("""async () => {
            const db = await new Promise((resolve, reject) => {
                const req = indexedDB.open('engawa-guest-history', 5);
                req.onsuccess = () => resolve(req.result);
                req.onerror = () => reject(req.error);
            });
            const knownRooms = await new Promise((resolve, reject) => {
                const tx = db.transaction(['keys'], 'readonly');
                const req = tx.objectStore('keys').getAll(IDBKeyRange.bound(['managed'], ['managed', []]));
                req.onsuccess = () => resolve(req.result.map(row => JSON.parse(row).room));
                req.onerror = () => reject(req.error);
            });
            db.close();

            window.__faults = {
                knownIds: new Set(knownRooms.map(room => room.id)),
                activeId: knownRooms.find(room => room.name === 'Active live').id,
                failNoticeSave: false,
                failCurrentNoticeSave: false,
                failNoticeBlocked: false,
                failRefresh: false,
                noticeSaveHits: 0,
                currentNoticeSaveHits: 0,
                noticeBlockedHits: 0,
                refreshHits: 0,
            };

            const origGet = IDBObjectStore.prototype.get;
            IDBObjectStore.prototype.get = function(key) {
                const f = window.__faults;
                if (this.name === 'keys' && Array.isArray(key)) {
                    if (this.transaction.mode === 'readwrite' && key[0] === 'managed') {
                        const unrelated = f.failNoticeSave && !f.knownIds.has(key[2]);
                        const current = f.failCurrentNoticeSave && key[2] === f.activeId;
                        if (unrelated || current) {
                            f[unrelated ? 'noticeSaveHits' : 'currentNoticeSaveHits']++;
                            const req = origGet.apply(this, arguments);
                            this.transaction.abort();
                            return req;
                        }
                    }
                    if (f.failNoticeBlocked && this.transaction.mode === 'readonly'
                        && key[0] === 'room-pref' && !f.knownIds.has(key[2])) {
                        f.noticeBlockedHits++;
                        const req = origGet.apply(this, arguments);
                        this.transaction.abort();
                        return req;
                    }
                }
                return origGet.apply(this, arguments);
            };

            const origGetAll = IDBObjectStore.prototype.getAll;
            IDBObjectStore.prototype.getAll = function(query) {
                const f = window.__faults;
                if (f.failRefresh && this.name === 'keys' && this.transaction.mode === 'readonly'
                    && query instanceof IDBKeyRange && Array.isArray(query.lower)
                    && (query.lower[0] === 'managed' || query.lower[0] === 'managed-change')) {
                    f.refreshHits++;
                    const req = origGetAll.apply(this, arguments);
                    this.transaction.abort();
                    return req;
                }
                return origGetAll.apply(this, arguments);
            };
        }""")

        # 1. Inject a storage failure when saving metadata for an unrelated lobby notice.
        guest.evaluate('() => { window.__faults.failNoticeSave = true; }')
        h('#back-to-lobby').click()
        create_room(host, 'Unrelated notice room', history=False)
        wait_fault(guest, 'noticeSaveHits')
        guest.evaluate('() => { window.__faults.failNoticeSave = false; }')

        h('#back-to-lobby').click()
        h('#rooms button').filter(has_text='Active live').click()
        expect(h('#chat')).to_be_visible()
        h('#draft').fill('Survived notice storage failure')
        h('#send').click()
        expect(g('#messages').get_by_text('Survived notice storage failure', exact=True)).to_have_count(1)
        expect(g('#connection-indicator')).to_have_text('Connected')
        expect(g('#retry')).to_be_hidden()

        # 2. Inject a storage failure when checking blocked state for an unrelated lobby notice.
        guest.evaluate('() => { window.__faults.failNoticeBlocked = true; }')
        h('#back-to-lobby').click()
        create_room(host, 'Blocked check fail room', history=False)
        wait_fault(guest, 'noticeBlockedHits')
        guest.evaluate('() => { window.__faults.failNoticeBlocked = false; }')
        # The notice whose block check failed must not be added to the directory.
        expect(g('#rooms button').filter(has_text='Blocked check fail room')).to_have_count(0)

        h('#back-to-lobby').click()
        h('#rooms button').filter(has_text='Active live').click()
        expect(h('#chat')).to_be_visible()
        h('#draft').fill('Survived blocked check failure')
        h('#send').click()
        expect(g('#messages').get_by_text('Survived blocked check failure', exact=True)).to_have_count(1)
        expect(g('#connection-indicator')).to_have_text('Connected')
        expect(g('#retry')).to_be_hidden()

        # 3. Inject a storage failure during periodic/resumed managed-room metadata refresh.
        guest.evaluate('() => { window.__faults.failRefresh = true; }')
        # Wait past resumeSession's 1s debounce so the online event triggers guest.resume() -> Session::refresh.
        guest.wait_for_timeout(1_200)
        guest.evaluate("() => { window.dispatchEvent(new Event('online')); }")
        wait_fault(guest, 'refreshHits')
        guest.evaluate('() => { window.__faults.failRefresh = false; }')

        h('#draft').fill('Survived refresh storage failure')
        h('#send').click()
        expect(g('#messages').get_by_text('Survived refresh storage failure', exact=True)).to_have_count(1)
        expect(g('#connection-indicator')).to_have_text('Connected')
        expect(g('#retry')).to_be_hidden()

        # 4. Explicit user-initiated management actions must still surface storage errors.
        host.evaluate("""() => {
            window.__failHostManage = true;
            const origGet = IDBObjectStore.prototype.get;
            IDBObjectStore.prototype.get = function(key) {
                if (window.__failHostManage && this.name === 'keys'
                    && this.transaction.mode === 'readwrite'
                    && Array.isArray(key) && key[0] === 'managed') {
                    const req = origGet.apply(this, arguments);
                    this.transaction.abort();
                    return req;
                }
                return origGet.apply(this, arguments);
            };
        }""")
        rename_room(host, 'Should fail rename')
        expect(h('#manage-notice')).to_have_text('The storage transaction was interrupted')
        expect(h('#room-name')).to_have_text('#Active live')

        host.evaluate('() => { window.__failHostManage = false; }')
        h('#rename-name').fill('Renamed after recovery')
        h('#rename-room').click()
        expect(h('#manage-room-name')).to_have_text('#Renamed after recovery')
        h('#manage-done').click()
        h('#close-settings').click()
        expect(h('#room-name')).to_have_text('#Renamed after recovery')
        expect(g('#room-name')).to_have_text('#Renamed after recovery')

        # 5. A failed metadata update for the current room must reach session recovery.
        guest.evaluate('() => { window.__faults.failCurrentNoticeSave = true; }')
        rename_room(host, 'Current notice storage failure')
        expect(g('#retry')).to_be_visible()
        wait_fault(guest, 'currentNoticeSaveHits')


def run():
    site = ROOT / 'target/invite-site'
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
        storage_capacity_scenario(browser, base)
        live_session_resilience_scenario(browser, base)
    print('PASS: managed-room capacity policy and live-session storage-failure resilience')


if __name__ == '__main__':
    run()
