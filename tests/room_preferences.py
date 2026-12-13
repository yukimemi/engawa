"""Run via browser_invite.py --room-preferences (real native host and WebKit)."""
from urllib.parse import parse_qs, urlsplit

from playwright.sync_api import expect

from browser_actions import assert_not_room_owner, copy_room_invite, rename_room


def check(host, guest, invite, official, room_id):
    visible = f'#rooms li[data-id="{room_id}"]'
    hidden = f'#hidden-rooms li[data-id="{room_id}"]'
    saved = 'Before the phone joined'
    mine, theirs = 'デスクの別名', '私用 <作業> & メモ'

    def finish(page):
        if page.locator('#room-prefs').is_visible():
            page.locator('#pref-done').click()
        if page.locator('#settings-dialog').is_visible():
            page.locator('#close-settings').click()

    def open_preferences(page):
        row = page.locator(visible).locator('.room-settings')
        if row.is_visible():
            row.click()
            return
        page.locator('#open-settings').click()
        page.locator('#current-room-prefs').click()

    def alias(page, text):
        open_preferences(page)
        page.locator('#pref-alias').fill(text)
        page.locator('#pref-save-alias').click()
        finish(page)

    def hidden_list(page):
        panel = page.locator('#hidden-room-list')
        if not panel.evaluate('(el) => el.open'):
            panel.locator('summary').click()
        return page.locator(hidden)

    def block(page):
        open_preferences(page)
        page.once('dialog', lambda d: d.accept())
        page.locator('#pref-block').click()
        expect(page.locator('#chat')).to_be_hidden(timeout=15000)
        finish(page)

    # Owner and non-owner choose different labels. Neither label edits signed metadata.
    alias(host, mine)
    expect(host.locator('#room-name')).to_have_text('#' + mine)
    expect(guest.locator('#room-name')).to_have_text('#' + official)
    alias(guest, theirs)
    expect(guest.locator('#room-name')).to_have_text('#' + theirs)
    assert_not_room_owner(guest)
    expect(host.locator('#room-name')).not_to_contain_text(theirs)
    assert parse_qs(urlsplit(copy_room_invite(host)).fragment)['name'] == [official]

    new_name = official + '-renamed'
    rename_room(host, new_name)
    host.locator('#manage-done').click()
    host.locator('#close-settings').click()
    open_preferences(guest)
    expect(guest.locator('#pref-official-name')).to_contain_text(new_name, timeout=60000)
    expect(guest.locator('#room-name')).to_contain_text(theirs)
    guest.locator('#pref-mute').click()
    finish(guest)
    guest.locator('#back-to-lobby').click()
    row = hidden_list(guest)
    expect(guest.locator(visible)).to_have_count(0)
    expect(row).to_contain_text(theirs)
    row.locator('button[data-room-id]').click()
    expect(guest.locator('#messages')).to_contain_text(saved)

    # Same browser profile, open in two independent sessions. Blocking in one
    # must evict the other, including a tab that joined from a direct invitation.
    other = guest.context.new_page()
    try:
        other.goto(invite)
        other.locator('#join').click()
        expect(other.locator('#messages')).to_contain_text(saved, timeout=60000)
        block(guest)
        expect(other.locator('#chat')).to_be_hidden(timeout=20000)
        other.goto('about:blank')
        other.goto(invite)
        expect(other.locator('#invite-blocked')).to_be_visible(timeout=15000)
        expect(other.locator('#join')).to_be_disabled()
        expect(other.locator('#messages li')).to_have_count(0)
        expect(host.locator('#messages')).to_contain_text(saved)
        other.locator('#restore-invite').click()
        expect(other.locator('#join')).to_be_enabled()
        expect(other.locator('#chat')).to_be_hidden()
        other.locator('#join').click()
        expect(other.locator('#room-name')).to_contain_text(theirs, timeout=60000)
        expect(other.locator('#messages')).to_contain_text(saved)
    finally:
        other.close()

    block(host)
    expect(host.locator(visible)).to_have_count(0)
    row = hidden_list(host)
    expect(row.locator('button[data-room-id]')).to_be_disabled()
    row.locator('.room-settings').click()
    host.locator('#pref-show').click()
    finish(host)
    expect(host.locator('#chat')).to_be_hidden()
    host.locator(visible).locator('button[data-room-id]').click()
    expect(host.locator('#room-name')).to_have_text('#' + mine)
    expect(host.locator('#messages')).to_contain_text(saved)
    alias(host, '')
    expect(host.locator('#room-name')).to_have_text('#' + new_name)
