"""Join from two fresh browsers and a native peer without a ticket or public posts.

Install Python aiohttp and Playwright WebKit, plus the browser/build.py toolchain.
The NIP-01 relay below forwards only live events; nothing is replayed on subscribe.
Real iroh relays carry the encrypted gossip. No test announcements go to public Nostr.
"""
import asyncio
from contextlib import AsyncExitStack
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import tempfile

from aiohttp import web, WSMsgType
from playwright.async_api import expect, async_playwright

from avatars import png

ROOT = Path(__file__).resolve().parents[1]


class Relay:
    def __init__(self):
        self.subs = {}
        self.peers = set()
        self.errors = []
        self.connections = 0
        self.first_presence = asyncio.Event()
        self.reject_next_connection = False
        self.rejected = None

    async def handle(self, request):
        ws = web.WebSocketResponse(max_msg_size=32768)
        await ws.prepare(request)
        self.connections += 1
        reject = self.reject_next_connection
        self.reject_next_connection = False
        try:
            async for msg in ws:
                if msg.type != WSMsgType.TEXT:
                    continue
                frame = json.loads(msg.data)
                if frame[0] == 'REQ':
                    self.subs[ws] = frame[1]
                    await ws.send_json(['EOSE', frame[1]])
                elif frame[0] == 'CLOSE':
                    self.subs.pop(ws, None)
                elif frame[0] == 'EVENT':
                    e = frame[1]
                    presence = json.loads(e['content'])
                    assert e['kind'] == 20978 and e['tags'] == [['t', 'engawa-public-rendezvous-test-v1']]
                    assert set(presence) == {'peer', 'relay', 'proof'}
                    assert re.fullmatch(r'[0-9a-f]{64}', presence['peer']) and re.fullmatch(r'[0-9a-f]{128}', presence['proof'])
                    self.peers.add(presence['peer'])
                    if reject:
                        self.rejected = ws
                        await ws.send_json(['OK', e['id'], False, 'rate-limited: fixture'])
                        continue
                    await ws.send_json(['OK', e['id'], True, ''])
                    self.first_presence.set()
                    for dest, sub in list(self.subs.items()):
                        if not dest.closed:
                            try:
                                await dest.send_json(['EVENT', sub, e])
                            except ConnectionResetError:
                                pass
        except Exception as exc:
            self.errors.append(repr(exc))
            raise
        finally:
            self.subs.pop(ws, None)
        return ws


