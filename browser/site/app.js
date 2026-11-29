import {listVerandas, getVeranda, saveJoined, saveOwned, renameVeranda, forgetVeranda} from './verandas.js';

const $ = id => document.getElementById(id);
const utf8 = new TextEncoder();
const invalid = '招待リンクが正しくありません。招待した人から新しいリンクを受け取ってください。';
const publicName = 'みんなの縁側';
const storageError = 'このブラウザーの縁側一覧を読み書きできませんでした。サイトデータの保存を許可して、もう一度お試しください。';
const lockError = 'このブラウザーでは安全にホストできません。Web Locks に対応したブラウザーで開いてください。';
let runtime, invite, session, retryMode, revision = 0;
let closing = Promise.resolve();
let closeFailed = false;

function label(node, value) {
  if (node.textContent !== value) node.textContent = value;
}

function error(message = '') {
  label($('error'), message);
  $('error').hidden = !message;
}

function parseInviteUrl(url) {
  const hash = url.hash;
  if (!hash) throw new Error(invalid);
  if (hash.length > 2048 || url.search || url.username || url.password) throw new Error(invalid);
  const params = new URLSearchParams(hash.slice(1)), version = params.get('v');
  if (version !== '1' && version !== '2') throw new Error(invalid);
  const lobby = params.get('kind') === 'lobby';
  const keys = lobby ? ['v', 'kind', 'peer', 'relay'] : ['v', 'room', 'name', 'history', 'peer', 'relay'];
  if (version === '2') keys.push('veranda', 'key');
  if ([...params].length !== keys.length || keys.some(key => !params.has(key))) throw new Error(invalid);
  const route = {v: Number(version), peer: params.get('peer'), relay: params.get('relay')};
  if (version === '2') {
    route.veranda = params.get('veranda');
    route.key = params.get('key');
  }
  if (lobby) return {...route, kind: 'lobby'};
  if (!['0', '1'].includes(params.get('history'))) throw new Error(invalid);
  return {...route, room: params.get('room'), name: params.get('name'), history: params.get('history') === '1'};
}

async function loadRuntime() {
  if (!window.isSecureContext) throw new Error('安全な接続（HTTPS）で開いてください。');
  if (!runtime) {
    runtime = import('./pkg/engawa_browser.js').then(async module => {
      await module.default();
      return module;
    }).catch(() => {
      runtime = undefined;
      throw new Error('参加機能を読み込めませんでした。ページを再読み込みしてください。');
    });
  }
  return runtime;
}

function policy(history) {
  return history ? '履歴あり · このブラウザーに直近7日・最大200件を保存し、同じ部屋の参加者と同期します。' : '履歴なし · 発言は保存せず、入室中に届いたものだけを表示します。';
}

