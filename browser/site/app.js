const $ = id => document.getElementById(id);
const utf8 = new TextEncoder();
const invalid = '招待リンクが正しくありません。招待した人から新しいリンクを受け取ってください。';
let runtime, invite, session, revision = 0;
let closing = Promise.resolve();

function label(node, value) {
  if (node.textContent !== value) node.textContent = value;
}

function error(message = '') {
  label($('error'), message);
  $('error').hidden = !message;
}

function parseFragment(hash) {
  if (!hash) throw new Error('PC の engawa で部屋に入り、「この部屋に招待する」から作ったリンクを開いてください。');
  if (hash.length > 2048) throw new Error(invalid);
  const keys = ['v', 'room', 'name', 'history', 'peer', 'relay'];
  const params = new URLSearchParams(hash.slice(1));
  if ([...params].length !== keys.length || keys.some(key => !params.has(key)) ||
      params.get('v') !== '1' || !['0', '1'].includes(params.get('history'))) throw new Error(invalid);
  return JSON.stringify({v: 1, room: params.get('room'), name: params.get('name'),
    history: params.get('history') === '1', peer: params.get('peer'), relay: params.get('relay')});
}

// Loading the local module validates the same room hash and relay rules as the native host.
// Only join() starts a network peer, and it is called solely by the two participation buttons.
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

function controls() {
  const ready = !!session?.guest && session.connected;
  $('join').hidden = !!session;
  $('join').disabled = !invite;
  $('retry').hidden = !session?.guest || session.connected;
  $('leave').hidden = !session;
  label($('leave'), session?.guest ? '退室' : '接続をやめる');
  $('chat').hidden = !session?.guest;
  const text = $('draft').value, length = utf8.encode(text).length;
  label($('size'), `${length} / 1024 バイト`);
  $('send').disabled = !ready || session.busy || !text.trim() || length > 1024;
  for (const b of $('messages').querySelectorAll('.retract:not([hidden])')) b.disabled = !ready || session.busy;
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
  $('messages').replaceChildren();
  $('empty').hidden = false;
  controls();
}

async function prepare() {
  const current = ++revision;
  invite = null;
  stop();
  error();
  label($('room-name'), '部屋への招待');
  label($('policy'), '');
  label($('status'), '招待リンクを確認しています…');
  try {
    const json = parseFragment(location.hash);
    if (!window.isSecureContext) throw new Error('安全な接続（HTTPS）の招待ページを開いてください。');
    const module = await loadRuntime();
    if (revision !== current) return;
    try { module.validate_invite(json); } catch { throw new Error(invalid); }
    const room = JSON.parse(json);
    invite = {module, json};
    label($('room-name'), '#' + room.name);
    label($('policy'), room.history ? '履歴あり · 履歴を持つ参加者から直近7日・最大200件を同期します。' : '履歴なし · 入室中に届いた発言だけを表示します。');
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

async function connect() {
  if (!invite) return;
  stop();
  error();
  const {module, json} = invite;
  const s = {controller: new AbortController(), connected: false, busy: false, guest: null, start: null};
  session = s;
  label($('status'), '接続中 · 招待した人が部屋を開いているか確認してください。');
  controls();
  try {
    await closing;
    if (session !== s) return;
    s.start = module.join(json, data => {
      if (session !== s) return;
      const snapshot = JSON.parse(data);
      s.connected = snapshot.connected;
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
    stop();
    label($('status'), '接続できませんでした。招待した人が部屋にいるか確認し、もう一度参加してください。');
    error(String(e));
  }
}

async function mutate(action, accepted) {
  const s = session;
  if (!s?.guest || !s.connected || s.busy) return;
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

$('join').onclick = connect;
$('retry').onclick = connect;
$('leave').onclick = () => { stop(); error(); label($('status'), '退室しました。この端末の発言一覧を消去しました。'); };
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
