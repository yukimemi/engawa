import {msg, UiError} from './language.js';

// Keep picker metadata separate: listing or renaming a veranda never reads its keys.
export const publicVeranda = Object.freeze({id: 'public', label: 'みんなの縁側', owned: false});

let connection;
function openDirectory() {
  if (connection) return connection;
  const opening = new Promise((resolve, reject) => {
    const request = indexedDB.open('engawa-verandas', 1);
    let blocked = false;
    request.onblocked = () => {
      blocked = true;
      reject(new UiError(msg('blockedDirectory')));
    };
    request.onerror = () => reject(request.error);
    request.onupgradeneeded = () => {
      if (blocked) { request.transaction.abort(); return; }
      request.result.createObjectStore('list', {keyPath: 'id'});
      request.result.createObjectStore('routes');
    };
    request.onsuccess = () => {
      const db = request.result;
      if (blocked) { db.close(); return; }
      const forget = () => { if (connection === opening) connection = undefined; };
      db.onversionchange = () => { forget(); db.close(); };
      db.onclose = forget;
      resolve(db);
    };
  });
  connection = opening;
  opening.catch(() => { if (connection === opening) connection = undefined; });
  return opening;
}

async function transact(stores, mode, work) {
  const db = await openDirectory();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(stores, mode);
    let value;
    tx.oncomplete = () => resolve(value);
    tx.onabort = () => reject(tx.error || new UiError(msg('writeDirectory')));
    work(tx, result => { value = result; });
  });
}

export function listVerandas() {
  return transact(['list'], 'readonly', (tx, result) => {
    const q = tx.objectStore('list').getAll();
    q.onsuccess = () => {
      // v1 invitations used to save a peer route and local alias under "public".
      const privateEntries = q.result.filter(row => row.id !== publicVeranda.id);
      result([publicVeranda, ...privateEntries.sort((a, b) => a.label.localeCompare(b.label))]);
    };
  });
}

export function getVeranda(id) {
  if (id === publicVeranda.id) return Promise.resolve(publicVeranda);
  return transact(['list', 'routes'], 'readonly', (tx, result) => {
    const row = tx.objectStore('list').get(id);
    const route = tx.objectStore('routes').get(id);
    route.onsuccess = () => result(row.result && route.result ? {...row.result, ...route.result} : null);
  });
}

export function saveOwned(id, label, invite, hostSeed) {
  if (id === publicVeranda.id || invite.v === 1) return Promise.reject(new UiError(msg('publicHostKey')));
  return transact(['list', 'routes'], 'readwrite', tx => {
    tx.objectStore('list').add({id, label, owned: true});
    tx.objectStore('routes').add({invite, hostSeed}, id);
  });
}

export function saveJoined(id, label, invite) {
  if (id === publicVeranda.id || invite.v === 1) return Promise.resolve();
  return transact(['list', 'routes'], 'readwrite', tx => {
    const list = tx.objectStore('list');
    const q = list.get(id);
    q.onsuccess = () => {
      if (q.result?.owned) return;
      if (!q.result) list.add({id, label, owned: false});
      // A fresh invite refreshes the bootstrap address but not a local alias.
      tx.objectStore('routes').put({invite, hostSeed: null}, id);
    };
  });
}

export function renameVeranda(id, label) {
  if (id === publicVeranda.id) return Promise.reject(new UiError(msg('publicRename')));
  return transact(['list'], 'readwrite', tx => {
    const list = tx.objectStore('list');
    const q = list.get(id);
    q.onsuccess = () => { if (q.result) list.put({...q.result, label}); };
  });
}

export function forgetVeranda(id) {
  if (id === publicVeranda.id) return Promise.reject(new UiError(msg('publicForget')));
  return transact(['list', 'routes'], 'readwrite', tx => {
    tx.objectStore('list').delete(id);
    tx.objectStore('routes').delete(id);
  });
}