function controls() {
  const s = session, ready = !!s?.guest && s.connected;
  const lobby = s ? s.mode === 'lobby' : invite?.data.kind === 'lobby';
  const inRoom = !!s?.guest && (!lobby || !!s.room);
  const info = lobby ? s?.rooms.find(r => r.id === s.room) : invite?.data;
  const veranda = invite?.data.veranda;
  const display = invite?.label ?? veranda ?? publicName;
  label($('veranda-name'), invite ? display : '縁側');
  label($('room-name'), info ? '#' + info.name : lobby ? display : 'engawa への招待');
  label($('directory-title'), veranda ? 'この縁側の部屋' : '公開の部屋');
  label($('visibility'), veranda
    ? '招待制です。部屋のリンクでも、この縁側全体に入れます。受け取った人はどの招待リンクも転送できます。'
    : invite ? 'みんなの縁側の部屋は公開です。' : '');
  label($('policy'), info ? policy(info.history) : '');
  $('help').hidden = !invite || !!s;
  $('host-note').hidden = !invite || (!!s && !invite.hostSeed);
  label($('host-note'), invite?.hostSeed ? 'この端末がホストです。友だちを迎えるには、この縁側を開いたままにしてください。'
    : lobby ? '招待した人がこの縁側を開いている間に接続できます。参加前には接続しません。'
    : '部屋に直接参加するには、招待した人がこの部屋を開いている必要があります。「ロビーへ」なら、この縁側の別の部屋も選べます。');
  $('save-veranda').hidden = !(ready && invite?.external);
  $('save-veranda').disabled = !!s?.saving || !!s?.saved;
  $('saving-note').hidden = $('save-veranda').hidden;
  $('share-veranda').hidden = !ready;
  if (!ready) {
    $('manual-share').hidden = true;
    $('share-link').value = '';
  }
  $('join').hidden = !!s || (!!retryMode && !(retryMode === 'lobby' && invite?.direct));
  $('join').disabled = !invite;
  label($('join'), veranda ? 'おじゃまする' : lobby ? 'ロビーに参加する' : '参加する');
  $('open-lobby').hidden = !invite?.direct || lobby || retryMode === 'lobby';
  $('open-lobby').disabled = !!s?.busy;
  label($('open-lobby'), s?.guest ? 'この部屋を退室してロビーへ' : 'ロビーへ');
  $('retry').hidden = s ? !s.guest || s.connected : !retryMode;
  label($('retry'), (s?.mode || retryMode) === 'lobby' ? 'ロビーに接続し直す' : '部屋に接続し直す');
  $('leave').hidden = !s;
  label($('leave'), !s?.guest ? '接続をやめる' : lobby ? 'ロビーから切断' : '退室');
  $('back-to-lobby').hidden = !(inRoom && lobby);
  $('back-to-lobby').disabled = !!s?.busy;
  $('directory').hidden = !(s?.guest && lobby && !s.room);
  const browsing = ready && lobby && !s.room && !s.busy;
  for (const b of $('rooms').querySelectorAll('button')) b.disabled = !browsing;
  $('create').querySelector('button').disabled = !browsing || !$('name').value.trim();
  $('chat').hidden = !inRoom;
  const text = $('draft').value, length = utf8.encode(text).length;
  label($('size'), `${length} / 1024 バイト`);
  $('send').disabled = !inRoom || !ready || s.busy || !text.trim() || length > 1024;
  for (const b of $('messages').querySelectorAll('.retract:not([hidden])')) b.disabled = !inRoom || !ready || s.busy;
}

function stop() {
  const old = session;
  session = null;
  if (old) {
    old.controller.abort();
    // join can still be resolving when the user leaves. Close that handle, too.
    if (old.start) {
      closing = old.start.then(guest => guest.close(), () => {}).then(() => old.release?.(), () => {
        // The endpoint did not confirm shutdown. Retain any host lock until the page exits.
        closeFailed = true;
        if (!session) error('切断を確認できません。ページを再読み込みしてください。');
      });
    }
  }
  $('draft').value = '';
  $('rooms').replaceChildren();
  label($('veranda-notice'), '');
  $('create').reset();
  $('create').closest('details').open = false;
  $('messages').replaceChildren();
  $('empty').hidden = false;
  controls();
}

function beginView(picker) {
  ++revision;
  invite = null;
  retryMode = null;
  stop();
  error();
  $('verandas').replaceChildren();
  $('no-verandas').hidden = true;
  $('picker').hidden = !picker;
  $('connection').hidden = picker;
  $('show-picker').hidden = picker;
  return revision;
}

function cleanBase() {
  return location.origin + location.pathname;
}

function checkedInvite(module, data) {
  const {v, peer, relay, veranda, key} = data;
  const route = {v, kind: 'lobby', peer, relay};
  if (v === 2) Object.assign(route, {veranda, key});
  const direct = data.kind === 'lobby' ? null : JSON.stringify(data);
  const lobby = JSON.stringify(direct ? route : data);
  try {
    if (direct) module.validate_invite(direct);
    const id = module.veranda_id(lobby);
    return {module, data, direct, lobby, route, id};
  } catch { throw new Error(invalid); }
}

async function prepare() {
  const url = new URL(location.href);
  if (!url.hash && !url.search && !url.username && !url.password) return showPicker();
  const current = beginView(false);
  label($('status'), '招待リンクを確認しています…');
  try {
    const data = parseInviteUrl(url);
    const module = await loadRuntime();
    if (revision !== current) return;
    invite = {...checkedInvite(module, data), external: true};
    label($('status'), '未接続 · 内容を確認して参加してください。');
    controls();
  } catch (e) {
    if (revision !== current) return;
    label($('status'), '未接続');
    error(e.message);
  }
}

