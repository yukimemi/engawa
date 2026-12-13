const pollInterval = 1500;
const hexKey = /^[a-f0-9]{64}$/;
const defaultInviteBase = 'https://yukimemi.github.io/engawa/';

function inviteUrl(state, invite, fields) {
  if (!invite || typeof invite.peer !== 'string' || !hexKey.test(invite.peer)) return '';
  const privateInvite = typeof state.veranda === 'string' && state.veranda.length > 0;
  if (privateInvite) {
    if (![2, 4].includes(invite.v) || invite.veranda !== state.veranda ||
        typeof invite.key !== 'string' || !hexKey.test(invite.key)) return '';
  } else if (![1, 3].includes(invite.v) || 'veranda' in invite || 'key' in invite) return '';
  try {
    const relay = new URL(invite.relay);
    if (relay.protocol !== 'https:' || relay.username || relay.password || relay.search || relay.hash) return '';
    const url = new URL(state.invite_base ?? defaultInviteBase);
    const local = url.protocol === 'http:' && ['localhost', '127.0.0.1', '[::1]'].includes(url.hostname);
    if ((!local && url.protocol !== 'https:') || url.username || url.password || url.search || url.hash) return '';
    const fragment = new URLSearchParams({v: String(invite.v), ...fields, peer: invite.peer, relay: invite.relay});
    if (privateInvite) { fragment.set('veranda', invite.veranda); fragment.set('key', invite.key); }
    url.hash = fragment.toString();
    return url.href;
  } catch { return ''; }
}

function roomInviteUrl(state, current) {
  const invite = state.invite;
  if (!current || !invite || invite.room !== current.id || invite.name !== current.name ||
      invite.history !== current.history || typeof invite.history !== 'boolean' || !hexKey.test(invite.room)) return '';
  const fields = {room: invite.room, name: invite.name, history: invite.history ? '1' : '0'};
  if (current.managed) {
    if (![3, 4].includes(invite.v) || !invite.owner || invite.owner.closed !== false) return '';
    fields.owner = JSON.stringify(invite.owner);
  } else if (invite.v > 2 || 'owner' in invite) return '';
  return inviteUrl(state, invite, fields);
}

function snapshotOf(state) {
  const {rooms, room, messages, status, language, veranda, moderation} = state;
  const hiddenRooms = state.hidden_rooms ?? [];
  if (typeof status !== 'string' || !Array.isArray(rooms) || !Array.isArray(hiddenRooms) ||
      !Array.isArray(messages) || (room !== null && typeof room !== 'string')) {
    throw new Error('Invalid native dashboard state');
  }
  const currentRoom = room === null ? null : state.current_room ??
    (rooms.find(r => r.id === room) || hiddenRooms.find(r => r.id === room));
  if (room !== null && currentRoom?.id !== room) throw new Error('Invalid native dashboard room');
  // The local API still handles room selection and profile changes if P2P has stopped.
  const connected = state.network_online;
  const nativeLobbyInvite = state.lobby_invite?.kind === 'lobby'
    ? inviteUrl(state, state.lobby_invite, {kind: 'lobby'}) : '';
  const nativeRoomInvite = roomInviteUrl(state, currentRoom);
  return {
    status, statusDetail: true, connected, ready: true,
    room, currentRoom, rooms, hiddenRooms, messages, moderation,
    avatars: state.avatars, avatar: state.avatar,
    canManage: !!currentRoom?.owned, archive: state.history,
    veranda, language, identity: state.identity,
    nativeLobbyInvite, nativeRoomInvite, nativeOffline: false,
  };
}

class ResponseError extends Error {
  constructor(status, message) {
    super(message || `HTTP ${status}`);
    this.status = status;
  }
}

