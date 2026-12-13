import {publicVeranda, listVerandas, getVeranda, saveJoined, saveOwned, renameVeranda, forgetVeranda} from './verandas.js';

import {language, languageKey, savedLanguage, saveLanguage, initializeLabels, renderLanguage, msg, parts, label, UiError, diagnostic} from './language.js';

const nativeMode = document.querySelector('meta[name="engawa-native"]');
initializeLabels();
if (nativeMode) {
  renderLanguage(nativeMode.content);
  document.documentElement.classList.add('native');
}
const $ = id => document.getElementById(id);
const utf8 = new TextEncoder();
const invalid = msg('invalidInvite');
const storageError = msg('storageError');
const lockError = msg('lockError');
let runtime, wasm, invite, session, retryMode, revision = 0;
let closing = Promise.resolve();
let closeFailed = false;
const dialog = $('picker-dialog');
const prefs = $('room-prefs');
let prefId, aliasEdited = false, inviteRead = 0;
const publicRow = $('verandas').querySelector('[data-id="public"]');
const publicButton = publicRow.querySelector('[data-action="open"]');
$('public-title').textContent = publicVeranda.label;
const pageKey = crypto.getRandomValues(new Uint32Array(2)).join('-');
let routeRequest = 0;
let pickerRevision = 0, pickerBusy = false;
const identityKey = 'engawa.posting-identity.v1';
let postingHandle = '', postingTrip = false;
const wide = matchMedia('(min-width: 48rem)');
const settings = $('settings-dialog');
const createDialog = $('create-dialog');
const manage = $('room-manage');

const maxRetryDelay = 30_000, watchdogWindow = 55_000;

// History model. The base entry is the current view (lobby, picker or invitation review).
// Every transient screen above it owns exactly one in-document entry, in the order of
// levels(): room (Pages only), then one sheet (settings or picker), then child dialogs.
// Native room selection belongs to the shared node, not to this tab's history.
// The UI is the source of truth; history follows it. Entries carry only a document key,
// view revision, position and kind. Their URL is always cleanBase(), never an invitation or key.
const trail = [];
let navSkip = 0, navLock = false, leaving = false, roomExit = null;
const navWaiters = [];
let cursor = 0, baseIndex = 0, pendingRoute = null;

function stamp(pos, kind) { return {engawa: pageKey, view: revision, pos, kind, index: baseIndex + pos}; }
function ours(state) { return state?.engawa === pageKey && state.view === revision; }

function levels() {
  const s = session, room = s?.currentRoom;
  if (roomExit && !(roomExit.session === s && room?.id === roomExit.id)) roomExit = null;
  const out = [];
  if (!nativeMode && (s?.guest || s?.recovering) && room && !roomExit) out.push('room');
  if (settings.open) out.push('settings');
  if (dialog.open) out.push('picker');
  if (prefs.open) out.push('prefs');
  if (manage.open) out.push('manage');
  if (createDialog.open) out.push('create');
  return out;
}

// Silently traverse back to history position `to`; the resulting popstate is not user navigation.
function unwind(to, from = trail.length) {
  const n = from - to;
  if (trail.length > to) trail.length = to;
  if (n <= 0) return Promise.resolve();
  return new Promise(resolve => { ++navSkip; navWaiters.push(resolve); history.go(-n); });
}

function syncNav() {
  if (navSkip || navLock || leaving || pendingRoute) return;
  const want = levels();
  let c = 0;
  while (c < trail.length && c < want.length && trail[c] === want[c]) c++;
  if (c === trail.length && c === want.length) return;
  if (c < trail.length) {
    if (trail.length === want.length && c === trail.length - 1) {
      trail[c] = want[c];
      history.replaceState(stamp(trail.length, want[c]), '', cleanBase());
      return;
    }
    navLock = true;
    unwind(c).then(() => { navLock = false; syncNav(); });
    return;
  }
  for (let i = c; i < want.length; i++) {
    trail.push(want[i]);
    history.pushState(stamp(trail.length, want[i]), '', cleanBase());
    cursor = baseIndex + trail.length;
  }
}

function restoreEntry() {
  const target = baseIndex + trail.length;
  if (cursor === target) return;
  navLock = true;
  ++navSkip;
  navWaiters.push(() => { navLock = false; syncNav(); });
  history.go(target - cursor);
}

function closeSheets() {
  if (createDialog.open) createDialog.close();
  if (manage.open) closeManage(false);
  if (prefs.open) prefs.close();
  closeSettings(false);
  if (dialog.open) hidePicker();
}

function leaveRoom() {
  const id = session?.currentRoom?.id;
  if (session?.recovering && id) {
    const s = session;
    // Leaving during recovery cancels the room restoration, including any pending enter.
    s.mode = 'lobby';
    s.currentRoom = null;
    s.room = null;
    s.restoreRoom = null;
    $('draft').value = '';
    resetRichRoom();
    renderMessages([]);
    resetPortableTrip();
    resetModeration();
    s.moderation = null;
    roomExit = {session: s, id};
    retrySession(s, true);
    return Promise.resolve(true);
  }
  return mutate(s => s.guest.leave_room(), s => { s.mode = 'lobby'; roomExit = {session: s, id}; },
    {needsConnection: false, changesRoomInvite: true});
}

async function leaveByHistory() {
  const s = session;
  if (!s?.currentRoom) { syncNav(); return; }
  leaving = true;
  const left = await leaveRoom();
  if (!leaving) return; // The view was replaced meanwhile.
  leaving = false;
  if (!left && session === s && s.currentRoom && !roomExit) {
    // Refused or failed: step forward onto the room entry we just left.
    trail.push('room');
    ++navSkip; navWaiters.push(syncNav);
    history.go(1);
  } else syncNav();
}

function navigateBack(pos) {
  const removed = trail.splice(pos);
  for (const kind of removed.reverse()) {
    if (kind === 'create') createDialog.close();
    else if (kind === 'manage') closeManage();
    else if (kind === 'prefs') prefs.close();
    else if (kind === 'settings') closeSettings();
    else if (kind === 'picker') hidePicker();
  }
  if (removed.includes('room')) leaveByHistory();
}

function navigateForward(pos, kind) {
  if (!leaving && pos === trail.length + 1) {
    if (kind === 'picker' && !dialog.open && !settings.open && !prefs.open && !manage.open && !createDialog.open) {
      trail.push('picker'); openPicker(); return;
    }
    if (kind === 'settings' && !settings.open && !dialog.open && !prefs.open) {
      const inRoom = nativeMode ? trail.length === 0 && session?.currentRoom
        : trail.length === 1 && trail[0] === 'room';
      if (inRoom) {
        trail.push('settings'); openSettings($('open-settings')); return;
      }
    }
  }
  // Anything else cannot be restored (a room, a child dialog, a stale view): step back again.
  navLock = true;
  unwind(trail.length, pos).then(() => { navLock = false; syncNav(); });
}