async function showPicker(message = '') {
  const current = beginView(true);
  label($('status'), '未接続 · 保存した縁側を読み込んでいます…');
  try {
    const entries = await listVerandas();
    if (current !== revision) return;
    for (const entry of entries) {
      const row = document.createElement('li');
      row.dataset.id = entry.id;
      const title = document.createElement('strong');
      title.dir = 'auto';
      title.textContent = entry.label;
      const meta = document.createElement('small');
      meta.textContent = (entry.owned ? 'この端末がホスト' : '参加先') + ' · ' + (entry.id === 'public' ? '公開' : entry.id.slice(-8));
      const actions = document.createElement('div');
      actions.className = 'actions';
      for (const [action, text] of [['open', '開く'], ['rename', '名前を変更'], ['forget', '忘れる']]) {
        const button = document.createElement('button');
        button.type = 'button'; button.dataset.action = action; button.textContent = text;
        button.onclick = () => { if (current === revision) pickerAction(entry, action); };
        actions.append(button);
      }
      row.append(title, meta, actions);
      $('verandas').append(row);
    }
    $('no-verandas').hidden = entries.length !== 0;
    label($('status'), '未接続');
    if (message) error(message);
  } catch {
    if (current === revision) { label($('status'), '未接続'); error(storageError); }
  }
}

async function pickerAction(entry, action) {
  if (action === 'open') return openLocal({id: entry.id});
  let change;
  if (action === 'rename') {
    const alias = window.prompt('この端末での表示名（96バイト以内）', entry.label)?.trim();
    if (alias == null) return;
    if (!alias || utf8.encode(alias).length > 96 || /[\u0000-\u001f\u007f]/u.test(alias)) {
      error('表示名は制御文字を含まない1〜96バイトで入力してください。'); return;
    }
    change = renameVeranda(entry.id, alias);
  } else {
    const warning = entry.owned ? 'この端末のホスト鍵も失われ、同じホストとして開き直せません。' : '';
    if (!window.confirm(`「${entry.label}」をこの端末の一覧から忘れますか？${warning}保存済みの発言履歴、他の参加者やそのコピーは消えません。`)) return;
    change = forgetVeranda(entry.id);
  }
  const current = beginView(true);
  label($('status'), '一覧を更新しています…');
  try {
    await change;
    if (revision === current) showPicker();
  } catch {
    if (revision === current) showPicker(storageError);
  }
}

function localInvite(module, record, id) {
  const bad = '保存した縁側の情報が一致しません。一覧から忘れて、新しい招待を受け取ってください。';
  if (!record || record.id !== id || typeof record.owned !== 'boolean' || record.invite?.kind !== 'lobby') throw new Error(bad);
  const checked = checkedInvite(module, record.invite);
  if (checked.id !== id || (record.owned
    ? record.invite.v !== 2 || !/^[a-f0-9]{64}$/.test(record.hostSeed) || record.hostSeed === record.invite.key
    : record.hostSeed !== null)) throw new Error(bad);
  return {...checked, label: record.label, hostSeed: record.hostSeed};
}

async function openLocal({id, newName}) {
  const current = beginView(false);
  label($('status'), newName ? '招待制の縁側を作っています…' : '保存した縁側を開いています…');
  try {
    const module = await loadRuntime();
    if (revision !== current) return;
    let source;
    if (newName) {
      if (!navigator.locks) throw new Error(lockError);
      const created = JSON.parse(module.new_veranda(newName));
      source = localInvite(module, {...created, label: newName, owned: true}, created.id);
      await saveOwned(source.id, newName, source.route, source.hostSeed).catch(() => { throw new Error(storageError); });
    } else {
      const record = await getVeranda(id).catch(() => { throw new Error(storageError); });
      if (revision !== current) return;
      source = localInvite(module, record, id);
    }
    if (revision !== current) return;
    if (newName) $('new-veranda').reset();
    invite = source;
    connect('lobby');
  } catch (e) {
    if (revision !== current) return;
    label($('status'), '未接続');
    error(e.message || '縁側を開けませんでした。');
  }
}

