// Imported by wasm-bindgen only; loading the module does not open a database.
let connection;

function connect() {
  if (connection) return connection;
  const opening = new Promise((resolve, reject) => {
    const request = indexedDB.open('engawa-guest-history', 1);
    let blocked = false;
    request.onblocked = () => {
      blocked = true;
      reject(new Error('履歴データベースが別のタブで使用中です'));
    };
    request.onerror = () => reject(request.error);
    request.onupgradeneeded = () => {
      if (blocked) {
        request.transaction.abort();
        return;
      }
      const db = request.result;
      db.createObjectStore('keys');
      db.createObjectStore('floors', { keyPath: 'room' }).createIndex('stamp', 'stamp');
      const records = db.createObjectStore('records', { keyPath: ['room', 'id'] });
      records.createIndex('stamp', 'stamp');
      records.createIndex('rank', ['room', 'dead', 'stamp', 'id']);
    };
    request.onsuccess = () => {
      const db = request.result;
      if (blocked) {
        db.close();
        return;
      }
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

// Array keys sort above numbers and strings; all suffixes in these indexes are scalars.
function prefix(parts) {
  return IDBKeyRange.bound(parts, [...parts, []]);
}

function erase(index, range, on, done) {
  on(index.openKeyCursor(range), cursor => {
    if (!cursor) return done();
    index.objectStore.delete(cursor.primaryKey);
    cursor.continue();
  });
}

async function transaction(stores, work, mode = 'readwrite') {
  const db = await connect();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(stores, mode);
    let result, failure;
    tx.oncomplete = () => resolve(result);
    tx.onabort = () => reject(failure ?? tx.error ?? new Error('保存処理が中断されました'));
    // Queue dependent requests directly in success events, while the transaction is active.
    const on = (request, next) => {
      request.onsuccess = () => {
        try {
          next(request.result);
        } catch (error) {
          failure = error;
          tx.abort();
        }
      };
    };
    work(tx, on, value => { result = value; });
  });
}

const policyKey = ['history'];
const day = 86400000;

function readPolicy(keys, on, next) {
  on(keys.get(policyKey), saved => {
    const policy = saved === undefined ? {days: 7, posts: 200} : saved;
    if (!Number.isInteger(policy?.days) || policy.days < 7 || policy.days > 365 ||
        !Number.isInteger(policy.posts) || policy.posts < 200 || policy.posts > 5000) {
      throw new Error('保存した履歴設定が不正です');
    }
    next(policy);
  });
}

export function getHistory() {
  return transaction(['keys'], (tx, on, finish) => readPolicy(tx.objectStore('keys'), on, finish));
}

function sweep(tx, on, now, policy, work) {
  const records = tx.objectStore('records');
  const floors = tx.objectStore('floors');
  erase(records.index('stamp'), IDBKeyRange.upperBound(now - day * policy.days), on, () => {
    erase(floors.index('stamp'), IDBKeyRange.upperBound(now - 7 * day), on, () => {
      work(tx.objectStore('keys'), records, floors);
    });
  });
}

// Room revisions cover all durable changes in the same transaction. A second tab
// must not serve a withdrawn body or leak a post pushed outside the newest 200.
function readRevision(keys, room, on, next) {
  const key = ['revision', room];
  on(keys.get(key), value => next(value ?? 0, key));
}

export function roomRevision(room) {
  return transaction(['keys'], (tx, on, finish) => readRevision(tx.objectStore('keys'), room, on, finish), 'readonly');
}

function historyTransaction(room, now, work) {
  return transaction(['keys', 'records', 'floors'], (tx, on, finish) => {
    readPolicy(tx.objectStore('keys'), on, policy => sweep(tx, on, now, policy, (keys, records, floors) => {
      readRevision(keys, room, on, (base, key) => {
        work(keys, records, floors, on, (value, modified = false) => {
          const revision = modified ? base + 1 : base;
          if (modified) keys.put(revision, key);
          finish({...value, ...policy, base, revision});
        }, policy);
      });
    }));
  });
}

function getOrCreateKey(keys, id, on, next) {
  on(keys.get(id), key => {
    if (key === undefined) {
      key = crypto.getRandomValues(new Uint8Array(32));
      keys.add(key, id);
    } else if (!(key instanceof Uint8Array) || key.length !== 32) {
      throw new Error('保存した署名鍵が不正です');
    }
    next(key);
  });
}

export function loadTripKey(veranda) {
  // Room withdrawal keys have string IDs. An array ID cannot alias one, even
  // when posting in live rooms, where we must never open a history transaction.
  return transaction(['keys'], (tx, on, finish) => {
    getOrCreateKey(tx.objectStore('keys'), ['trip', veranda], on, finish);
  });
}

// Room management outlives transcript retention, including for empty live-only rooms.
// Values are stored separately from post/trip keys. CAS on the signed revision prevents
// two tabs from forking the creator's history or replacing a learned terminal close.
export function listManaged(scope, since) {
  return transaction(['keys'], (tx, on, finish) => {
    const keys = tx.objectStore('keys');
    if (!since) return on(keys.getAll(prefix(['managed', scope])), finish);
    const range = IDBKeyRange.bound(['managed-change', scope, since], ['managed-change', scope, []], true);
    on(keys.getAll(range), ids => {
      const rows = [];
      finish(rows);
      for (const id of ids) on(keys.get(['managed', scope, id]), value => rows.push(value));
    });
  });
}

export function getManaged(scope, id, signature, visit) {
  return transaction(['keys'], (tx, on, finish) => {
    const keys = tx.objectStore('keys'), key = ['managed', scope, id];
    on(keys.get(key), value => {
      if (!value) throw new Error('保存した部屋の管理情報が失われました');
      const row = JSON.parse(value);
      if (visit && !row.visited && !row.room.owner.closed) {
        row.visited = true;
        value = JSON.stringify(row);
        keys.put(value, key);
        return finish(value);
      }
      finish(row.room.owner.signature === signature ? null : value);
    });
  });
}

export function saveManaged(scope, id, expected, room, seed, capacity) {
  return transaction(['keys'], (tx, on, finish) => {
    const keys = tx.objectStore('keys'), key = ['managed', scope, id];
    on(keys.get(key), previous => {
      const old = previous && JSON.parse(previous);
      if ((old?.room.owner.signature ?? null) !== (expected ?? null)) return finish(previous ?? null);
      const clockKey = ['managed-clock', scope];
      const write = () => on(keys.get(clockKey), previousClock => {
        const clock = (previousClock ?? 0) + 1;
        if (!Number.isSafeInteger(clock)) throw new Error('部屋の管理情報を更新できません');
        const row = JSON.stringify({room: JSON.parse(room), seed: old?.seed ?? seed ?? null, visited: old?.visited ?? false, clock});
        if (old) keys.delete(['managed-change', scope, old.clock]);
        keys.put(id, ['managed-change', scope, clock]); // One change index per room, never an unbounded log.
        keys.put(clock, clockKey);
        keys.put(row, key);
        finish(row);
      });
      if (old) write();
      else on(keys.count(prefix(['managed', scope])), count => {
        if (count < capacity) write(); else finish(null);
      });
    });
  });
}

function encodeFloor(floor) {
  return floor ? JSON.stringify([floor.stamp, floor.id]) : null;
}

export function loadRoom(room, now) {
  return historyTransaction(room, now, (keys, records, floors, on, finish) => {
    getOrCreateKey(keys, room, on, key => {
      on(floors.get(room), floor => {
        on(records.getAll(prefix([room])), rows => {
          finish({ key, floor: encodeFloor(floor), records: rows.filter(r => !r.dead || r.stamp > now - 7 * day).map(row => row.wire) });
        });
      });
    });
  });
}

// The floor rejects unknown older bodies after eviction; unrelated bodies already on disk remain readable.
function trim(records, floors, on, room, dead, limit, done) {
  const rank = records.index('rank');
  const range = prefix([room, dead]);
  on(rank.count(range), count => {
    if (count <= limit) return done();
    let skip = count - limit - 1;
    on(rank.openKeyCursor(range), cursor => {
      if (skip) {
        cursor.advance(skip);
        skip = 0;
        return;
      }
      const [, , stamp, id] = cursor.key;
      const through = kind => IDBKeyRange.bound([room, kind], [room, kind, stamp, id]);
      const floor = { room, stamp, id };
      if (!dead) return erase(rank, through(0), on, () => done(floor));
      on(floors.get(room), old => {
        if (!old || indexedDB.cmp([stamp, id], [old.stamp, old.id]) > 0) floors.put(floor);
      });
      erase(rank, through(1), on, () => done(floor));
    });
  });
}

export function setHistory(days, posts, now) {
  const policy = {days, posts}; // Validated by the Rust entry point.
  return transaction(['keys', 'records', 'floors'], (tx, on, finish) => {
    tx.objectStore('keys').put(policy, policyKey);
    sweep(tx, on, now, policy, (keys, records, floors) => {
      on(keys.openKeyCursor(), cursor => {
        if (!cursor) return finish();
        const room = cursor.key;
        if (typeof room !== 'string') return cursor.continue();
        readRevision(keys, room, on, (base, key) => keys.put(base + 1, key));
        trim(records, floors, on, room, 0, posts, () =>
          trim(records, floors, on, room, 1, posts, () => cursor.continue()));
      });
    });
  });
}

export function putRecord(room, id, stamp, withdrawn, wire, now) {
  return historyTransaction(room, now, (keys, records, floors, on, finish, policy) => {
    on(keys.getKey(room), key => {
      if (key === undefined) throw new Error('保存した部屋の署名鍵が見つかりません');
      on(floors.get(room), floor => {
        let modified = false;
        const result = (bound, kept, withdrawal = null) =>
          finish({ floor: encodeFloor(bound), kept, withdrawal }, modified);
        if (stamp <= now - 7 * day) {
          return result(floor, false);
        }
        on(records.get([room, id]), previous => {
          if (!withdrawn && floor) {
            const relative = indexedDB.cmp([stamp, id], [floor.stamp, floor.id]);
            if (relative === 0 || (!previous && relative < 0)) return result(floor, false);
          }
          if (previous?.dead && !withdrawn) return result(floor, false, previous.wire);
          const dead = Number(withdrawn); // Booleans are not IndexedDB keys.
          if (previous?.dead === dead && previous.stamp === stamp && previous.wire === wire) {
            return result(floor, true);
          }
          records.put({ room, id, stamp, dead, wire });
          modified = true;
          if (previous?.dead === dead) return result(floor, true);
          trim(records, floors, on, room, dead, policy.posts, cutoff => {
            const kept = !cutoff || indexedDB.cmp([stamp, id], [cutoff.stamp, cutoff.id]) > 0;
            const advanced = dead && cutoff && (!floor || indexedDB.cmp([cutoff.stamp, cutoff.id], [floor.stamp, floor.id]) > 0);
            result(advanced ? cutoff : floor, kept);
          });
        });
      });
    });
  });
}
