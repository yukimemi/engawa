// Imported by wasm-bindgen only; loading the module does not open a database.
let connection;

// Rust translates these application-owned codes. Browser/IndexedDB errors retain their native names.
function storageFailure(code) {
  return Object.assign(new Error(code), {engawaCode: code});
}

function connect() {
  if (connection) return connection;
  const opening = new Promise((resolve, reject) => {
    const request = indexedDB.open('engawa-guest-history', 1);
    let blocked = false;
    request.onblocked = () => {
      blocked = true;
      reject(storageFailure('HistoryInUse'));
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
    tx.onabort = () => reject(failure ?? tx.error ?? storageFailure('HistoryAborted'));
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
      throw storageFailure('InvalidHistory');
    }
    next(policy);
  });
}

export function getHistory() {
  return transaction(['keys'], (tx, on, finish) => readPolicy(tx.objectStore('keys'), on, finish), 'readonly');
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
      throw storageFailure('InvalidKey');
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
  }, 'readonly');
}

function storeManaged(keys, on, scope, id, row, finish) {
  const clockKey = ['managed-clock', scope];
  on(keys.get(clockKey), prior => {
    const clock = (prior ?? 0) + 1;
    if (!Number.isSafeInteger(clock)) throw storageFailure('ManagementClock');
    if (row.clock) keys.delete(['managed-change', scope, row.clock]);
    row.clock = clock;
    const value = JSON.stringify(row);
    keys.put(id, ['managed-change', scope, clock]); // One change index per room, including visits.
    keys.put(clock, clockKey);
    keys.put(value, ['managed', scope, id]);
    finish(value);
  });
}

export function getManaged(scope, id, signature, visit) {
  return transaction(['keys'], (tx, on, finish) => {
    const keys = tx.objectStore('keys'), key = ['managed', scope, id];
    on(keys.get(key), value => {
      if (!value) throw storageFailure('MissingManagement');
      const row = JSON.parse(value);
      if (visit && !row.visited && !row.room.owner.closed) {
        row.visited = true;
        return storeManaged(keys, on, scope, id, row, finish);
      }
      finish(row.room.owner.signature === signature ? null : value);
    });
  }, visit ? 'readwrite' : 'readonly');
}

export function saveManaged(scope, id, expected, room, seed, capacity) {
  return transaction(['keys'], (tx, on, finish) => {
    const keys = tx.objectStore('keys'), key = ['managed', scope, id];
    on(keys.get(key), previous => {
      const old = previous && JSON.parse(previous);
      if ((old?.room.owner.signature ?? null) !== (expected ?? null)) return finish(previous ?? null);
      const write = () => storeManaged(keys, on, scope, id, {
        room: JSON.parse(room), seed: old?.seed ?? seed ?? null,
        visited: old?.visited ?? false, clock: old?.clock,
      }, finish);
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

function pruneWithdrawals(records, room, on, now, policy, done) {
  if (policy.days === 7) return done(); // Already removed by the global age sweep.
  const expired = IDBKeyRange.bound([room, 1], [room, 1, now - 7 * day, []]);
  erase(records.index('rank'), expired, on, done);
}

export function loadRoom(room, now) {
  return historyTransaction(room, now, (keys, records, floors, on, finish, policy) => {
    getOrCreateKey(keys, room, on, key => {
      on(floors.get(room), floor => {
        pruneWithdrawals(records, room, on, now, policy, () => on(records.getAll(prefix([room])), rows => {
          finish({ key, floor: encodeFloor(floor), records: rows.map(row => row.wire) });
        }));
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
      // Room signing keys are strings; metadata, revisions and trip keys are arrays.
      on(keys.openKeyCursor(IDBKeyRange.bound('', [], false, true)), cursor => {
        if (!cursor) return finish();
        const room = cursor.key;
        if (typeof room !== 'string') return cursor.continue();
        readRevision(keys, room, on, (base, key) => keys.put(base + 1, key));
        pruneWithdrawals(records, room, on, now, policy, () =>
          trim(records, floors, on, room, 0, posts, () =>
            trim(records, floors, on, room, 1, posts, () => cursor.continue())));
      });
    });
  });
}

export function putRecord(room, id, stamp, withdrawn, wire, now) {
  return historyTransaction(room, now, (keys, records, floors, on, finish, policy) => {
    on(keys.getKey(room), key => {
      if (key === undefined) throw storageFailure('MissingRoomKey');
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