function renderMessages(records) {
  const list = $('messages');
  const atEnd = list.scrollHeight - list.clientHeight - list.scrollTop < 8;
  const nodes = new Map(Array.from(list.children, node => [node.dataset.id, node]));
  let next = list.firstElementChild;
  for (const m of records.slice(-200)) {
    let node = nodes.get(m.id);
    if (!node) {
      node = document.createElement('li');
      node.dataset.id = m.id;
      const b = document.createElement('button');
      b.type = 'button'; b.className = 'retract'; b.textContent = '取り消す';
      const owner = session;
      b.onclick = () => { if (owner === session && node.isConnected) mutate(s => s.guest.retract(m.id)); };
      const text = document.createElement('p'); text.dir = 'auto';
      node.append(document.createElement('small'), b, text);
    }
    nodes.delete(m.id);
    label(node.children[0], m.mine ? '自分' : (m.author || '匿名'));
    node.children[1].hidden = !m.mine;
    label(node.children[2], m.text);
    if (node !== next) list.insertBefore(node, next);
    next = node.nextElementSibling;
  }
  for (const node of nodes.values()) node.remove();
  $('empty').hidden = !!list.children.length;
  if (atEnd) list.scrollTop = list.scrollHeight;
}

function renderRooms(records) {
  const list = $('rooms'), nodes = new Map(Array.from(list.children, n => [n.dataset.id, n]));
  let next = list.firstElementChild;
  for (const r of records) {
    let row = nodes.get(r.id);
    if (!row) {
      row = document.createElement('li'); row.dataset.id = r.id;
      const b = document.createElement('button'); b.type = 'button'; b.dataset.roomId = r.id;
      const title = document.createElement('strong'); title.dir = 'auto';
      b.append(title, document.createElement('small')); row.append(b);
      const owner = session;
      b.onclick = () => { if (owner === session && row.isConnected) mutate(s => s.guest.enter(r.id)); };
    }
    nodes.delete(r.id);
    const b = row.firstElementChild;
    label(b.children[0], '#' + r.name);
    label(b.children[1], (r.history ? '履歴あり · 直近7日・最大200件' : 'その場だけ · 履歴なし') + (r.active ? ' · 最近活動あり' : ' · 最近の活動なし'));
    if (row !== next) list.insertBefore(row, next);
    next = row.nextElementSibling;
  }
  for (const row of nodes.values()) row.remove();
  $('no-rooms').hidden = !!records.length;
  label($('no-rooms'), 'まだ部屋が見つかっていません。新しく作ることもできます。');
}

function holdHostLock(peer) {
  if (!navigator.locks) throw new Error(lockError);
  return new Promise((resolve, reject) => {
    const done = navigator.locks.request(`engawa-host:${peer.toLowerCase()}`, {ifAvailable: true}, lock => {
      if (!lock) throw new Error('この縁側は別のタブで開いています。そちらを閉じてから接続し直してください。');
      // stop() releases this only after the host has finished shutting down.
      return new Promise(finish => resolve(() => { finish(); return done; }));
    });
    done.catch(reject);
  });
}

async function startSession(s, source, update) {
  const {module, lobby, direct, hostSeed} = source;
  const signal = s.controller.signal;
  if (!hostSeed) return s.mode === 'lobby' ? module.join_lobby(lobby, update, signal) : module.join(direct, update, signal);
  s.release = await holdHostLock(source.route.peer);
  if (signal.aborted) throw new Error('接続を中止しました。');
  return module.host_lobby(lobby, hostSeed, update, signal);
}

async function connect(mode) {
  if (!invite) return;
  retryMode = null;
  stop();
  error();
  const source = invite;
  const isLobby = mode === 'lobby';
  const s = {mode, room: null, rooms: [], controller: new AbortController(), connected: false, busy: false, guest: null, start: null};
  session = s;
  label($('status'), source.hostSeed ? 'この端末でロビーを開いています…' : isLobby ? 'ロビーに接続中 · 招待した人がこの縁側を開いている必要があります。' : '接続中 · 招待した人が部屋を開いているか確認してください。');
  controls();
  try {
    await closing;
    if (session !== s) return;
    if (closeFailed) throw new Error('前の接続の終了を確認できません。ページを再読み込みしてください。');
    s.start = startSession(s, source, data => {
      if (session !== s) return;
      const snapshot = JSON.parse(data);
      s.connected = snapshot.connected;
      if (isLobby) {
        if (s.room !== snapshot.room) $('draft').value = '';
        s.room = snapshot.room;
        s.rooms = snapshot.rooms;
        renderRooms(s.rooms);
      }
      label($('status'), snapshot.status);
      renderMessages(snapshot.messages);
      controls();
    });
    const guest = await s.start;
    if (session !== s) return;
    s.guest = guest;
    controls();
  } catch (e) {
    if (session !== s) return;
    retryMode = mode;
    stop();
    label($('status'), source.hostSeed ? 'この端末でロビーを開けませんでした。' : isLobby ? 'ロビーに接続できませんでした。招待した人がオンラインか確認して、接続し直してください。' : '接続できませんでした。招待した人が部屋にいるか確認し、接続し直してください。');
    error(String(e));
  }
}