async def run():
    async with AsyncExitStack() as stack:
        relay = Relay()
        srv = socket.socket(); stack.callback(srv.close)
        srv.bind(('127.0.0.1', 0)); srv.listen(); srv.setblocking(False)
        port = srv.getsockname()[1]; base = f'http://127.0.0.1:{port}/'; ws_url = f'ws://127.0.0.1:{port}/nostr'
        env = {**os.environ, 'ENGAWA_TEST_NOSTR_RELAY': ws_url, 'ENGAWA_NO_AUTOUPDATE': '1'}
        for key in ('ENGAWA_PEER', 'ENGAWA_INVITE_RELAY', 'ENGAWA_LANGUAGE'):
            env.pop(key, None)
        wasm_env = env.copy()
        if 'ENGAWA_WASM_TARGET' in env:
            wasm_env['CARGO_TARGET_DIR'] = env['ENGAWA_WASM_TARGET']
        builds = [[sys.executable, 'browser/build.py', '--test-relay', ws_url],
                  ['cargo', 'build', '--locked', '--features', 'rendezvous-test', '--bin', 'engawa', '--quiet']]
        await asyncio.gather(*(asyncio.to_thread(subprocess.run, cmd, cwd=ROOT, env=build_env, check=True)
                               for cmd, build_env in zip(builds, [wasm_env, env])))
        site = ROOT / 'target/test-rendezvous-site'
        app = web.Application(); app.router.add_get('/nostr', relay.handle)
        async def index(request):
            html = (site / 'index.html').read_text(encoding='utf-8')
            # The production page intentionally allows WSS only. Authorize this one loopback fixture.
            return web.Response(text=html.replace("connect-src 'self'", f"connect-src ws://127.0.0.1:{port} 'self'"),content_type='text/html')
        app.router.add_get('/', index); app.router.add_static('/', site)
        runner = web.AppRunner(app); await runner.setup(); stack.push_async_callback(runner.cleanup)
        await web.SockSite(runner,srv).start()
        pw = await stack.enter_async_context(async_playwright()); engine = await pw.webkit.launch()
        stack.push_async_callback(engine.close)
        async def phone(language):
            context = await engine.new_context(viewport={'width':390,'height':844},is_mobile=True,has_touch=True)
            page = await context.new_page()
            await page.goto(base)
            await page.locator('#language').select_option(language)
            row = page.locator('#verandas > li[data-id=public]'); await expect(row).to_have_count(1)
            await expect(row.locator('[data-action=forget], [data-action=rename]')).to_have_count(0)
            return page,row.locator('[data-action=open]')
        a, join_a = await phone('ja'); b, join_b = await phone('en'); assert relay.connections == 0
        await join_a.click(); await expect(a.locator('#directory')).to_be_visible(timeout=60000)
        name = 'isolated public discovery check'
        await a.locator('#open-create').click(); await a.locator('#name').fill(name)
        await a.locator('#history').select_option('on'); await a.locator('#create button[type=submit]').click()
        await a.locator('#draft').fill('Before finding a neighbor'); await a.locator('#send').click()
        await asyncio.wait_for(relay.first_presence.wait(), 60)
        # The second browser can receive announcements but cannot publish its own.
        relay.reject_next_connection = True
        await join_b.click(); await b.locator('#rooms button').filter(has_text=name).click(timeout=100000)
        await expect(b.locator('#messages')).to_contain_text('Before finding a neighbor',timeout=45000)
        # Force the receiving browser's optional profile write to fail, then
        # prove that the original room session can still exchange signed posts.
        await b.evaluate('''() => {
          const put = IDBObjectStore.prototype.put;
          IDBObjectStore.prototype.put = function (...args) {
            if (this.name === 'profiles') throw new DOMException('Avatar quota', 'QuotaExceededError');
            return put.apply(this, args);
          };
          addEventListener('restore-profile-writes', () => { IDBObjectStore.prototype.put = put; },
                           {once: true});
        }''')
        await a.locator('#open-settings').click()
        async def upload_avatar(color):
            await a.locator('#avatar-file').set_input_files(
                {'name': 'avatar.png', 'mimeType': 'image/png', 'buffer': png(64, 64, color)})
        await upload_avatar([220, 40, 40])
        await expect(b.locator('#status')).to_contain_text('Could not save a received avatar', timeout=30000)
        await expect(b.locator('#messages')).to_contain_text('Before finding a neighbor')
        await b.locator('#draft').fill('Found without any invitation'); await b.locator('#send').click()
        await expect(a.locator('#messages')).to_contain_text('Found without any invitation',timeout=30000)
        await b.evaluate("dispatchEvent(new Event('restore-profile-writes'))")
        await upload_avatar([40, 40, 220])
        await expect(b.locator('#messages li').filter(has_text='Before finding a neighbor')
                     .locator('.profile-avatar img')).to_be_visible(timeout=30000)
        assert relay.rejected is not None and relay.rejected in relay.subs
        assert not relay.rejected.closed, 'publication rejection disconnected discovery'
        assert len(relay.peers) >= 2, 'no independent presence announcements'

        # Open the same history in a fresh tab that cannot read stored profiles.
        # The valid avatar above guarantees that this tab needs a profile getAll.
        unreadable = await b.context.new_page()
        await unreadable.goto(base)
        await unreadable.evaluate('''() => {
          window.profileReadFailures = 0;
          const getAll = IDBObjectStore.prototype.getAll;
          IDBObjectStore.prototype.getAll = function (...args) {
            if (this.name === 'profiles') {
              window.profileReadFailures++;
              throw new DOMException('Avatar read failed', 'UnknownError');
            }
            return getAll.apply(this, args);
          };
        }''')
        await unreadable.locator('#verandas > li[data-id=public] [data-action=open]').click()
        await unreadable.locator('#rooms button').filter(has_text=name).click(timeout=100000)
        original = unreadable.locator('#messages li').filter(has_text='Before finding a neighbor')
        await expect(original).to_be_visible()
        assert await unreadable.evaluate('() => window.profileReadFailures > 0')
        await expect(original.locator('.profile-avatar img')).to_be_hidden()
        await unreadable.locator('#draft').fill('Chat survives avatar read failure')
        await unreadable.locator('#send').click()
        await expect(a.locator('#messages')).to_contain_text('Chat survives avatar read failure', timeout=30000)
        await expect(unreadable.locator('#draft')).to_have_value('')
        await unreadable.close()
        profile = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        config = profile/'config.toml'; config.write_text('language = "ja"\nauto_update = false\n',encoding='utf-8')
        target = Path(env.get('CARGO_TARGET_DIR', ROOT/'target'))
        binary = target/'debug'/('engawa.exe' if os.name=='nt' else 'engawa')
        proc = await asyncio.create_subprocess_exec(str(binary),'--config',str(config),'--data-dir',str(profile),'serve','--stdio',stdin=asyncio.subprocess.PIPE,stdout=asyncio.subprocess.PIPE,env=env)
        async def stop():
            proc.stdin.close()
            try: await asyncio.wait_for(proc.wait(),8)
            except asyncio.TimeoutError: proc.kill(); await proc.wait()
        stack.push_async_callback(stop)
        local=json.loads(await asyncio.wait_for(proc.stdout.readline(),10)); host=await engine.new_page()
        await host.goto(local['url']+'/#token='+local['token'])
        await expect(host.locator('#directory')).to_be_visible(timeout=30000)
        await expect(host.locator('html')).to_have_attribute('lang', 'ja')
        await host.locator('#rooms button[data-room-id]').filter(has_text=name).click(timeout=100000)
        await expect(host.locator('#room-name')).to_have_text('#' + name)
        await expect(host.locator('#messages')).to_contain_text('Found without any invitation',timeout=60000)
        assert not relay.errors and len(relay.peers)>=3,(relay.errors,len(relay.peers))
    print('PASS: no networking on first visit; permanent public entry; first arrival, two browsers and a desktop find one another without invitations')


if __name__ == '__main__':
    asyncio.run(run())
