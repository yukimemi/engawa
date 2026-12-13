from playwright.sync_api import expect


def create_room(page, name, *, history):
    page.locator('#open-create').click()
    page.locator('#name').fill(name)
    page.locator('#history').select_option('on' if history else 'off')
    page.locator('#create button[type=submit]').click()
    expect(page.locator('#room-name')).to_have_text('#' + name)


def copy_room_invite(page, pattern=None):
    page.locator('#open-settings').click()
    page.locator('#share-room').click()
    field = page.locator('#room-link')
    if pattern is None:
        expect(field).not_to_have_value('', timeout=60000)
    else:
        expect(field).to_have_value(pattern, timeout=60000)
    link = field.input_value()
    page.locator('#close-settings').click()
    return link


def rename_room(page, name):
    page.locator('#open-settings').click()
    page.locator('#room-management').click()
    expect(page.locator('#room-manage')).to_be_visible()
    page.locator('#rename-name').fill(name)
    page.locator('#rename-room').click()


def assert_not_room_owner(page):
    page.locator('#open-settings').click()
    expect(page.locator('#settings-dialog')).to_be_visible()
    expect(page.locator('#room-management')).to_be_hidden()
    page.locator('#close-settings').click()


def open_sender_actions(message):
    actions = message.locator('.sender-actions')
    if actions.get_attribute('open') is None:
        actions.locator('summary').click()
    return actions