async function mutate(action, accepted, needsConnection = true) {
  const s = session;
  if (!s?.guest || (needsConnection && !s.connected) || s.busy) return;
  s.busy = true; error(); controls();
  try {
    await action(s);
    if (session === s && accepted) accepted();
  } catch (e) {
    if (session === s) error(String(e));
  } finally {
    if (session === s) { s.busy = false; controls(); }
  }
}

$('show-picker').onclick = () => {
  history.replaceState(null, '', cleanBase());
  showPicker();
};
$('new-veranda').onsubmit = e => {
  e.preventDefault();
  const name = $('new-veranda-name').value.trim();
  if (!name || utf8.encode(name).length > 96) {
    error('縁側の名前は1〜96バイトで入力してください。'); return;
  }
  if (!$('picker').hidden) openLocal({newName: name});
};
$('save-veranda').onclick = async () => {
  const s = session, source = invite;
  if (!s?.guest || !s.connected || !source.external || s.saving || s.saved) return;
  s.saving = true; error(); controls();
  try {
    await saveJoined(source.id, source.data.veranda ?? publicName, source.route);
    if (session !== s) return;
    s.saved = true;
    label($('veranda-notice'), 'この端末の「縁側を選ぶ」から開けます。');
  } catch {
    if (session === s) error(storageError);
  } finally {
    if (session === s) { s.saving = false; controls(); }
  }
};
$('share-veranda').onclick = async () => {
  const s = session;
  if (!s?.guest || !s.connected) return;
  const link = cleanBase() + '#' + new URLSearchParams(invite.route);
  $('share-link').value = link;
  $('manual-share').hidden = false;
  try {
    await navigator.clipboard.writeText(link);
    if (session === s && s.connected) label($('veranda-notice'), 'ロビーの招待リンクをコピーしました。信頼できる相手に渡してください。');
  } catch {
    if (session !== s || !s.connected) return;
    $('share-link').focus(); $('share-link').select();
    label($('veranda-notice'), '下の招待リンクを長押しするか、選択してコピーしてください。');
  }
};
$('join').onclick = () => connect(invite?.direct ? 'direct' : 'lobby');
$('retry').onclick = () => connect(session?.mode || retryMode);
$('open-lobby').onclick = () => connect('lobby');
$('back-to-lobby').onclick = () => mutate(s => s.guest.leave_room(), undefined, false);
$('leave').onclick = () => {
  const lobby = session?.mode === 'lobby';
  retryMode = null; stop(); error();
  label($('status'), lobby ? 'ロビーから切断しました。' : '退室しました。');
};
$('name').oninput = controls;
$('create').onsubmit = e => {
  e.preventDefault();
  const name = $('name').value.trim(), history = $('history').value === 'on';
  if (!name) return;
  mutate(s => s.guest.create(name, history), () => { $('create').reset(); $('create').closest('details').open = false; });
};
$('draft').oninput = controls;
$('draft').onkeydown = e => {
  if (!e.isComposing && e.key === 'Enter' && (e.ctrlKey || e.metaKey)) { e.preventDefault(); $('compose').requestSubmit(); }
};
$('compose').onsubmit = e => {
  e.preventDefault();
  if ($('send').disabled) return;
  const text = $('draft').value;
  mutate(s => s.guest.send(text), () => { if ($('draft').value === text) $('draft').value = ''; });
};
window.addEventListener('hashchange', prepare);
window.addEventListener('pagehide', () => { revision++; invite = null; stop(); });
window.addEventListener('pageshow', e => { if (e.persisted) prepare(); });
prepare();