for (const el of [settings, dialog, prefs, manage, createDialog]) el.addEventListener('close', syncNav);
const messages = $('messages');
const draft = $('draft');
const imageFile = $('image-file'), removeImageMetadata = $('remove-image-metadata');
let rich = {}, imageReader = null, imageSelection = 0, roomEpoch = 0;
let visibleMessages = new Map(), visibleSenders = new Map();
const imageTypes = new Set(['image/png', 'image/jpeg', 'image/gif', 'image/webp']);
const maxImageBytes = 10 * 1024 * 1024, maxThumbnailBytes = 16 * 1024;
const suggestions = $('mention-suggestions');
let mentionState = null, dismissedMention = null, composing = false;
function mentionToken() {
  if (!session?.guest || session.recovering || !session.currentRoom || composing || document.activeElement !== draft || draft.selectionStart !== draft.selectionEnd) return null;
  const end = draft.selectionStart, match = draft.value.slice(0, end).match(/(?:^|[\s([{（「『、。])@([^\s@]*)$/u);
  if (!match) return null;
  return {start: end - match[1].length - 1, end, query: match[1].toLowerCase(), stamp: `${end}:${draft.value}`};
}
function closeMentions(dismiss = false) {
  if (dismiss) dismissedMention = mentionToken()?.stamp ?? null;
  if (mentionState && following) {
    suggestions.hidden = true;
    messages.scrollTop = messages.scrollHeight;
  }
  mentionState = null;
  suggestions.hidden = true; suggestions.replaceChildren();
  draft.setAttribute('aria-expanded', 'false'); draft.removeAttribute('aria-activedescendant');
}
function highlightMention(index) {
  if (!mentionState) return;
  const items = suggestions.children;
  mentionState.index = index;
  for (let i = 0; i < items.length; i++) items[i].setAttribute('aria-selected', String(i === index));
  const item = items[index];
  draft.setAttribute('aria-activedescendant', item.id);
  const top = item.getBoundingClientRect(), box = suggestions.getBoundingClientRect();
  if (top.top < box.top) suggestions.scrollTop -= box.top - top.top;
  else if (top.bottom > box.bottom) suggestions.scrollTop += top.bottom - box.bottom;
}
function chooseMention(key) {
  const token = mentionToken(), state = mentionState, item = state?.items.find(item => item.key === key);
  if (!token || token.stamp !== state?.stamp || state.epoch !== roomEpoch || !item || !visibleSenders.has(key)) return;
  if (!rich.mentions?.includes(key) && (rich.mentions?.length ?? 0) >= 8) { error(msg('mentionLimit')); closeMentions(true); return; }
  const suffix = draft.value.slice(token.end), insert = '@' + item.display + (/^\s/u.test(suffix) ? '' : ' ');
  if (utf8.encode(draft.value.slice(0, token.start) + insert + suffix).length > 1024) { error(msg('mentionTextLimit')); return; }
  rich = {...rich, mentions: [...new Set([...(rich.mentions ?? []), key])]};
  draft.setRangeText(insert, token.start, token.end, 'end');
  if (suffix.startsWith(' ')) draft.setSelectionRange(draft.selectionStart + 1, draft.selectionStart + 1);
  closeMentions(true); renderRichDraft(); controls(); draft.focus({preventScroll: true});
}
function renderMentions() {
  const token = mentionToken();
  if (!token || token.stamp === dismissedMention) { if (mentionState) closeMentions(); return; }
  const counts = new Map();
  for (const name of visibleSenders.values()) counts.set(name.toLowerCase(), (counts.get(name.toLowerCase()) ?? 0) + 1);
  const items = [];
  for (const [key, name] of visibleSenders) {
    if (!name.toLowerCase().includes(token.query) && !key.startsWith(token.query)) continue;
    const prefix = key.slice(0, 12);
    const display = name === String(msg('anonymous')) || counts.get(name.toLowerCase()) > 1 ? `${name} (${prefix})` : name;
    items.push({key, display, title: `${name} · ${prefix}`});
  }
  if (!items.length) { if (mentionState) closeMentions(); return; }
  const signature = JSON.stringify(items);
  if (mentionState?.stamp === token.stamp && mentionState.signature === signature) return;
  const selected = mentionState?.items[mentionState.index]?.key;
  mentionState = {...token, items, signature, epoch: roomEpoch, index: 0};
  suggestions.replaceChildren(...items.map((item, i) => {
    const option = document.createElement('button');
    option.type = 'button'; option.id = `mention-option-${i}`; option.dataset.key = item.key; option.dir = 'auto';
    option.setAttribute('role', 'option'); option.tabIndex = -1; option.textContent = item.title;
    option.onpointerdown = e => e.preventDefault(); option.onclick = () => chooseMention(item.key);
    return option;
  }));
  suggestions.hidden = false; draft.setAttribute('aria-expanded', 'true');
  highlightMention(Math.max(0, items.findIndex(item => item.key === selected)));
  if (following) messages.scrollTop = messages.scrollHeight;
}
draft.addEventListener('focus', renderMentions);
draft.addEventListener('blur', () => closeMentions());
draft.addEventListener('compositionstart', () => { composing = true; closeMentions(); });
draft.addEventListener('compositionend', () => { composing = false; dismissedMention = null; renderMentions(); });
document.addEventListener('selectionchange', () => { if (document.activeElement === draft) renderMentions(); });
draft.addEventListener('click', renderMentions);
draft.addEventListener('keyup', renderMentions);
function imageMime(file) {
  const type = file.type.toLowerCase();
  if (type === 'image/jpg') return 'image/jpeg';
  if (type && type !== 'application/octet-stream') return type;
  const extension = file.name.toLowerCase().split('.').pop();
  return `image/${extension === 'jpg' ? 'jpeg' : extension}`;
}
const hasRich = value => !!(value.reply_to || value.repost_of || value.mentions?.length || value.image);
const footer = document.querySelector('footer');
const pageHeader = document.querySelector('body > header');
let settingsTrigger, viewportFrame, following = true, sizedDraft;
let manageId;

function place(parent, ...nodes) {
  for (const node of nodes) if (node.parentElement !== parent) parent.append(node);
}

function placeConnection() {
  if (!document.body.classList.contains('in-room')) return;
  const banner = $('room-connection'), general = $('settings-general');
  const parent = settings.open || session?.statusDetail === false ? general : banner;
  const actionParent = settings.open ? general : banner;
  if ($('status').parentElement === parent && $('error').parentElement === actionParent &&
      $('retry').parentElement === actionParent) return;
  const atEnd = messages.scrollHeight - messages.clientHeight - messages.scrollTop < 8;
  if ($('status').parentElement !== parent) {
    if (parent === banner) parent.prepend($('status'));
    else parent.append($('status'));
  }
  place(actionParent, $('error'), $('retry'));
  if (atEnd) messages.scrollTop = messages.scrollHeight;
}

function roomSurface(inRoom) {
  document.body.classList.toggle('in-room', inRoom);
  if (inRoom) {
    place($('settings-general'), $('show-picker'));
    if (!dialog.open) place($('settings-general'), $('language-setting'));
    place($('settings-session'), $('session-tools'), footer);
    placeConnection();
  } else {
    closeSettings(false);
    place(pageHeader, $('show-picker'));
    for (const id of ['status', 'error']) {
      if ($(id).parentElement !== document.querySelector('main')) $('picker-dialog').before($(id));
    }
    if ($('retry').parentElement !== document.querySelector('main')) $('closed-room-lobby').after($('retry'));
    if ($('session-tools').parentElement !== document.querySelector('main')) $('retry').after($('session-tools'));
    if (!dialog.open && $('language-setting').parentElement !== document.querySelector('main'))
      $('status').before($('language-setting'));
    if (footer.parentElement !== document.body) document.body.append(footer);
  }
}

function closeSettings(restore = true) {
  if (!settings.open) return;
  if (prefs.open) prefs.close();
  if (manage.open) closeManage(false);
  $('identity-settings').open = false;
  cancelAvatarRead();
  resetPortableTrip();
  settings.close();
  $('open-settings').setAttribute('aria-expanded', 'false');
  $('posting-identity').setAttribute('aria-expanded', 'false');
  placeConnection();
  if (restore && settingsTrigger?.isConnected) settingsTrigger.focus({preventScroll: true});
}

function openSettings(trigger, identity = false) {
  if (dialog.open || prefs.open || settings.open) return;
  settingsTrigger = trigger;
  trigger.setAttribute('aria-expanded', 'true');
  settings.showModal();
  syncNav();
  placeConnection();
  if (identity) {
    $('identity-settings').open = true;
    $('handle').focus();
  } else $('close-settings').focus();
}
$('open-settings').onclick = () => openSettings($('open-settings'));
$('posting-identity').onclick = () => openSettings($('posting-identity'), !nativeMode);
$('close-settings').onclick = () => closeSettings();
settings.oncancel = e => { e.preventDefault(); closeSettings(); };
function openCreateDialog() {
  label($('create-error'), '');
  createDialog.showModal();
  syncNav();
  $('name').focus();
}
$('open-create').onclick = openCreateDialog;
$('prompt-create').onclick = openCreateDialog;
$('close-create').onclick = () => createDialog.close();
$('hidden-room-list').ontoggle = controls;

function resizeDraft() {
  if ($('chat').hidden) return;
  sizedDraft = draft.value;
  const atEnd = messages.scrollHeight - messages.clientHeight - messages.scrollTop < 8;
  const listTop = messages.scrollTop, draftTop = draft.scrollTop;
  draft.style.height = 'auto';
  draft.style.height = `${draft.scrollHeight + draft.offsetHeight - draft.clientHeight}px`;
  draft.scrollTop = draftTop;
  messages.scrollTop = atEnd ? messages.scrollHeight : listTop;
}

messages.addEventListener('scroll', () => {
  following = messages.scrollHeight - messages.clientHeight - messages.scrollTop < 8;
});
function resizeViewport() {
  if (viewportFrame) return;
  viewportFrame = requestAnimationFrame(() => {
    viewportFrame = null;
    const viewport = window.visualViewport;
    document.body.style.setProperty('--chat-height', `${viewport && viewport.scale === 1 ? viewport.height : window.innerHeight}px`);
    resizeDraft();
    if (following) messages.scrollTop = messages.scrollHeight;
  });
}
window.addEventListener('resize', resizeViewport);
window.visualViewport?.addEventListener('resize', resizeViewport);
resizeViewport();

$('language').value = language;
function changeLanguage(value) {
  renderLanguage(value);
  renderMessages([...visibleMessages.values()]);
  renderRichDraft();
  if (session) {
    renderRooms($('rooms'), session.rooms);
    renderRooms($('hidden-rooms'), session.hiddenRooms);
  }
  $('language').value = language;
  wasm?.setLanguage(language);
  for (const input of document.querySelectorAll('input:invalid, textarea:invalid')) {
    if (input.validity.customError) localizeValidation(input);
  }
}
$('language').onchange = () => {
  changeLanguage($('language').value);
  try { saveLanguage(language); label($('language-notice'), ''); }
  catch { label($('language-notice'), msg('languageNotSaved')); }
};
function localizeValidation(input) {
  let notice;
  if (input.id === 'handle') notice = msg('invalidHandle');
  else if (input.type === 'number') notice = msg('numberRange', input.min, input.max);
  else if (input.required) notice = msg('required');
  if (notice) input.setCustomValidity(String(notice));
}
for (const input of document.querySelectorAll('input[required], textarea[required]')) {
  input.addEventListener('invalid', () => localizeValidation(input));
  input.addEventListener('input', () => input.setCustomValidity(''));
}

function error(message = '') {
  label($('error'), message);
  $('error').hidden = !message;
  placeConnection();
}

function showIdentity(handle, trip) {
  postingHandle = handle;
  postingTrip = trip;
  $('handle').value = handle;
  $('handle').setCustomValidity('');
  $('trip').disabled = !handle;
  $('trip').checked = trip;
  label($('posting-as'), handle ? (trip ? msg('withTrip', handle) : handle) : msg('anonymous'));
}

function loadIdentity() {
  try {
    const value = JSON.parse(localStorage.getItem(identityKey));
    if (value !== null && (typeof value?.handle !== 'string' || typeof value.trip !== 'boolean' ||
        !invite.module.valid_handle(value.handle))) throw new Error();
    showIdentity(value?.handle ?? '', value?.trip ?? false);
    label($('identity-status'), '');
  } catch {
    showIdentity('', false);
    label($('identity-status'), msg('identityLoad'));
  }
}

$('handle').oninput = () => {
  $('handle').setCustomValidity('');
  $('trip').disabled = !$('handle').value.trim();
  if ($('trip').disabled) $('trip').checked = false;
  label($('identity-status'), '');
};
$('identity-form').onsubmit = event => {
  event.preventDefault();
  const handle = $('handle').value, trip = !!handle && $('trip').checked;
  if (handle && !invite.module.valid_handle(handle)) {
    $('handle').setCustomValidity(msg('invalidHandle'));
    $('handle').reportValidity();
    return;
  }
  try {
    if (handle) localStorage.setItem(identityKey, JSON.stringify({handle, trip}));
    else localStorage.removeItem(identityKey);
  } catch {
    label($('identity-status'), msg('identitySave'));
    return;
  }
  showIdentity(handle, trip);
  label($('identity-status'), msg('identitySaved'));
};

function clearTripCode() {
  const field = $('trip-code');
  field.value = '';
  field.type = 'password';
  field.readOnly = false;
}

function resetPortableTrip() {
  clearTripCode();
  label($('portable-status'), '');
}

$('identity-settings').ontoggle = () => {
  if (!$('identity-settings').open) { resetPortableTrip(); controls(); }
};
$('generate-trip').onclick = () => {
  if ($('generate-trip').disabled) return;
  resetPortableTrip();
  try {
    const code = invite.module.generate_portable_trip(), field = $('trip-code');
    field.readOnly = true;
    field.type = 'text';
    field.value = code;
    field.focus();
    field.select();
  } catch (e) { label($('portable-status'), diagnostic(e)); }
  controls();
};
$('clear-trip').onclick = () => { resetPortableTrip(); controls(); $('trip-code').focus(); };
$('trip-code').oninput = controls;

function changePortableTrip(forget) {
  const id = session?.currentRoom?.id;
  if (!id || $(forget ? 'forget-trip' : 'import-trip').disabled) return;
  const code = forget ? undefined : $('trip-code').value;
  mutate(s => s.guest.set_portable_trip(id, code), s => {
    if (s.currentRoom?.id !== id) return;
    clearTripCode();
    label($('portable-status'), msg(forget ? 'portableForgotten' : 'portableSaved'));
  }, {needsConnection: false});
}
$('import-trip').onclick = () => changePortableTrip(false);
$('forget-trip').onclick = () => changePortableTrip(true);

window.addEventListener('storage', e => {
  if (nativeMode) return;
  if (e.key === languageKey || e.key === null) changeLanguage(savedLanguage());
  if (invite && (e.key === identityKey || e.key === null)) loadIdentity();
  if (e.key === 'engawa-room-pref-change' || e.key === null) refreshInviteRoom();
  if (e.key === 'engawa.moderation' || e.key === null) {
    const s = session;
    refreshArchive().catch(e => { if (session === s) error(diagnostic(e)); });
  }
});

const archiveChanges = !nativeMode && typeof BroadcastChannel === 'function' ? new BroadcastChannel('engawa.device-history') : null;
async function refreshArchive() {
  const s = session;
  if (s?.start) {
    const controller = s.controller;
    try {
      const guest = await s.start;
      if (session === s && s.controller === controller) await guest.reload_history();
    } catch (e) {
      if (session === s && s.controller === controller) throw e;
    }
  }
}
if (archiveChanges) archiveChanges.onmessage = () => {
  refreshArchive().catch(e => error(diagnostic(e)));
  if ($('device-history').open) loadArchive();
};
async function loadArchive() {
  $('save-archive').disabled = true;
  try {
    const module = await loadRuntime();
    const policy = JSON.parse(await module.history_settings());
    $('archive-days').value = policy.days;
    $('archive-posts').value = policy.posts;
    $('save-archive').disabled = false;
    label($('archive-status'), '');
  } catch (e) { label($('archive-status'), diagnostic(e)); }
}
$('device-history').ontoggle = () => { if ($('device-history').open) loadArchive(); };
$('archive-form').onsubmit = async event => {
  event.preventDefault();
  if ($('save-archive').disabled || !$('archive-form').reportValidity()) return;
  $('save-archive').disabled = true;
  const days = $('archive-days').valueAsNumber, posts = $('archive-posts').valueAsNumber;
  try {
    const module = await loadRuntime();
    await module.save_history(JSON.stringify({days, posts}));
    archiveChanges?.postMessage(null);
    await refreshArchive();
    label($('archive-status'), msg('archiveSaved'));
  } catch (e) { label($('archive-status'), diagnostic(e)); }
  finally { $('save-archive').disabled = false; }
};

function parseInviteUrl(url) {
  const hash = url.hash;
  if (!hash) throw new UiError(invalid);
  if (hash.length > 2048 || url.search || url.username || url.password) throw new UiError(invalid);
  const params = new URLSearchParams(hash.slice(1)), version = params.get('v');
  if (!['1', '2', '3', '4'].includes(version)) throw new UiError(invalid);
  const managed = version === '3' || version === '4', privateScope = version === '2' || version === '4';
  const lobby = params.get('kind') === 'lobby';
  if (managed && lobby) throw new UiError(invalid);
  const keys = lobby ? ['v', 'kind', 'peer', 'relay'] : ['v', 'room', 'name', 'history', 'peer', 'relay'];
  if (privateScope) keys.push('veranda', 'key');
  if (managed) keys.push('owner');
  if ([...params].length !== keys.length || keys.some(key => !params.has(key))) throw new UiError(invalid);
  const route = {v: Number(version), peer: params.get('peer'), relay: params.get('relay')};
  if (privateScope) {
    route.veranda = params.get('veranda');
    route.key = params.get('key');
  }
  if (lobby) return {...route, kind: 'lobby'};
  if (!['0', '1'].includes(params.get('history'))) throw new UiError(invalid);
  if (managed) {
    try { route.owner = JSON.parse(params.get('owner')); } catch { throw new UiError(invalid); }
  }
  return {...route, room: params.get('room'), name: params.get('name'), history: params.get('history') === '1'};
}

async function loadRuntime() {
  if (!window.isSecureContext) throw new UiError(msg('secure'));
  if (!runtime) {
    runtime = import('./pkg/engawa_browser.js').then(async module => {
      await module.default();
      module.setLanguage(language);
      wasm = module;
      return module;
    }).catch(() => {
      runtime = undefined;
      throw new UiError(msg('loadRuntime'));
    });
  }
  return runtime;
}

function policy(history, archive) {
  if (!history) return msg('noHistory');
  const local = archive ? msg('localPolicy', archive.days, archive.posts) : msg('usesPolicy');
  return msg('historyPolicy', local);
}
const visibilityLabel = value => msg(value === 'blocked' ? 'roomBlocked' : value === 'muted' ? 'roomMuted' : 'roomNormal');

function preferenceRoom() {
  const s = session;
  if (!s || !prefId) return;
  return s.currentRoom?.id === prefId ? s.currentRoom
    : s.rooms.find(r => r.id === prefId) ?? s.hiddenRooms.find(r => r.id === prefId);
}
function updatePrefs(r) {
  const focused = document.activeElement;
  label($('pref-official-name'), r.name); label($('pref-room-id'), r.id);
  if (!aliasEdited && $('pref-alias').value !== (r.alias ?? '')) $('pref-alias').value = r.alias ?? '';
  label($('pref-visibility'), visibilityLabel(r.visibility));
  $('pref-mute').hidden = r.visibility !== 'normal'; $('pref-block').hidden = r.visibility === 'blocked';
  $('pref-show').hidden = r.visibility === 'normal';
  if (prefs.open && focused?.hidden) $(r.visibility === 'normal' ? 'pref-mute' : 'pref-show').focus();
}
function openPrefs(id) {
  prefId = id;
  const r = preferenceRoom(); if (!r) return;
  aliasEdited = false; label($('pref-notice'), ''); updatePrefs(r); prefs.showModal();
  syncNav();
}
$('current-room-prefs').onclick = () => openPrefs(session?.currentRoom?.id);
$('pref-done').onclick = () => prefs.close();
prefs.onclose = () => {
  if (document.activeElement === document.body || document.activeElement?.closest('[hidden]')) {
    if (settings.open) {
      ($('current-room-prefs').hidden ? $('close-settings') : $('current-room-prefs')).focus();
    } else if (!$('directory').hidden) {
      const row = Array.from($('rooms').children).find(n => n.dataset.id === prefId);
      (row?.querySelector('.room-settings') ?? $('hidden-room-list').querySelector('summary')).focus();
    } else if (!$('connection').hidden) {
      ($('invite-blocked').hidden ? $('open-lobby') : $('restore-invite')).focus();
    } else if (!$('chat').hidden) $('open-settings').focus();
  }
  prefId = null;
};
$('pref-alias').oninput = () => { aliasEdited = true; };
function roomPref(action) {
  const r = preferenceRoom();
  if (!prefs.open || !r || session.recovering || session.busy) return;
  if (action === 'block' && !confirm(msg('blockRoomConfirm', r.name, r.id))) return;
  const value = $('pref-alias').value;
  label($('pref-notice'), '');
  mutate(s => s.guest.room_pref(r.id, action, action === 'alias' ? value : undefined), () => {
    if (prefs.open && prefId === r.id) {
      if (action === 'alias' && $('pref-alias').value === value) aliasEdited = false;
      label($('pref-notice'), msg('prefSaved'));
    }
  }, {needsConnection: false, changesRoomInvite: action === 'block' && session.currentRoom?.id === r.id});
}
$('pref-alias-form').onsubmit = e => { e.preventDefault(); roomPref('alias'); };
for (const action of ['mute', 'block', 'show']) $('pref-' + action).onclick = () => roomPref(action);

async function refreshInviteRoom() {
  const source = invite, read = ++inviteRead;
  if (!source?.direct || session) return;
  source.checkingRoom = true;
  controls();
  try {
    const view = JSON.parse(await source.module.invite_room_view(source.direct));
    if (invite !== source || read !== inviteRead || session) return;
    source.roomView = view;
    source.checkingRoom = false;
    if (view.visibility === 'blocked' && retryMode === 'direct') retryMode = null;
    controls();
  } catch (e) {
    if (invite === source && read === inviteRead && !session) {
      source.roomView = null; source.checkingRoom = false;
      controls(); error(diagnostic(e));
    }
  }
}
document.addEventListener('visibilitychange', () => {
  if (!document.hidden) { resumeSession(); pumpThumbnails(); }
});
$('restore-invite').onclick = async () => {
  const source = invite;
  if (session || source?.roomView?.visibility !== 'blocked' || source.restoring) return;
  source.restoring = true; error(); controls();
  try { await source.module.restore_invited_room(source.direct); }
  catch (e) { if (invite === source && !session) error(diagnostic(e)); }
  finally {
    source.restoring = false;
    if (invite === source && !session) {
      await refreshInviteRoom();
      if (invite === source && !session && document.activeElement === document.body && !$('join').disabled) {
        ($('join').hidden ? $('retry') : $('join')).focus();
      }
    }
  }
};

function controls() {
  const s = session, ready = !!s?.guest && !s.recovering && s.ready;
  const lobby = s ? s.mode === 'lobby' : invite?.data?.kind === 'lobby';
  const room = s?.currentRoom;
  const inRoom = !!room && !!(s.guest || s.recovering);
  const display = verandaName();
  const split = wide.matches && !!(s?.guest || s?.recovering) && lobby;
  const directory = !!(s?.guest || s?.recovering) && lobby && (split || !s.room);
  const focused = document.activeElement;
  const enteringChat = inRoom && $('chat').hidden, enteringDirectory = directory && $('directory').hidden;
  const revealChat = inRoom && (enteringChat || (focused?.closest('#directory') && !directory));
  const revealDirectory = directory && (enteringDirectory || (!inRoom && (settings.open || focused?.closest('#chat'))));
  document.body.classList.toggle('split', split);
  roomSurface(inRoom);
  label($('connection-indicator'), msg(s?.roomConnected ? 'chatConnected' : 'chatNoPeers'));
  $('room-prompt').hidden = !split || inRoom;
  label($('veranda-name'), invite ? display : msg('choose'));
  if (nativeMode) label($('native-veranda'), display);
  $('connection').hidden = !invite?.external || !!s;
  const roomLabel = room ? '#' + (room.alias || room.name) : msg('room');
  label($('room-name'), roomLabel);
  label($('settings-room-name'), roomLabel);
  label($('room-policy'), room ? policy(room.history, s?.archive) : '');
  $('room-management').hidden = !inRoom || !s.guest || s.recovering || !s.canManage;
  avatarControls(inRoom);
  if (manage.open) {
    if (inRoom && !s.recovering && s.canManage && room.id === manageId) label($('manage-room-name'), roomLabel);
    else closeManage();
  }
  $('current-room-prefs').hidden = directory && (s.rooms.some(r => r.id === room?.id) ||
    ($('hidden-room-list').open && s.hiddenRooms.some(r => r.id === room?.id)));
  if (settings.open && focused === $('current-room-prefs') && $('current-room-prefs').hidden) $('close-settings').focus();
  $('rename-room').disabled = !!s?.busy || !$('rename-name').value.trim();
  $('close-room').disabled = !!s?.busy;
  const roomLink = directLink();
  $('share-room').hidden = !roomLink;
  if (!$('room-link').hidden && $('room-link').value !== roomLink) {
    $('room-link').hidden = true;
    $('room-link').value = '';
  }
  $('closed-room-lobby').hidden = !(s?.guest && !lobby && !room);
  $('session-tools').hidden = !s;
  $('host-note').hidden = !s || !invite?.hostSeed;
  $('save-veranda').hidden = !(ready && invite.id !== publicVeranda.id && (invite.external || invite.forgotten) && !invite.hostSeed);
  $('save-veranda').disabled = !!s?.saving || !!s?.saved;
  $('saving-note').hidden = $('save-veranda').hidden;
  const link = lobbyLink();
  $('share-veranda').hidden = !link;
  if (nativeMode) {
    $('native-share-warning').hidden = !s?.source.label || !(link || roomLink);
    $('native-public-note').hidden = !s?.hasDirectory || !!s.source.label;
  }
  if (!link || (!$('manual-share').hidden && $('share-link').value !== link)) {
    $('manual-share').hidden = true;
    $('share-link').value = '';
  }
  $('join').hidden = !!retryMode && !(retryMode === 'lobby' && invite?.direct);
  const directReview = invite?.direct && !s, view = invite?.roomView;
  const directUnavailable = directReview && (invite.checkingRoom || !view || view.visibility === 'blocked');
  $('join').disabled = !invite || !!s || !!directUnavailable;
  $('invite-blocked').hidden = !directReview || view?.visibility !== 'blocked';
  $('restore-invite').disabled = !!invite?.restoring;
  $('invite-official').hidden = !directReview || !view?.alias;
  if (directReview) {
    const name = view?.name ?? invite.data.name;
    label($('invite-target'), `${invite.data.veranda ?? publicVeranda.label} / #${view?.alias || name}`);
    label($('invite-official'), msg('officialName', name));
  }
  label($('join'), msg(invite?.direct ? 'joinRoom' : 'joinRooms'));
  $('open-lobby').hidden = !invite?.direct || retryMode === 'lobby';
  $('retry').hidden = s ? (!s.guest && !s.recovering) || (nativeMode ? !s.nativeOffline : s.connected && !s.recovering) : !retryMode;
  $('retry').disabled = retryMode === 'direct' && !!directUnavailable;
  label($('retry'), msg(inRoom ? 'retryConnection' : (s?.mode || retryMode) === 'lobby' ? 'retryVeranda' : 'retryRoom'));
  const live = inRoom && room?.history === false;
  label($('back-to-lobby'), msg(split ? (live ? 'leaveDeselect' : 'deselect') : (live ? 'leaveRoom' : 'backRooms')));
  $('live-exit-note').hidden = !live;
  $('back-to-lobby').disabled = !!s?.busy || !!nativeMode && !ready;
  $('directory').hidden = !directory;
  const browsing = ready && lobby && (split || !s.room) && !s.busy;
  $('open-create').disabled = !browsing;
  const noRooms = !!s?.hasDirectory && !s.rooms.length && !s.hiddenRooms.length;
  const allHidden = !!s?.hasDirectory && !s.rooms.length && !!s.hiddenRooms.length;
  if (s?.hasDirectory) {
    label($('directory-hint'), msg(noRooms ? 'directoryHintEmpty' : allHidden ? 'directoryHintHidden' : 'directoryHint'));
    $('no-rooms').hidden = !!s.rooms.length;
    label($('no-rooms'), msg(allHidden ? 'allRoomsHidden' : 'emptyRooms'));
    label($('room-prompt-title'), msg(noRooms ? 'promptEmptyTitle' : allHidden ? 'promptHiddenTitle' : 'promptChooseTitle'));
    label($('room-prompt-body'), msg(noRooms ? 'promptEmptyBody' : allHidden ? 'promptHiddenBody' : 'promptChooseBody'));
  }
  $('prompt-create').hidden = !noRooms;
  $('prompt-create').disabled = !browsing;
  if (!directory && createDialog.open) createDialog.close();
  for (const b of $('directory').querySelectorAll('button[data-room-id]')) {
    if (b.dataset.roomId === s?.room) b.setAttribute('aria-current', 'true');
    else b.removeAttribute('aria-current');
    b.disabled = !browsing || b.parentElement.dataset.visibility === 'blocked';
  }
  if (prefs.open) {
    const r = preferenceRoom();
    if (!r) prefs.close();
    else updatePrefs(r);
  }
  $('create').querySelector('button').disabled = !browsing || !$('name').value.trim();
  $('chat').hidden = !inRoom;
  const text = $('draft').value, length = utf8.encode(text).length;
  label($('size'), msg('bytes', length));
  $('size').classList.toggle('near-limit', length >= 922 && length <= 1024);
  $('size').classList.toggle('over-limit', length > 1024);
  draft.setAttribute('aria-invalid', String(length > 1024));
  if (inRoom && (enteringChat || sizedDraft !== text)) resizeDraft();
  renderMentions();
  $('send').disabled = !inRoom || !ready || s.busy || !!imageReader || (!text.trim() && !rich.image && !rich.repost_of) || length > 1024;
  const attachmentLocked = !inRoom || !ready || s.busy;
  $('pick-image').disabled = imageFile.disabled = attachmentLocked;
  removeImageMetadata.disabled = attachmentLocked || !!imageReader;
  $('clear-rich').disabled = !!s?.busy;
  for (const b of $('messages').querySelectorAll('.retract:not([hidden])')) b.disabled = !inRoom || !ready || s.busy;
  const filtersBusy = !inRoom || !s.guest || s.recovering || s.busy;
  $('generate-trip').disabled = $('forget-trip').disabled = $('trip-code').disabled = filtersBusy;
  $('import-trip').disabled = $('clear-trip').disabled = filtersBusy || !$('trip-code').value;
  $('filter-word').disabled = filtersBusy;
  $('add-word').disabled = filtersBusy || !$('filter-word').value;
  for (const b of document.querySelectorAll('#messages button[data-action], #moderation-rules button[data-action]')) b.disabled = filtersBusy;
  if (!dialog.open && !prefs.open && !settings.open && !createDialog.open && !manage.open && (revealChat || revealDirectory) &&
      (document.activeElement === document.body || focused?.closest('[hidden]'))) {
    $(revealChat ? 'room-name' : 'directory-title').focus();
  }
  if (inRoom && (enteringChat || s.scrollEnd)) {
    $('messages').scrollTop = $('messages').scrollHeight;
    s.scrollEnd = false;
  }
  pumpThumbnails();
  syncNav();
}

wide.addEventListener('change', controls);

function confirmRoomChange() {
  return session?.currentRoom?.history !== false ||
    confirm(msg('switchLiveRoom'));
}

// Retire one endpoint before starting another. Keep a host lock through retries,
// and ignore updates from an attempt as soon as its controller is retired.
function retireAttempt(s, releaseHost = false) {
  clearTimeout(s.retryTimer);
  s.retryTimer = null;
  const start = s.start;
  s.controller?.abort();
  s.controller = null;
  s.start = null;
  s.guest = null;
  s.pendingSnapshot = null;
  closing = closing.then(async () => {
    if (start) {
      const guest = await start.catch(() => null);
      if (guest) await guest.close();
    }
    if (releaseHost && !closeFailed) await s.release?.();
  }).catch(() => {
    closeFailed = true;
    if (!session || session === s) error(msg('disconnectFailed'));
  });
}

function stop() {
  const old = session;
  session = null;
  if (old) retireAttempt(old, true);
  $('draft').value = '';
  resetRichRoom();
  $('rooms').replaceChildren();
  $('hidden-rooms').replaceChildren(); $('hidden-room-list').open = false;
  label($('hidden-count'), '0');
  if (prefs.open) prefs.close();
  if (manage.open) closeManage(false);
  label($('veranda-notice'), '');
  $('create').reset();
  $('rename-form').reset();
  if (createDialog.open) createDialog.close();
  resetPortableTrip();
  resetModeration();
  $('messages').replaceChildren();
  $('session-menu').open = false;
  $('empty').hidden = false;
  controls();
  refreshInviteRoom();
}

function verandaName() {
  return invite?.label ?? invite?.data?.veranda ?? publicVeranda.label;
}

function confirmDisconnect() {
  return !session || !invite?.hostSeed || window.confirm(
    msg('stopHost', verandaName()));
}

function setView(source, root = false) {
  ++revision;
  ++routeRequest;
  pendingRoute = null;
  baseIndex = cursor;
  trail.length = 0;
  roomExit = null;
  leaving = false;
  history.replaceState(stamp(0, 'base'), '', location.href);
  closeSheets();
  hidePicker();
  invite = source;
  if (invite && !nativeMode) loadIdentity();
  if (invite?.external) {
    const {veranda, name, history} = invite.data;
    label($('invite-target'), invite.direct ? `${veranda ?? publicVeranda.label} / #${name}` : msg('roomsTarget', veranda ?? publicVeranda.label));
    label($('policy'), invite.direct ? policy(history) : msg('perRoomPolicy'));
    label($('visibility'), msg(veranda ? 'privateWarning' : 'publicWarning'));
  }
  retryMode = null;
  stop();
  error();
  $('show-picker').hidden = root;
  if (root) {
    $('picker').hidden = false;
    label($('status'), msg('offline'));
    refreshPicker();
  }
}

function cleanBase() {
  return location.origin + location.pathname;
}

function checkedInvite(module, data) {
  const {v, peer, relay, veranda, key} = data;
  const route = {v: veranda === undefined ? 1 : 2, kind: 'lobby', peer, relay};
  if (v === 2 || v === 4) Object.assign(route, {veranda, key});
  const direct = data.kind === 'lobby' ? null : JSON.stringify(data);
  const lobby = JSON.stringify(direct ? route : data);
  try {
    if (direct) module.validate_invite(direct);
    const id = module.veranda_id(lobby);
    return {module, data, direct, lobby, route, id};
  } catch { throw new UiError(invalid); }
}

async function prepare() {
  if (nativeMode) {
    const fragment = new URLSearchParams(location.hash.slice(1));
    const supplied = fragment.get('token');
    history.replaceState(history.state, '', cleanBase());
    if (session) return;
    let token = supplied;
    try {
      if (supplied && /^[a-f0-9]{32}$/.test(supplied)) sessionStorage.setItem('engawa.token', supplied);
      if (supplied === null) token = sessionStorage.getItem('engawa.token');
    } catch { /* Opening the terminal URL still works without session storage. */ }
    if (!token || !/^[a-f0-9]{32}$/.test(token)) {
      label($('status'), msg('nativeMissingToken'));
      return;
    }
    setView({nativeToken: token});
    connect('lobby');
    return;
  }
  const url = new URL(location.href), request = ++routeRequest;
  pendingRoute = url.href;
  const root = !url.hash && !url.search && !url.username && !url.password;
  let source;
  try {
    if (!root) {
      if (!session) label($('status'), msg('checkingInvite'));
      const data = parseInviteUrl(url);
      const module = await loadRuntime();
      if (request !== routeRequest || url.href !== location.href) return;
      source = {...checkedInvite(module, data), external: true};
    }
    if (!confirmDisconnect()) {
      restoreEntry();
      return;
    }
    setView(source, root);
    if (!root) label($('status'), msg('reviewInvite'));
  } catch (e) {
    if (request !== routeRequest || url.href !== location.href) return;
    if (session) restoreEntry();
    else { setView(null); label($('status'), msg('offline')); }
    error(diagnostic(e));
  } finally {
    if (request === routeRequest) {
      pendingRoute = null;
      syncNav();
    }
  }
}

function pickerError(message = '') {
  label($('picker-error'), message);
  $('picker-error').hidden = !message;
}

function hidePicker() {
  ++pickerRevision;
  pickerBusy = false;
  if (dialog.open) {
    dialog.close();
    dialog.after($('picker'));
    if (document.body.classList.contains('in-room')) {
      place($('settings-general'), $('language-setting'));
      $('open-settings').focus({preventScroll: true});
    } else {
      $('status').before($('language-setting'));
      $('show-picker').focus({preventScroll: true});
    }
  }
  $('show-picker').setAttribute('aria-expanded', 'false');
  $('picker').hidden = true;
  $('close-picker').hidden = true;
  $('verandas').replaceChildren(publicRow);
  $('no-verandas').hidden = true;
}

function openPicker() {
  if (dialog.open) return;
  if (prefs.open) return;
  closeSettings(false);
  dialog.append($('language-setting'), $('picker'));
  $('picker').hidden = false;
  $('close-picker').hidden = false;
  $('show-picker').setAttribute('aria-expanded', 'true');
  dialog.showModal();
  syncNav();
  $('close-picker').focus();
  refreshPicker();
}

function dismissPicker() {
  if (!dialog.open) return true;
  hidePicker();
  syncNav();
  return true;
}

async function refreshPicker(focus) {
  const current = ++pickerRevision;
  pickerBusy = false;
  pickerError();
  const currentPublic = invite?.id === publicVeranda.id;
  if (currentPublic) publicRow.setAttribute('aria-current', 'true');
  else publicRow.removeAttribute('aria-current');
  label($('public-meta'), msg(currentPublic ? 'publicCurrent' : 'publicOpen'));
  label(publicButton, msg(invite?.builtin && session ? 'back' : 'joinPublic'));
  label($('picker-hint'), msg(session ? 'pickerConnected' : 'pickerDisconnected'));
  try {
    const entries = await listVerandas();
    if (current !== pickerRevision) return;
    const saved = entries.find(entry => entry.id === invite?.id);
    if (saved) { invite.label = saved.label; controls(); }
    else if (invite) entries.unshift({id: invite.id, label: verandaName(), unsaved: true});
    $('verandas').replaceChildren(publicRow);
    let nextFocus;
    for (const entry of entries) {
      if (entry.id === publicVeranda.id) continue;
      const row = document.createElement('li');
      row.dataset.id = entry.id;
      const selected = entry.id === invite?.id;
      if (selected) row.setAttribute('aria-current', 'true');
      const title = document.createElement('strong');
      title.dir = 'auto'; title.textContent = entry.label;
      const meta = document.createElement('small');
      const role = selected && session && invite.hostSeed ? msg('hosting')
        : entry.owned ? msg('hostSaved') : msg('joined');
      label(meta, parts(selected && msg('current'), role, entry.unsaved && msg('unsaved'), msg('private')));
      const actions = document.createElement('div');
      actions.className = 'actions';
      for (const [action, text] of [['open', msg(selected ? 'back' : 'open')], ['rename', msg('rename')], ['forget', msg('forget')]]) {
        if (entry.unsaved && action !== 'open') continue;
        const button = document.createElement('button');
        button.type = 'button'; button.dataset.action = action; label(button, text);
        button.onclick = () => { if (!pickerBusy) pickerAction(entry, action); };
        actions.append(button);
        if (focus?.id === entry.id && focus.action === action) nextFocus = button;
      }
      row.append(title, meta, actions);
      $('verandas').append(row);
    }
    $('no-verandas').hidden = entries.length > 1;
    if (focus && document.activeElement === document.body) (nextFocus ?? (dialog.open ? $('close-picker') : publicButton)).focus();
  } catch {
    if (current === pickerRevision) pickerError(msg('publicWithoutSaving', storageError));
  }
}

async function pickerAction(entry, action) {
  const selected = entry.id === invite?.id ? invite : null;
  if (action === 'open') return selected ? dismissPicker() : openLocal({id: entry.id});
  let alias;
  if (action === 'rename') {
    alias = window.prompt(msg('aliasPrompt'), entry.label)?.trim();
    if (alias == null) return;
    if (!alias || utf8.encode(alias).length > 96 || /[\u0000-\u001f\u007f]/u.test(alias)) {
      pickerError(msg('invalidAlias')); return;
    }
  } else {
    const warning = entry.owned ? msg('loseHostKey') : '';
    if (!window.confirm(msg('forgetConfirm', entry.label, warning))) return;
  }
  const current = ++pickerRevision;
  pickerBusy = true;
  try {
    if (alias) await renameVeranda(entry.id, alias);
    else await forgetVeranda(entry.id);
    if (selected && invite === selected) {
      invite.label = alias;
      if (!alias) { invite.forgotten = true; if (session) session.saved = false; }
      controls();
    }
    if (current === pickerRevision) refreshPicker({id: entry.id, action});
  } catch {
    if (current === pickerRevision) { pickerBusy = false; pickerError(storageError); }
  }
}

function localInvite(module, record, id) {
  const bad = msg('badRecord');
  if (!record || record.id !== id || typeof record.owned !== 'boolean' || record.invite?.kind !== 'lobby') throw new UiError(bad);
  const checked = checkedInvite(module, record.invite);
  if (checked.id !== id || (!record.owned && record.hostSeed !== null)) throw new UiError(bad);
  if (record.owned) {
    try { module.validate_owned_lobby(checked.lobby, record.hostSeed); }
    catch { throw new UiError(bad); }
  }
  return {...checked, label: record.label, hostSeed: record.hostSeed};
}

async function openLocal({id, newName}) {
  if (pickerBusy) return;
  const current = ++pickerRevision;
  pickerBusy = true;
  pickerError();
  label($('picker-hint'), msg('checkingVeranda'));
  let release;
  try {
    const module = await loadRuntime();
    if (current !== pickerRevision) return;
    let source;
    if (newName) {
      const created = JSON.parse(module.new_veranda(newName));
      source = localInvite(module, {...created, label: newName, owned: true}, created.id);
    } else if (id === publicVeranda.id) {
      source = {module, id, label: publicVeranda.label, builtin: true};
    } else {
      const record = await getVeranda(id).catch(() => { throw new UiError(storageError); });
      if (current !== pickerRevision) return;
      source = localInvite(module, record, id);
    }
    if (!navigator.onLine) throw new UiError(msg('noNetwork'));
    await closing;
    if (current !== pickerRevision) return;
    if (closeFailed) throw new UiError(msg('previousConnection'));
    if (source.hostSeed) release = await holdHostLock(source.route.peer);
    if (current !== pickerRevision || !confirmDisconnect()) return;
    if (newName) {
      await saveOwned(source.id, newName, source.route, source.hostSeed).catch(() => { throw new UiError(storageError); });
      if (current !== pickerRevision) return;
    }
    if (navSkip || navLock) return;
    await unwind(0);
    if (current !== pickerRevision) { syncNav(); return; }
    history.replaceState(null, '', cleanBase());
    if (newName) $('new-veranda').reset();
    setView(source);
    connect('lobby', release);
    release = null; // The session now owns the preflight lock.
    $('show-picker').focus();
  } catch (e) {
    if (current === pickerRevision) pickerError(diagnostic(e, msg('openFailed')));
  } finally {
    release?.();
    if (current === pickerRevision) {
      pickerBusy = false;
      label($('picker-hint'), msg(session ? 'pickerConnected' : 'pickerDisconnected'));
    }
  }
}

function resetModeration() {
  $('room-moderation').open = false;
  $('word-form').reset();
  $('filter-word').setCustomValidity('');
  $('moderation-rules').replaceChildren();
  $('no-rules').hidden = false;
  label($('moderation-status'), '');
}

function moderate(s, roomId, action, value) {
  if (!roomId || session !== s || s.currentRoom?.id !== roomId || !s.guest || s.busy) return;
  if (action === 'block' && !window.confirm(msg('blockConfirm', s.currentRoom.name, value))) return;
  label($('moderation-status'), '');
  mutate(() => s.guest.moderate(roomId, action, value), () => {
    if (s.currentRoom?.id !== roomId) return;
    if (action === 'add_word' && $('filter-word').value === value) $('word-form').reset();
    label($('moderation-status'), msg('rulesSaved'));
    if (!dialog.open && document.activeElement === document.body)
      (settings.open ? $('room-moderation').querySelector('summary') : messages).focus({preventScroll: true});
  }, {needsConnection: false});
}

$('filter-word').oninput = controls;
$('word-form').onsubmit = event => {
  event.preventDefault();
  if (!$('add-word').disabled) moderate(session, session?.currentRoom?.id, 'add_word', $('filter-word').value);
};

function ruleButton(s, action, value) {
  const roomId = s.currentRoom.id;
  const button = document.createElement('button');
  button.type = 'button'; button.dataset.action = action; label(button, msg(action));
  button.disabled = !s.guest || s.busy;
  button.onclick = () => { if (button.isConnected) moderate(s, roomId, action, value); };
  return button;
}

function senderActions(s, senderKey) {
  const details = document.createElement('details');
  details.className = 'sender-actions'; details.name = 'sender-actions';
  const summary = document.createElement('summary'); label(summary, msg('senderOptions'));
  details.append(summary);
  details.ontoggle = () => {
    if (!details.open || !details.isConnected || details.childElementCount > 1) return;
    const caption = document.createElement('small'); label(caption, msg('postingKey'));
    const key = document.createElement('code'); key.textContent = senderKey;
    const actions = document.createElement('div'); actions.className = 'actions';
    actions.append(ruleButton(s, 'mute', senderKey), ruleButton(s, 'block', senderKey));
    details.append(caption, ' ', key, actions);
  };
  return details;
}

const ruleKinds = ['muted', 'blocked', 'words'];
function renderRules(s, rules) {
  const previous = s.moderation;
  if (previous && ruleKinds.every(kind => previous[kind].length === rules[kind].length &&
      rules[kind].every((value, i) => value === previous[kind][i]))) return;
  s.moderation = rules;
  const list = $('moderation-rules'), fragment = document.createDocumentFragment();
  for (const kind of ruleKinds) {
    for (const value of rules[kind]) {
      const row = document.createElement('li'); row.dataset.kind = kind;
      const caption = document.createElement('small'); label(caption, msg(kind));
      const literal = document.createElement('bdi'); literal.textContent = value;
      const actions = document.createElement('div'); actions.className = 'actions';
      actions.append(ruleButton(s, kind === 'words' ? 'remove_word' : 'allow', value));
      if (kind === 'muted') actions.append(ruleButton(s, 'block', value));
      row.append(caption, ' ', literal, actions);
      fragment.append(row);
    }
  }
  list.replaceChildren(fragment);
  $('no-rules').hidden = !!list.childElementCount;
}

function linkText(node, text) {
  if (node.textContent === text) return;
  node.replaceChildren();
  let end = 0;
  for (const match of text.matchAll(/https?:\/\/[^\s<>"'`]+/gi)) {
    const value = match[0].replace(/[.,!?;:)\]}]+$/, '');
    let url;
    try { url = new URL(value); } catch { continue; }
    if (!['http:', 'https:'].includes(url.protocol)) continue;
    const anchor = document.createElement('a');
    anchor.href = url.href; anchor.target = '_blank'; anchor.rel = 'noopener noreferrer'; anchor.textContent = value;
    node.append(text.slice(end, match.index), anchor);
    end = match.index + value.length;
  }
  node.append(text.slice(end));
}
function postAuthor(message) {
  return message.anonymous ? msg('anonymous') : message.author;
}
function reference(id) {
  const message = visibleMessages.get(id);
  return `${message ? postAuthor(message) : msg('unavailablePost')} · ${id.slice(0, 12)}${message?.text ? ' — ' + message.text.slice(0, 100) : ''}`;
}
function richContext(value) {
  const lines = [];
  if (value.reply_to) lines.push(msg('replyTo', reference(value.reply_to)));
  if (value.repost_of) lines.push(msg('repostOf', reference(value.repost_of)));
  if (value.mentions?.length) lines.push(msg('mentions', value.mentions.map(key => `${visibleSenders.get(key) ?? ''} @${key.slice(0, 12)}`).join(', ')));
  return lines;
}
function renderRichDraft() {
  const lines = richContext(rich);
  if (imageReader) lines.push(msg('readingImage'));
  else if (rich.image) lines.push(`${msg('attachedImage')}: ${rich.image.mime}`);
  label($('rich-draft'), lines.join('\n')); $('rich-draft').hidden = !lines.length;
  $('image-metadata-option').hidden = !rich.image;
  $('clear-rich').hidden = !hasRich(rich) && !imageReader;
  $('rich-compose').hidden = !hasRich(rich) && !imageReader;
}
function clearRich() {
  rich = {}; imageSelection++; imageReader?.abort(); imageReader = null;
  imageFile.value = ''; removeImageMetadata.checked = true;
  closeMentions(true); renderRichDraft();
}
function resetRichRoom() {
  roomEpoch++; visibleMessages.clear(); visibleSenders.clear(); clearRich();
  cancelAvatarRead();
  label($('avatar-notice'), '');
  showAvatar($('avatar-preview'), null);
  for (const avatar of postAvatarUrls.values()) if (avatar) URL.revokeObjectURL(avatar);
  postAvatarUrls.clear();
  for (const node of messages.children) releaseMedia(node);
}
function uploadMime(file) {
  const mime = imageMime(file);
  return imageTypes.has(mime) && file.size && file.size <= maxImageBytes ? mime : null;
}
function uploadPayload(reader, mime) {
  return typeof reader.result === 'string'
    ? {mime, data: reader.result.slice(reader.result.indexOf(',') + 1)} : null;
}
$('clear-rich').onclick = () => { clearRich(); controls(); };
$('pick-image').onclick = () => imageFile.click();
imageFile.onchange = () => {
  const file = imageFile.files[0];
  imageFile.value = '';
  if (imageFile.disabled) return;
  const selection = ++imageSelection;
  imageReader?.abort(); imageReader = null;
  if (!file) { renderRichDraft(); controls(); return; }
  const mime = uploadMime(file);
  if (!mime) {
    error(msg('imageLimit')); renderRichDraft(); controls(); return;
  }
  const reader = imageReader = new FileReader();
  renderRichDraft(); controls();
  reader.onloadend = () => {
    if (selection !== imageSelection) return;
    imageReader = null;
    const image = uploadPayload(reader, mime);
    if (image) {
      rich = {...rich, image};
      removeImageMetadata.checked = true;
      error();
    } else error(msg('imageReadError'));
    renderRichDraft(); controls();
  };
  reader.readAsDataURL(file);
};
function releaseImage(node) {
  if (node.imageUrl) URL.revokeObjectURL(node.imageUrl);
  node.imageUrl = null;
}
function releaseThumbnail(node) {
  if (node.thumbnailUrl) URL.revokeObjectURL(node.thumbnailUrl);
  node.thumbnailUrl = null;
  const image = node.querySelector('.thumbnail-image');
  image.removeAttribute('src'); image.hidden = true;
}
const thumbnailQueue = new Set();
let thumbnailActive = 0, mediaEpoch = 0;
function mediaRow(node) {
  return node.isConnected && visibleMessages.get(node.dataset.id)?.rich?.image;
}
function imageAction(node, title) {
  label(node.querySelector('.image-action-label'), title);
  node.querySelector('.thumbnail-image').hidden = !node.thumbnailUrl || !!node.imageUrl;
}
function thumbnailUnavailable(node) {
  const status = node.querySelector('.thumbnail-status');
  label(status, msg('thumbnailUnavailable')); status.hidden = false;
  if (following) messages.scrollTop = messages.scrollHeight;
}
function releaseMedia(node) {
  if (!node.hasAttachment) return;
  thumbnailObserver.unobserve(node); thumbnailQueue.delete(node);
  releaseImage(node); releaseThumbnail(node);
}
function imageBytes(payload, maxBytes, types) {
  if (!types.has(payload.mime) || typeof payload.data !== 'string' || payload.data.length > Math.ceil(maxBytes / 3) * 4) throw new Error();
  let bytes;
  if (Uint8Array.fromBase64) bytes = Uint8Array.fromBase64(payload.data);
  else {
    const binary = atob(payload.data);
    bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
  }
  if (!bytes.length || bytes.length > maxBytes) throw new Error();
  return bytes;
}
function imageObjectUrl(payload, maxBytes, types) {
  return URL.createObjectURL(new Blob([imageBytes(payload, maxBytes, types)], {type: payload.mime}));
}
const jpegTypes = new Set(['image/jpeg']);
const maxAvatarBytes = 2304;
const maxAvatarBase64 = Math.ceil(maxAvatarBytes / 3) * 4;
const avatarSide = 64;
const avatarAuthorKey = /^[a-f0-9]{64}$/;
const postAvatarUrls = new Map();
let avatarReader, previewData, previewUrl;

function avatarUrl(data) {
  if (typeof data !== 'string' || !data) return null;
  const mime = 'image/jpeg';
  try {
    const bytes = imageBytes({mime, data}, maxAvatarBytes, jpegTypes);
    if (bytes[0] !== 0xff || bytes[1] !== 0xd8 || bytes[2] !== 0xff ||
        bytes.at(-2) !== 0xff || bytes.at(-1) !== 0xd9) return null;
    return URL.createObjectURL(new Blob([bytes], {type: mime}));
  } catch { return null; }
}
function showAvatar(image, url) {
  if (image.getAttribute('src') === url) return;
  image.hidden = true;
  if (!url) { image.removeAttribute('src'); return; }
  image.src = url;
}
function configureAvatar(image) {
  image.onload = () => {
    image.hidden = image.naturalWidth !== avatarSide || image.naturalHeight !== avatarSide;
  };
  image.onerror = () => { image.hidden = true; };
  return image;
}
configureAvatar($('avatar-preview'));

function avatarControls(inRoom) {
  const s = session, data = inRoom && typeof s.avatarChoice === 'string' ? s.avatarChoice : null;
  if (data !== previewData) {
    if (previewUrl) URL.revokeObjectURL(previewUrl);
    previewData = data;
    previewUrl = avatarUrl(data);
  }
  const enabled = inRoom && canEditAvatar(s) && !avatarReader;
  const pick = $('pick-avatar'), remove = $('remove-avatar');
  $('avatar-settings').hidden = !inRoom;
  showAvatar($('avatar-preview'), previewUrl);
  label(pick, msg(data ? 'replaceAvatar' : 'uploadAvatar'));
  pick.setAttribute('aria-disabled', String(!enabled));
  remove.setAttribute('aria-disabled', String(!enabled));
  if (!data && document.activeElement === remove) pick.focus({preventScroll: true});
  remove.hidden = !data;
}
function canEditAvatar(s) {
  return !!s?.guest && !!s.currentRoom && !s.recovering && !s.busy && (!nativeMode || s.ready);
}
function cancelAvatarRead() {
  const reader = avatarReader;
  if (!reader) return;
  avatarReader = null;
  reader.abort();
  label($('avatar-notice'), '');
}
async function changeAvatar(image) {
  const s = session;
  if (!canEditAvatar(s)) { label($('avatar-notice'), msg(image ? 'avatarFailed' : 'avatarRemoveFailed')); return; }
  const room = s.currentRoom.id, controller = s.controller;
  const current = () => session === s && s.controller === controller && s.currentRoom?.id === room;
  label($('avatar-notice'), msg('savingAvatar'));
  await mutate(s => s.avatar(image),
    () => { if (current()) label($('avatar-notice'), msg(image ? 'avatarSaved' : 'avatarRemoved')); },
    {needsConnection: false, onFailure: () => {
      if (current()) label($('avatar-notice'), msg(image ? 'avatarFailed' : 'avatarRemoveFailed'));
    }});
}
$('pick-avatar').onclick = () => {
  if (canEditAvatar(session) && !avatarReader) $('avatar-file').click();
};
$('remove-avatar').onclick = () => {
  if (canEditAvatar(session) && !avatarReader) changeAvatar(null);
};
$('avatar-file').onchange = () => {
  const input = $('avatar-file'), file = input.files[0], s = session;
  input.value = '';
  if (!file || !settings.open || !canEditAvatar(s)) return;
  const mime = uploadMime(file);
  if (!mime) { label($('avatar-notice'), msg('imageLimit')); return; }
  cancelAvatarRead();
  const room = s.currentRoom.id, controller = s.controller;
  const reader = avatarReader = new FileReader();
  label($('avatar-notice'), msg('readingImage'));
  controls();
  reader.onloadend = () => {
    if (avatarReader !== reader) return;
    avatarReader = null;
    const image = uploadPayload(reader, mime);
    if (session === s && s.controller === controller && s.currentRoom?.id === room) {
      if (image) changeAvatar(image);
      else label($('avatar-notice'), msg('imageReadError'));
    } else label($('avatar-notice'), '');
    controls();
  };
  reader.readAsDataURL(file);
};
const thumbnailObserver = new IntersectionObserver(entries => {
  for (const entry of entries) {
    if (entry.isIntersecting && mediaRow(entry.target) && !entry.target.thumbnailAttempted) thumbnailQueue.add(entry.target);
    else thumbnailQueue.delete(entry.target);
  }
  pumpThumbnails();
}, {root: messages});
messages.addEventListener('scroll', pumpThumbnails);
function pumpThumbnails() {
  const s = session;
  if (!s?.guest || s.recovering || !s.currentRoom || s.busy || document.hidden ||
      (nativeMode ? !s.ready : !navigator.onLine)) return;
  for (const node of thumbnailQueue) {
    if (thumbnailActive >= 2) break;
    if (!mediaRow(node) || node.thumbnailAttempted) { thumbnailQueue.delete(node); continue; }
    const rect = node.getBoundingClientRect(), box = messages.getBoundingClientRect();
    if (!box.height || rect.bottom <= box.top || rect.top >= box.bottom) continue;
    thumbnailQueue.delete(node); thumbnailObserver.unobserve(node);
    node.thumbnailAttempted = true; thumbnailActive++;
    fetchThumbnail(node, s, s.guest);
  }
}
async function fetchThumbnail(node, owner, guest) {
  const epoch = roomEpoch, network = mediaEpoch, status = node.querySelector('.thumbnail-status'), image = node.querySelector('.thumbnail-image');
  label(status, msg('loadingThumbnail')); status.hidden = false;
  if (following) messages.scrollTop = messages.scrollHeight;
  try {
    const payload = JSON.parse(await guest.thumbnail(node.dataset.id));
    if (owner !== session || guest !== owner.guest || epoch !== roomEpoch || network !== mediaEpoch || (!nativeMode && !navigator.onLine) || !mediaRow(node)) return;
    node.thumbnailUrl = imageObjectUrl(payload, maxThumbnailBytes, jpegTypes);
    image.src = node.thumbnailUrl; image.hidden = !!node.imageUrl;
    status.hidden = true;
    if (following) messages.scrollTop = messages.scrollHeight;
  } catch { /* Old peers and posts may not offer a preview. */ }
  finally {
    if (mediaRow(node) && !node.thumbnailUrl) thumbnailUnavailable(node);
    thumbnailActive--; pumpThumbnails();
  }
}
async function viewImage(node, id, button, image, status) {
  status.hidden = true;
  if (node.imageUrl) {
    releaseImage(node); image.removeAttribute('src'); image.hidden = true;
    imageAction(node, msg('showImage')); return;
  }
  const owner = session, guest = owner?.guest, epoch = roomEpoch, network = mediaEpoch;
  if (node.imageLoading) return;
  if (!guest || owner.recovering) {
    label(status, msg('imageUnavailable')); status.hidden = false; return;
  }
  node.imageLoading = true; button.disabled = true; imageAction(node, msg('loadingImage'));
  try {
    const payload = JSON.parse(await guest.image(id));
    if (owner !== session || guest !== owner.guest || epoch !== roomEpoch || network !== mediaEpoch || !mediaRow(node)) return;
    node.imageUrl = imageObjectUrl(payload, maxImageBytes, imageTypes);
    image.src = node.imageUrl; image.hidden = false; imageAction(node, msg('hideImage'));
  } catch {
    if (owner === session && guest === owner.guest && epoch === roomEpoch && network === mediaEpoch && mediaRow(node)) {
      label(status, msg('imageUnavailable')); status.hidden = false;
    }
  } finally {
    if (!node.imageUrl) imageAction(node, msg('showImage'));
    node.imageLoading = false; button.disabled = false;
  }
}
function appendRichControls(node, m) {
  const refs = document.createElement('p'); refs.className = 'rich-context';
  const mentioned = document.createElement('span'); mentioned.className = 'mentioned'; label(mentioned, msg('mentioned'));
  const actions = document.createElement('details'); actions.className = 'rich-actions';
  const summary = document.createElement('summary'); label(summary, msg('messageActions'));
  const menu = document.createElement('div'); menu.className = 'rich-menu';
  actions.append(summary, menu);
  const owner = session;
  for (const [field, title] of [['reply_to', 'reply'], ['mentions', 'mention'], ['repost_of', 'repost']]) {
    const action = document.createElement('button'); action.type = 'button'; action.dataset.action = field; label(action, msg(title));
    action.hidden = field === 'mentions' && !m.sender_key;
    action.onclick = () => {
      if (owner !== session || !owner?.currentRoom || !node.isConnected) return;
      if (field === 'mentions') {
        if (!rich.mentions?.includes(m.sender_key) && (rich.mentions?.length ?? 0) >= 8) { error(msg('mentionLimit')); return; }
        rich = {...rich, mentions: [...new Set([...(rich.mentions ?? []), m.sender_key])]};
      } else {
        rich = {...rich, [field]: m.id};
        delete rich[field === 'reply_to' ? 'repost_of' : 'reply_to'];
      }
      actions.open = false;
      renderRichDraft(); controls(); draft.focus();
    };
    menu.append(action);
  }
  const imageButton = document.createElement('button'); imageButton.type = 'button'; imageButton.className = 'image-toggle';
  const thumbnail = document.createElement('img'); thumbnail.className = 'thumbnail-image'; thumbnail.alt = ''; thumbnail.hidden = true;
  const imageLabel = document.createElement('span'); imageLabel.className = 'image-action-label'; label(imageLabel, msg('showImage'));
  imageButton.append(thumbnail, imageLabel);
  const thumbnailStatus = document.createElement('p'); thumbnailStatus.className = 'rich-context thumbnail-status'; thumbnailStatus.setAttribute('role', 'status'); thumbnailStatus.hidden = true;
  thumbnail.onerror = () => { if (mediaRow(node) && node.thumbnailUrl) { releaseThumbnail(node); thumbnailUnavailable(node); } };
  const image = document.createElement('img'); image.className = 'message-image'; image.alt = String(msg('attachedImage')); image.hidden = true;
  const imageStatus = document.createElement('p'); imageStatus.className = 'rich-context image-status'; imageStatus.setAttribute('role', 'status'); imageStatus.hidden = true;
  imageButton.onclick = () => viewImage(node, m.id, imageButton, image, imageStatus);
  image.onerror = () => {
    if (!node.isConnected || !node.imageUrl) return;
    releaseImage(node); image.removeAttribute('src'); image.hidden = true;
    imageAction(node, msg('showImage')); label(imageStatus, msg('imageLoadError')); imageStatus.hidden = false;
  };
  node.insertBefore(actions, node.querySelector('.message-text'));
  node.append(refs, mentioned, imageButton, image, imageStatus, thumbnailStatus);
}
function renderMessages(records, avatars) {
  const list = $('messages');
  const atEnd = list.scrollHeight - list.clientHeight - list.scrollTop < 8;
  visibleMessages = new Map(records.map(m => [m.id, m]));
  visibleSenders = new Map(records.filter(m => m.sender_key).map(m => [m.sender_key, String(postAuthor(m))]));
  const nodes = new Map(Array.from(list.children, node => [node.dataset.id, node]));
  const avatarMap = avatars && typeof avatars === 'object' && !Array.isArray(avatars) ? avatars : null;
  const usedAvatars = new Set();
  let next = list.firstElementChild;
  for (const m of records) {
    let node = nodes.get(m.id);
    if (!node) {
      node = document.createElement('li');
      node.dataset.id = m.id;
      const b = document.createElement('button');
      b.type = 'button'; b.className = 'retract'; label(b, msg('withdraw'));
      const owner = session;
      b.onclick = () => { if (owner === session && node.isConnected) mutate(s => s.guest.retract(m.id)); };
      const text = document.createElement('p'); text.className = 'message-text'; text.dir = 'auto';
      const author = document.createElement('small'); author.dir = 'auto';
      const mine = document.createElement('span'); mine.className = 'mine'; label(mine, msg('mine'));
      const avatar = document.createElement('span');
      avatar.className = 'profile-avatar'; avatar.setAttribute('aria-hidden', 'true');
      const image = configureAvatar(document.createElement('img'));
      image.alt = ''; image.hidden = true; avatar.append(image);
      node.append(avatar, author, mine, b);
      if (!m.mine && m.sender_key) node.append(senderActions(owner, m.sender_key));
      node.append(text);
      appendRichControls(node, m);
    }
    nodes.delete(m.id);
    const key = m.sender_key;
    const data = avatarMap && typeof key === 'string' && avatarAuthorKey.test(key) && Object.hasOwn(avatarMap, key)
      ? avatarMap[key] : null;
    if (typeof data === 'string' && data && data.length <= maxAvatarBase64) {
      usedAvatars.add(data);
      if (!postAvatarUrls.has(data)) postAvatarUrls.set(data, avatarUrl(data));
    }
    showAvatar(node.children[0].firstChild, usedAvatars.has(data) ? postAvatarUrls.get(data) : null);
    label(node.children[1], postAuthor(m));
    node.children[2].hidden = !m.mine;
    node.children[3].hidden = !m.retractable;
    linkText(node.querySelector('.message-text'), m.text);
    const value = m.rich ?? {}, lines = richContext(value), refs = node.querySelector('.rich-context');
    label(refs, lines.join('\n')); refs.hidden = !lines.length;
    node.querySelector('.mentioned').hidden = !m.mentioned;
    node.querySelector('.image-toggle').hidden = !value.image;
    const image = node.querySelector('.message-image');
    image.alt = String(msg('attachedImage'));
    if (value.image) {
      if (!node.hasAttachment && !node.thumbnailAttempted) thumbnailObserver.observe(node);
    } else if (node.hasAttachment) {
      releaseMedia(node); image.removeAttribute('src'); image.hidden = true; imageAction(node, msg('showImage'));
      node.querySelector('.image-status').hidden = true; node.querySelector('.thumbnail-status').hidden = true;
    }
    node.hasAttachment = !!value.image;
    if (node !== next) list.insertBefore(node, next);
    next = node.nextElementSibling;
  }
  for (const node of nodes.values()) { releaseMedia(node); node.remove(); }
  for (const [data, url] of postAvatarUrls) {
    if (usedAvatars.has(data)) continue;
    if (url) URL.revokeObjectURL(url);
    postAvatarUrls.delete(data);
  }
  renderRichDraft(); renderMentions();
  $('empty').hidden = !!list.children.length;
  if (atEnd) list.scrollTop = list.scrollHeight;
}

function renderRooms(list, records) {
  const nodes = new Map(Array.from(list.children, n => [n.dataset.id, n]));
  let next = list.firstElementChild;
  for (const r of records) {
    let row = nodes.get(r.id);
    if (!row) {
      row = document.createElement('li'); row.dataset.id = r.id;
      const b = document.createElement('button'); b.type = 'button'; b.dataset.roomId = r.id;
      const title = document.createElement('strong'); title.dir = 'auto';
      b.append(title, document.createElement('small')); row.append(b);
      const owner = session;
      const settings = document.createElement('button');
      settings.type = 'button'; settings.className = 'room-settings'; settings.setAttribute('aria-haspopup', 'dialog');
      settings.onclick = () => { if (owner === session && row.isConnected) openPrefs(r.id); };
      b.oncontextmenu = e => { e.preventDefault(); settings.click(); };
      b.onkeydown = e => {
        if (e.key === 'ContextMenu' || (e.shiftKey && e.key === 'F10')) {
          e.preventDefault(); settings.click();
        }
      };
      row.append(settings);
      b.onclick = () => {
        if (owner === session && row.isConnected && !b.disabled && r.id !== session.room && confirmRoomChange()) {
          mutate(s => s.guest.enter(r.id), undefined, {changesRoomInvite: true});
        }
      };
    }
    nodes.delete(r.id);
    const b = row.firstElementChild;
    row.dataset.visibility = r.visibility;
    label(b.children[0], '#' + (r.alias || r.name));
    const devices = r.confirmed_devices;
    label(b.children[1], parts(msg(r.history ? 'shortHistory' : 'shortLive'),
      r.visibility === 'normal' ? msg(devices === 1 ? 'confirmedDevice' : 'confirmedDevices', devices) : visibilityLabel(r.visibility)));
    b.title = String(msg(r.history ? 'history' : 'live'));
    const settings = row.querySelector('.room-settings');
    const settingsName = String(msg('roomRowSettings', r.alias || r.name));
    settings.setAttribute('aria-label', settingsName);
    settings.title = settingsName;
    if (row !== next) {
      const focused = row.contains(document.activeElement) ? document.activeElement : null;
      list.insertBefore(row, next);
      if (focused && document.activeElement !== focused) focused.focus({preventScroll: true});
    }
    next = row.nextElementSibling;
  }
  for (const row of nodes.values()) row.remove();
}

function holdHostLock(peer) {
  if (!navigator.locks) throw new UiError(lockError);
  return new Promise((resolve, reject) => {
    const done = navigator.locks.request(`engawa-host:${peer.toLowerCase()}`, {ifAvailable: true}, lock => {
      if (!lock) throw new UiError(msg('hostInUse'));
      // stop() releases this only after the host has finished shutting down.
      return new Promise(finish => resolve(() => { finish(); return done; }));
    });
    done.catch(reject);
  });
}

async function startSession(s, source, controller, update) {
  const {module, lobby, direct, hostSeed} = source;
  const signal = controller.signal;
  if (nativeMode) {
    const {startNative} = await import('./native.js');
    return startNative(source.nativeToken, update, signal);
  }
  if (source.builtin) return module.join_public(update, signal);
  if (!hostSeed) return s.mode === 'lobby' ? module.join_lobby(lobby, update, signal) : module.join(direct, update, signal);
  s.release ??= await holdHostLock(source.route.peer);
  if (signal.aborted) throw new UiError(msg('cancelled'));
  return module.host_lobby(lobby, hostSeed, update, signal);
}

function connectingStatus(s) {
  const source = s.source;
  label($('status'), msg(nativeMode ? 'nativeConnecting' : source.builtin ? 'publicConnecting' : source.hostSeed ? 'hostConnecting' : s.mode === 'lobby' ? 'verandaConnecting' : 'roomConnecting'));
}

function connect(mode, release) {
  if (!invite || (mode === 'direct' && !session && (invite.checkingRoom || !invite.roomView || invite.roomView.visibility === 'blocked'))) return;
  retryMode = null;
  if (session) stop();
  error();
  const s = {source: invite, mode, room: null, rooms: [], hiddenRooms: [], controller: null, connected: false, ready: false, busy: false, guest: null, start: null, retryDelay: 0, release};
  session = s;
  beginAttempt(s);
}

function retrySession(s, immediate = false) {
  if (session !== s) return;
  s.restoreRoom = s.currentRoom?.id ?? null;
  retireAttempt(s);
  s.recovering = true;
  s.connected = s.roomConnected = s.ready = s.busy = false;
  s.canManage = false;
  // The draft belongs to the selected room, but the old transcript is no longer
  // authoritative once its connection is replaced.
  renderMessages([]);
  s.statusDetail = true;
  s.relay = null;
  s.relayLostAt = null;
  s.nextRestoreAttempt = 0;
  s.restoringRoom = false;
  connectingStatus(s);
  controls();
  scheduleRetry(s, immediate);
}

function scheduleRetry(s, immediate = false) {
  if (session !== s || s.controller) return;
  clearTimeout(s.retryTimer);
  const delay = immediate ? Math.max(0, 1_000 - (Date.now() - (s.lastAttemptAt ?? 0))) : s.retryDelay || 1_000;
  if (!immediate) s.retryDelay = Math.min(maxRetryDelay, delay * 2);
  s.retryTimer = setTimeout(() => {
    s.retryTimer = null;
    if (session === s && !document.hidden && navigator.onLine) beginAttempt(s);
  }, delay);
}

function restoreSelection(s) {
  if (session !== s || !s.guest || !s.restoreRoom || s.restoringRoom) return;
  const now = Date.now();
  const id = s.restoreRoom;
  const forbidden = s.closedRooms?.includes(id) || s.hiddenRooms.some(r => r.id === id && r.visibility === 'blocked');
  if (!forbidden && (document.hidden || !navigator.onLine)) return;
  if (forbidden || s.mode === 'direct') {
    // Known closure or blocking is authoritative. Otherwise keep waiting for
    // discovery: a long suspension or an absent holder must not lose the draft.
    s.restoreRoom = null;
    s.recovering = false;
    s.currentRoom = null;
    s.room = null;
    s.retryDelay = 0;
    label($('status'), s.lastStatus);
    $('draft').value = '';
    renderMessages([]);
    resetPortableTrip();
    resetModeration();
    s.moderation = null;
    error();
    controls();
  } else if (now >= s.nextRestoreAttempt && [...s.rooms, ...s.hiddenRooms].some(r => r.id === id)) {
    const controller = s.controller;
    s.restoringRoom = true;
    s.nextRestoreAttempt = now + 2_000;
    s.guest.enter(id).catch(() => {
      // Metadata may have changed while entering. Reconsider on the next snapshot.
    }).finally(() => {
      if (session === s && s.controller === controller) s.restoringRoom = false;
    });
  }
}

function applySnapshot(s, snapshot) {
  s.lastUpdate = Date.now();
  if (snapshot.closed) {
    if (snapshot.retryable) {
      retrySession(s);
      return;
    }
    const mode = s.mode;
    stop();
    retryMode = mode;
    label($('status'), diagnostic(snapshot.status, msg('offline')));
    controls();
    return;
  }
  s.connected = snapshot.connected;
  s.roomConnected = snapshot.roomConnected;
  s.statusDetail = snapshot.statusDetail;
  s.ready = nativeMode || s.source.builtin ? snapshot.ready : snapshot.connected;
  if (nativeMode) {
    s.source.label = snapshot.veranda;
    s.nativeOffline = snapshot.nativeOffline;
    s.nativeLobbyInvite = snapshot.nativeLobbyInvite;
    s.nativeRoomInvite = snapshot.nativeRoomInvite;
    if (!snapshot.nativeOffline) {
      label($('posting-as'), snapshot.identity?.name
        ? (snapshot.identity.trip ? msg('withTrip', snapshot.identity.name) : snapshot.identity.name)
        : msg('anonymous'));
    }
  }
  s.publicInvite = snapshot.publicInvite;
  s.archive = snapshot.archive;
  s.relay = snapshot.relay;
  s.lastStatus = snapshot.status;
  s.relayLostAt = s.relay ? null : s.relayLostAt ?? s.lastUpdate;
  if (Array.isArray(snapshot.rooms)) {
    s.hasDirectory = true;
    s.rooms = snapshot.rooms;
    s.hiddenRooms = snapshot.hiddenRooms ?? [];
    s.closedRooms = snapshot.closedRooms ?? [];
    renderRooms($('rooms'), s.rooms); renderRooms($('hidden-rooms'), s.hiddenRooms);
    $('no-hidden-rooms').hidden = !!s.hiddenRooms.length;
    label($('hidden-count'), String(s.hiddenRooms.length));
  }
  const active = snapshot.currentRoom;
  if (s.restoreRoom && !active) {
    restoreSelection(s);
    if (s.restoreRoom) { controls(); return; }
  }
  if (s.currentRoom?.id !== active?.id) {
    closeSettings(false);
    if (!active && snapshot.hiddenRooms?.some(r => r.id === s.currentRoom?.id && r.visibility === 'blocked') && Array.isArray(snapshot.rooms)) s.mode = 'lobby';
    $('draft').value = '';
    resetRichRoom();
    $('rename-form').reset();
    $('messages').replaceChildren();
    resetPortableTrip();
    resetModeration();
    s.moderation = null;
    s.scrollEnd = true;
  }
  if (s.recovering) error();
  s.restoreRoom = null;
  s.recovering = false;
  // A flap that fails immediately after joining must still increase retry backoff.
  if (s.lastUpdate - s.lastAttemptAt >= 20_000) s.retryDelay = 0;
  s.currentRoom = active;
  s.avatarChoice = active ? snapshot.avatar : null;
  if (active) renderRules(s, snapshot.moderation);
  s.canManage = snapshot.canManage;
  s.endpoint = snapshot.endpoint;
  if (Array.isArray(snapshot.rooms)) s.room = snapshot.room;
  label($('status'), snapshot.status);
  renderMessages(snapshot.messages, active ? snapshot.avatars : null);
  controls();
}

async function beginAttempt(s) {
  if (session !== s || s.controller) return;
  const controller = new AbortController(), source = s.source;
  s.controller = controller;
  s.lastUpdate = s.resumeAt = s.lastAttemptAt = Date.now();
  connectingStatus(s);
  controls();
  try {
    await closing;
    if (session !== s || s.controller !== controller) return;
    if (closeFailed) throw new UiError(msg('previousConnection'));
    if (s.recovering && s.mode === 'direct') {
      const view = JSON.parse(await source.module.invite_room_view(source.direct));
      if (session !== s || s.controller !== controller) return;
      if (view.visibility === 'blocked' || view.closed) {
        stop();
        label($('status'), msg('offline'));
        return;
      }
    }
    s.start = startSession(s, source, controller, data => {
      if (session !== s || s.controller !== controller) return;
      const snapshot = nativeMode ? data : JSON.parse(data);
      if (s.guest) applySnapshot(s, snapshot);
      else s.pendingSnapshot = snapshot;
    });
    const guest = await s.start;
    if (session !== s || s.controller !== controller) return;
    s.guest = guest;
    s.avatar = nativeMode ? image => guest.avatar(image)
      : image => guest.avatar(image === null ? undefined : JSON.stringify(image));
    const snapshot = s.pendingSnapshot;
    s.pendingSnapshot = null;
    if (snapshot) applySnapshot(s, snapshot);
    if (session !== s || s.controller !== controller) return;
    guest.resume();
    controls();
  } catch (e) {
    if (session !== s || s.controller !== controller) return;
    if (s.recovering && !closeFailed) {
      retrySession(s);
      error(diagnostic(e));
    } else {
      retryMode = s.mode;
      stop();
      label($('status'), msg(nativeMode ? 'nativeFailed' : source.builtin ? 'publicFailed' : source.hostSeed ? 'hostFailed' : s.mode === 'lobby' ? 'verandaFailed' : 'roomFailed'));
      error(diagnostic(e));
      controls();
    }
  }
}

function resumeSession() {
  refreshInviteRoom();
  const s = session;
  if (!s || document.hidden) return;
  if (nativeMode) {
    if (s.guest) {
      // Another tab may have changed the local node's selected room.
      s.ready = false;
      s.guest.resume();
      controls();
    }
    return;
  }
  if (!navigator.onLine) return;
  const now = Date.now();
  if (s.guest) {
    if (now >= s.resumeAt && now - s.resumeAt < 1_000) return;
    s.resumeAt = now;
    s.guest.resume();
    restoreSelection(s);
  } else if (s.recovering && !s.controller) {
    scheduleRetry(s, true);
  } else if (s.controller) s.resumeAt = now;
}

let watchdogAt = Date.now();
setInterval(() => {
  const now = Date.now(), elapsed = now - watchdogAt;
  watchdogAt = now;
  const s = session;
  if (!s || nativeMode || document.hidden || !navigator.onLine) return;
  if (elapsed > 15_000 || elapsed < 0) {
    resumeSession();
    return;
  }
  if (s.start && now - Math.max(s.lastUpdate, s.resumeAt) >= watchdogWindow) {
    retrySession(s, true);
  } else if (s.guest && s.relayLostAt != null && now - Math.max(s.relayLostAt, s.resumeAt) >= watchdogWindow) {
    retrySession(s, true);
  } else if (s.recovering && !s.controller && !s.retryTimer) {
    scheduleRetry(s);
  } else if (s.restoreRoom) restoreSelection(s);
}, 5_000);

async function mutate(action, accepted, {needsConnection = true, changesRoomInvite = false, onFailure} = {}) {
  const s = session;
  if (!s?.guest || s.recovering || ((nativeMode || needsConnection) && !s.ready) || s.busy) return false;
  const controller = s.controller;
  if (nativeMode && changesRoomInvite) s.nativeRoomInvite = '';
  s.busy = true; error(); controls();
  let ok = false;
  try {
    await action(s);
    ok = session === s && s.controller === controller;
    if (ok && accepted) accepted(s);
  } catch (e) {
    if (session === s && s.controller === controller) {
      if (onFailure) onFailure(e);
      else if (prefs.open) label($('pref-notice'), diagnostic(e));
      else if (createDialog.open) label($('create-error'), diagnostic(e));
      else if (manage.open) label($('manage-notice'), diagnostic(e));
      else error(diagnostic(e));
    }
  } finally {
    if (session === s && s.controller === controller) { s.busy = false; controls(); }
  }
  return ok;
}

publicButton.onclick = () => {
  if (pickerBusy) return;
  if (invite?.builtin && session) dismissPicker();
  else openLocal({id: publicVeranda.id});
};
$('show-picker').onclick = () => openPicker();
$('close-picker').onclick = () => dismissPicker();
dialog.addEventListener('cancel', event => { event.preventDefault(); dismissPicker(); });
$('new-veranda').onsubmit = e => {
  e.preventDefault();
  const name = $('new-veranda-name').value.trim();
  if (!name || utf8.encode(name).length > 96) {
    pickerError(msg('invalidVerandaName')); return;
  }
  if (!$('picker').hidden) openLocal({newName: name});
};
$('save-veranda').onclick = async () => {
  const s = session, source = invite;
  if (!s?.guest || !s.connected || source.id === publicVeranda.id || source.hostSeed || s.saving || s.saved) return;
  s.saving = true; error(); controls();
  try {
    await saveJoined(source.id, source.data.veranda, source.route);
    if (session !== s) return;
    s.saved = true;
    source.forgotten = false;
    label($('veranda-notice'), msg('verandaSaved'));
  } catch {
    if (session === s) error(storageError);
  } finally {
    if (session === s) { s.saving = false; controls(); }
  }
};
function lobbyLink() {
  if (!session?.guest || session.recovering || !session.ready) return '';
  if (nativeMode) return session.nativeLobbyInvite ?? '';
  const route = invite.builtin ? session.publicInvite : invite.route;
  return route ? inviteLink(route) : '';
}

function inviteLink(route) {
  return cleanBase() + '#' + new URLSearchParams(route);
}

function directLink() {
  const s = session, room = s?.currentRoom;
  if (!s?.guest || !room || s.recovering) return '';
  if (nativeMode) return s.ready ? s.nativeRoomInvite ?? '' : '';
  if (!s.relay) return '';
  const route = invite.builtin ? s.publicInvite : invite.route;
  if (!route) return '';
  const fields = {v: room.owner ? route.v + 2 : route.v, room: room.id, name: room.name,
    history: room.history ? 1 : 0, peer: s.endpoint, relay: s.relay};
  if (route.v === 2) Object.assign(fields, {key: route.key, veranda: route.veranda});
  if (s.mode === 'direct' && !room.owner) Object.assign(fields, {peer: route.peer, relay: route.relay});
  if (room.owner) fields.owner = JSON.stringify(room.owner);
  return inviteLink(fields);
}

$('share-room').onclick = async () => {
  const link = directLink();
  if (!link) return;
  $('room-link').hidden = false;
  $('room-link').value = link;
  try { await navigator.clipboard.writeText(link); }
  catch { if (directLink() === link) { $('room-link').focus(); $('room-link').select(); } }
};
$('closed-room-lobby').onclick = () => connect('lobby');
$('rename-name').oninput = controls;
function closeManage(restore = true) {
  manageId = null;
  manage.close();
  $('rename-form').reset();
  if (restore && settings.open) ($('room-management').hidden ? $('close-settings') : $('room-management')).focus();
}
function managedRoom() {
  const room = session?.currentRoom;
  return manage.open && session?.canManage && room?.id === manageId ? room : null;
}
$('room-management').onclick = () => {
  const room = session?.currentRoom;
  if (!settings.open || !room || !session.canManage || manage.open) return;
  manageId = room.id;
  label($('manage-notice'), '');
  label($('manage-room-name'), '#' + (room.alias || room.name));
  manage.showModal();
  syncNav();
  controls();
  $('rename-name').focus();
};
$('manage-done').onclick = () => closeManage();
manage.oncancel = e => { e.preventDefault(); closeManage(); };
$('rename-form').onsubmit = event => {
  event.preventDefault();
  const room = managedRoom(), name = $('rename-name').value.trim();
  if (room && name) {
    label($('manage-notice'), '');
    mutate(s => s.guest.rename_room(room.id, name), () => $('rename-form').reset(),
      {needsConnection: false, changesRoomInvite: true});
  }
};
$('close-room').onclick = () => {
  const room = managedRoom();
  if (room && window.confirm(msg('closeConfirm', room.name)) && managedRoom()?.id === room.id) {
    label($('manage-notice'), '');
    mutate(s => s.guest.close_room(room.id), undefined, {needsConnection: false, changesRoomInvite: true});
  }
};

$('share-veranda').onclick = async () => {
  const s = session;
  const link = lobbyLink();
  if (!link) return;
  $('share-link').value = link;
  $('manual-share').hidden = false;
  try {
    await navigator.clipboard.writeText(link);
    if (session === s && $('share-link').value === link) label($('veranda-notice'), msg('copied'));
  } catch {
    if (session !== s || $('share-link').value !== link) return;
    if (!dialog.open) { $('share-link').focus(); $('share-link').select(); }
    label($('veranda-notice'), msg('manualCopy'));
  }
};
$('join').onclick = () => connect(invite?.direct ? 'direct' : 'lobby');
$('retry').onclick = () => {
  if (nativeMode && session?.guest) session.guest.resume();
  else if (session) retrySession(session, true);
  else connect(retryMode);
};
$('open-lobby').onclick = () => connect('lobby');
$('back-to-lobby').onclick = leaveRoom;
$('leave').onclick = async () => {
  if (navSkip || navLock || !confirmDisconnect()) return;
  const view = revision;
  await unwind(0);
  if (view !== revision) return;
  history.replaceState(null, '', cleanBase());
  setView(null, true);
  $('picker-title').focus();
};
$('name').oninput = controls;
$('create').onsubmit = e => {
  e.preventDefault();
  const name = $('name').value.trim(), history = $('history').value === 'on';
  if (!name || $('create').querySelector('button').disabled || !confirmRoomChange()) return;
  label($('create-error'), '');
  mutate(s => s.guest.create(name, history), () => {
    $('create').reset();
    if (createDialog.open) createDialog.close();
    $('room-name').focus();
  }, {changesRoomInvite: true});
};
for (const list of [$('rooms'), $('hidden-rooms')]) {
  list.onkeydown = e => {
    if ((e.key !== 'ArrowDown' && e.key !== 'ArrowUp') || !e.target.matches('button[data-room-id]')) return;
    const items = Array.from(list.querySelectorAll('button[data-room-id]:not(:disabled)'));
    const next = items[items.indexOf(e.target) + (e.key === 'ArrowDown' ? 1 : -1)];
    e.preventDefault();
    next?.focus();
  };
}
draft.oninput = () => { dismissedMention = null; controls(); };
draft.onkeydown = e => {
  if (e.isComposing || composing) return;
  if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) { e.preventDefault(); $('compose').requestSubmit(); return; }
  if (!mentionState) return;
  if (e.key === 'Escape') { e.preventDefault(); closeMentions(true); }
  else if (e.key === 'Enter' && !e.shiftKey && !e.altKey) { e.preventDefault(); chooseMention(mentionState.items[mentionState.index].key); }
  else if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
    e.preventDefault(); highlightMention((mentionState.index + mentionState.items.length + (e.key === 'ArrowDown' ? 1 : -1)) % mentionState.items.length);
  }
};
$('send').onpointerdown = e => { if (document.activeElement === draft) e.preventDefault(); };
$('compose').onsubmit = e => {
  e.preventDefault();
  if ($('send').disabled) return;
  const text = $('draft').value, value = rich, epoch = roomEpoch, selection = imageSelection;
  const payload = value.image && !removeImageMetadata.checked
    ? {...value, image: {...value.image, keep_metadata: true}} : value;
  mutate(s => hasRich(payload)
    ? s.guest.send_rich(text, postingHandle || undefined, postingTrip, JSON.stringify(payload))
    : s.guest.send(text, postingHandle || undefined, postingTrip), () => {
    if (epoch !== roomEpoch) return;
    if ($('draft').value === text) $('draft').value = '';
    if (rich === value && selection === imageSelection) clearRich();
  });
};
function traverse(state) {
  const local = state?.engawa === pageKey;
  // A new fragment navigation creates an unstamped entry immediately after the
  // current one. Record its physical position before validation, even if rejected.
  cursor = local ? state.index : cursor + 1;
  if (!local) history.replaceState({engawa: pageKey, view: -1, index: cursor}, '');
  if (navSkip > 0) {
    --navSkip;
    navWaiters.shift()?.();
    return;
  }
  ++routeRequest;
  pendingRoute = null;
  if (ours(state)) {
    if (state.pos < trail.length) navigateBack(state.pos);
    else if (state.pos > trail.length) navigateForward(state.pos, state.kind);
  } else if (local && state.pos > 0 && cursor > baseIndex + trail.length) {
    // Forward into a discarded view must not move the base of the live stack.
    restoreEntry();
  } else prepare();
}
window.addEventListener('popstate', event => traverse(event.state));
window.addEventListener('hashchange', () => {
  if (history.state?.engawa === pageKey || pendingRoute === location.href) return;
  traverse(history.state);
});
window.addEventListener('pageshow', resumeSession);
window.addEventListener('online', () => { resumeSession(); pumpThumbnails(); });
window.addEventListener('offline', () => {
  if (nativeMode) return;
  mediaEpoch++;
  // Let the active endpoint observe the loss, but never start a new endpoint while offline.
  session?.guest?.resume();
});
navigator.connection?.addEventListener('change', resumeSession);
prepare();