export async function startNative(token, update, signal) {
  const controller = new AbortController();
  let timer, reading, writing = false, settling = false, last, offline = false;
  const stopped = controller.signal;

  function close() {
    clearTimeout(timer);
    signal?.removeEventListener('abort', close);
    controller.abort(signal?.reason);
    reading?.();
  }
  if (signal?.aborted) close();
  else signal?.addEventListener('abort', close, {once: true});
  stopped.throwIfAborted();

  async function api(op, body, requestSignal = stopped) {
    requestSignal.throwIfAborted();
    const options = {
      method: body === undefined ? 'GET' : 'POST',
      headers: {Authorization: `Bearer ${token}`}, signal: requestSignal,
      cache: 'no-store', credentials: 'omit', redirect: 'error', referrerPolicy: 'no-referrer',
    };
    if (body !== undefined) {
      options.headers['Content-Type'] = 'application/json';
      options.body = JSON.stringify(body);
    }
    const response = await fetch(`/api/${op}`, options);
    if (!response.ok) throw new ResponseError(response.status, await response.text());
    if (body === undefined || op === 'image' || op === 'thumbnail') return response.json();
  }

  function offlineStatus() {
    return (last?.language ?? globalThis.document?.documentElement.lang) === 'ja'
      ? '接続できません。engawa が起動中か確認してください。'
      : 'Cannot connect. Check that engawa is running.';
  }

  function disconnected() {
    offline = true;
    update({
      room: null, currentRoom: null, messages: [], ...last,
      status: offlineStatus(), statusDetail: true, connected: false, ready: false,
      nativeOffline: true, nativeLobbyInvite: '', nativeRoomInvite: '',
    });
  }

  function schedule(delay) {
    clearTimeout(timer);
    if (!stopped.aborted) timer = setTimeout(poll, delay);
  }

  async function poll() {
    if (stopped.aborted || writing || reading) return;
    const read = new AbortController();
    let cancelled = false;
    reading = () => {
      cancelled = true;
      read.abort();
    };
    const timeout = setTimeout(() => read.abort(), 6000);
    try {
      let snapshot;
      try {
        snapshot = snapshotOf(await api('state', undefined, read.signal));
      } catch {
        if (!cancelled) disconnected();
        return;
      }
      if (!read.signal.aborted) {
        offline = false;
        settling = false;
        last = snapshot;
        update(snapshot);
      }
    } finally {
      clearTimeout(timeout);
      reading = null;
      if (!writing) schedule(cancelled ? 0 : pollInterval);
    }
  }

  async function mutate(op, body) {
    stopped.throwIfAborted();
    if (offline || !last) throw new Error(offlineStatus());
    if (writing || settling) throw new Error(last.language === 'ja' ? '操作中です。' : 'Another action is in progress.');
    writing = true;
    clearTimeout(timer);
    // A GET issued before this mutation must never publish after it starts.
    reading?.();
    try {
      await api(op, body);
      stopped.throwIfAborted();
      settling = true;
    } catch (error) {
      if (!stopped.aborted && (!(error instanceof ResponseError) ||
          error.status >= 500 || error.status === 401 || error.status === 403)) disconnected();
      throw error;
    } finally {
      writing = false;
      // Let the UI handle the mutation result (including clearing an accepted draft) first.
      schedule(0);
    }
  }

  async function media(op, id) {
    if (offline || !last) throw new Error(offlineStatus());
    return JSON.stringify(await api(op, {id}));
  }

  function resume() {
    // A response requested before the tab resumed cannot make it ready again.
    if (reading) reading();
    else if (!writing) schedule(0);
  }

  resume();
  return {
    create: (name, history) => mutate('rooms', {name, history}),
    enter: id => mutate('join', {id}),
    leave_room: () => mutate('leave', {room: last.room}),
    retract: id => mutate('retract', {id}),
    rename_room: (id, name) => mutate('rename', {id, name}),
    close_room: id => mutate('close', {id}),
    moderate: (room, action, value) => mutate('moderate', {room, action, value}),
    room_pref: (id, action, value) => mutate('room-pref', {id, action, value}),
    avatar: image => mutate('avatar', {room: last.currentRoom.id, image}),
    // Native posting identity is configured on the server, not overridden per request.
    send: text => mutate('send', {room: last.room, text}),
    async send_rich(text, _handle, _trip, rich) {
      await mutate('send', {room: last.room, text, rich: JSON.parse(rich)});
    },
    image: id => media('image', id),
    thumbnail: id => media('thumbnail', id),
    resume,
    async close() { close(); },
  };
}
