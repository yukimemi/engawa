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

async function transaction(stores, work) {
  const db = await connect();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(stores, 'readwrite');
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

function historyTransaction(oldest, work) {
  return transaction(['keys', 'records', 'floors'], (tx, on, finish) => {
    const records = tx.objectStore('records');
    const floors = tx.objectStore('floors');
    const expired = IDBKeyRange.upperBound(oldest);
    erase(records.index('stamp'), expired, on, () => {
      erase(floors.index('stamp'), expired, on, () => {
        work(tx.objectStore('keys'), records, floors, on, finish);
      });
    });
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

export function loadRoom(room, oldest) {
  return historyTransaction(oldest, (keys, records, floors, on, finish) => {
    getOrCreateKey(keys, room, on, key => {
      on(floors.get(room), floor => {
        on(records.getAll(prefix([room])), rows => {
          finish({ key, floor: encodeFloor(floor), records: rows.map(row => row.wire) });
        });
      });
    });
  });
}

// Evict by (stamp, stable ID), without fetching bodies. Receipt overflow also establishes
// a replay floor: once we forget a proof, no body at or below that position is admissible.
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
      floors.put(floor);
      erase(rank, through(1), on, () => erase(rank, through(0), on, () => done(floor)));
    });
  });
}

export function putRecord(room, id, stamp, withdrawn, wire, oldest, limit) {
  return historyTransaction(oldest, (keys, records, floors, on, finish) => {
    on(keys.getKey(room), key => {
      if (key === undefined) throw new Error('保存した部屋の署名鍵が見つかりません');
      on(floors.get(room), floor => {
        const result = (bound, kept, withdrawal = null) =>
          finish({ floor: encodeFloor(bound), kept, withdrawal });
        if (stamp <= oldest || (floor && indexedDB.cmp([stamp, id], [floor.stamp, floor.id]) <= 0)) {
          return result(floor, false);
        }
        on(records.get([room, id]), previous => {
          if (previous?.dead && !withdrawn) return result(floor, false, previous.wire);
          const dead = Number(withdrawn); // Booleans are not IndexedDB keys.
          if (previous?.dead === dead && previous.stamp === stamp && previous.wire === wire) {
            return result(floor, true);
          }
          records.put({ room, id, stamp, dead, wire });
          if (previous?.dead === dead) return result(floor, true);
          trim(records, floors, on, room, dead, limit, cutoff => {
            const kept = !cutoff || indexedDB.cmp([stamp, id], [cutoff.stamp, cutoff.id]) > 0;
            result(dead && cutoff ? cutoff : floor, kept);
          });
        });
      });
    });
  });
}
