const $ = id => document.getElementById(id);
const utf8 = new TextEncoder();
const invalid = '招待リンクが正しくありません。招待した人から新しいリンクを受け取ってください。';
let runtime, invite, session, retryMode, revision = 0;
let closing = Promise.resolve();

function label(node, value) {
  if (node.textContent !== value) node.textContent = value;
}

function error(message = '') {
  label($('error'), message);
  $('error').hidden = !message;
}

function parseInviteUrl(url) {
  const hash = url.hash;
  if (!hash) throw new Error('engawa の「ロビーに招待する」または「この部屋に招待する」から作ったリンクを開いてください。');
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
  label($('veranda-name'), invite ? veranda ?? 'みんなの縁側' : '縁側');
  label($('room-name'), info ? '#' + info.name : lobby ? veranda ?? 'みんなの縁側' : 'engawa への招待');
  label($('directory-title'), veranda ? 'この縁側の部屋' : '公開の部屋');
  label($('visibility'), veranda
    ? '招待制です。部屋のリンクでも、この縁側全体に入れます。受け取った人はどの招待リンクも転送できます。'
    : invite ? 'みんなの縁側の部屋は公開です。' : '');
  label($('policy'), info ? policy(info.history) : '');
  $('help').hidden = !invite || !!s;
  $('host-note').hidden = !invite || !!s;
  label($('host-note'), lobby ? 'リンクを作った PC で engawa が起動していれば接続できます。参加前には接続しません。'
    : '部屋に直接参加するには、リンクを作った PC でこの部屋を開いておく必要があります。「ロビーへ」なら、この縁側の別の部屋も選べます。');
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
    if (old.start) closing = old.start.then(guest => guest.close(), () => {}).catch(e => {
      if (!session) error('切断処理に失敗しました。' + String(e));
    });
  }
  $('draft').value = '';
  $('rooms').replaceChildren();
  $('create').reset();
  $('create').closest('details').open = false;
  $('messages').replaceChildren();
  $('empty').hidden = false;
  controls();
}

async function prepare() {
  const current = ++revision;
  invite = null;
  retryMode = null;
  stop();
  error();
  label($('room-name'), 'engawa への招待');
  label($('status'), '招待リンクを確認しています…');
  try {
    const data = parseInviteUrl(new URL(location.href));
    if (!window.isSecureContext) throw new Error('安全な接続（HTTPS）の招待ページを開いてください。');
    const module = await loadRuntime();
    if (revision !== current) return;
    const direct = data.kind !== 'lobby' ? JSON.stringify(data) : null;
    const {v, peer, relay, veranda, key} = data;
    const lobby = JSON.stringify({v, kind: 'lobby', peer, relay, veranda, key});
    try {
      if (direct) module.validate_invite(direct);
      module.validate_lobby_invite(lobby);
    } catch { throw new Error(invalid); }
    invite = {module, data, direct, lobby};
    label($('status'), '未接続 · 内容を確認して参加してください。');
    controls();
  } catch (e) {
    if (revision !== current) return;
    label($('status'), '未接続');
    error(e.message || String(e));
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
      b.onclick = () => mutate(s => s.guest.retract(m.id));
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
      b.onclick = () => mutate(s => s.guest.enter(r.id));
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

async function connect(mode) {
  if (!invite) return;
  retryMode = null;
  stop();
  error();
  const {module, direct, lobby} = invite;
  const isLobby = mode === 'lobby';
  const s = {mode, room: null, rooms: [], controller: new AbortController(), connected: false, busy: false, guest: null, start: null};
  session = s;
  label($('status'), isLobby ? 'ロビーに接続中 · 招待した人の engawa が起動している必要があります。' : '接続中 · 招待した人が部屋を開いているか確認してください。');
  controls();
  try {
    await closing;
    if (session !== s) return;
    const join = isLobby ? module.join_lobby : module.join;
    s.start = join(isLobby ? lobby : direct, data => {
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
    }, s.controller.signal);
    const guest = await s.start;
    if (session !== s) return;
    s.guest = guest;
    controls();
  } catch (e) {
    if (session !== s) return;
    retryMode = mode;
    stop();
    label($('status'), isLobby ? 'ロビーに接続できませんでした。招待した人がオンラインか確認して、接続し直してください。' : '接続できませんでした。招待した人が部屋にいるか確認し、接続し直してください。');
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
