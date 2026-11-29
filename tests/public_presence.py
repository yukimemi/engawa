"""Opt-in: publish ephemeral presence from two fresh WebKit peers; never join a room or send chat.

python tests/public_presence.py https://yukimemi.github.io/engawa/
"""
import sys
from playwright.sync_api import expect, sync_playwright


def verify(site):
    with sync_playwright() as pw, pw.webkit.launch() as browser:
        pages = [browser.new_page(viewport={'width': 390, 'height': 844}, is_mobile=True, has_touch=True) for _ in range(2)]
        for page in pages:
            page.goto(site)
            page.locator('#language').select_option('ja')
            public = page.locator('#verandas > li[data-id=public]')
            expect(public).to_have_count(1)
            expect(public.locator('button')).to_have_count(1)
            public.locator('[data-action=open]').click()
            expect(page.locator('#directory')).to_be_visible(timeout=60000)
        try:
            for page in pages:
                expect(page.locator('#status')).to_have_text('公開の縁側に接続しました', timeout=120000)
                expect(page.locator('#rooms button').filter(has_text='雑談')).to_be_enabled()
        except Exception:
            for page in pages:
                print(page.locator('#status').inner_text(), page.locator('#error').inner_text(), flush=True)
            raise
    print('PASS: two fresh browsers joined the public veranda without any invitation; no room or chat was published')


if __name__ == '__main__':
    verify(sys.argv[1])
