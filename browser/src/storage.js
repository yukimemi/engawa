// Imported by wasm-bindgen only; loading the module does not open a database.
let connection;

// Rust translates these application-owned codes. Browser/IndexedDB errors retain their native names.
function storageFailure(code) {
  return Object.assign(new Error(code), {engawaCode: code});
}

function connect() {
  if (connection) return connection;
  const opening = new Promise((resolve, reject) => {
    const request = indexedDB.open('engawa-guest-history', 5);
    let blocked = false;
    request.onblocked = () => {
      blocked = true;
      reject(storageFailure('HistoryInUse'));
    };
    request.onerror = () => reject(request.error);
    request.onupgradeneeded = event => {
      if (blocked) {
        request.transaction.abort();
        return;
      }
      const db = request.result;
      if (event.oldVersion < 1) {
        db.createObjectStore('keys');
        db.createObjectStore('floors', { keyPath: 'room' }).createIndex('stamp', 'stamp');
        const records = db.createObjectStore('records', { keyPath: ['room', 'id'] });
        records.createIndex('stamp', 'stamp');
        records.createIndex('rank', ['room', 'dead', 'stamp', 'id']);
      }
      if (event.oldVersion < 2) db.createObjectStore('budget').createIndex('through', 'through');
      if (event.oldVersion < 5) db.createObjectStore('profiles');
      for (const [version, name] of [[3, 'blobs'], [4, 'thumbnails']]) {
        if (event.oldVersion >= version) continue;
        const blobs = db.createObjectStore(name, {keyPath: ['room', 'id']});
        blobs.createIndex('stamp', 'stamp');
        // The size is part of the index key so eviction never reads image bytes.
        blobs.createIndex('age', ['saved', 'size']);
        blobs.createIndex('byPost', ['room', 'id', 'size']);
      }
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

function erase(index, range, on, done, postsOnly = false) {
  const store = index.objectStore;
  const attachments = store.name === 'records'
    ? ['blobs', 'thumbnails'].map(name => store.transaction.objectStore(name))
    : ['blobs', 'thumbnails'].includes(store.name) ? [store] : [];
  on(postsOnly ? index.openCursor(range) : index.openKeyCursor(range), cursor => {
    if (!cursor) return done();
    if (postsOnly && cursor.value.dead) return cursor.continue();
    if (!attachments.includes(store)) store.delete(cursor.primaryKey);
    const remove = i => {
      if (i === attachments.length) return cursor.continue();
      deleteBlob(attachments[i], on, cursor.primaryKey, () => remove(i + 1));
    };
    remove(0);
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
const syncDays = 30; // WINDOW in src/protocol.rs.

function readPolicy(keys, on, next) {
  on(keys.get(policyKey), saved => {
    const policy = saved === undefined ? {days: syncDays, posts: 1000} : saved;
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
  const stamps = records.index('stamp');
  const oldest = now - day * policy.days, synced = now - day * syncDays;
  const rest = () => erase(floors.index('stamp'), IDBKeyRange.upperBound(synced), on, () => {
    sweepBudget(tx, on, now, () => {
      work(tx.objectStore('keys'), records, floors);
    });
  });
  // Withdrawals outlive a shorter archive. Without them, extending it again would
  // let peers that missed a withdrawal bring the post back.
  erase(stamps, IDBKeyRange.upperBound(Math.min(oldest, synced)), on, () => {
    if (oldest <= synced) return rest();
    erase(stamps, IDBKeyRange.bound(synced, oldest, true), on, rest, true);
  });
}

// Room revisions cover all durable changes in the same transaction. A second tab
// must not serve a withdrawn body or leak a post pushed outside the sync window.
function readRevision(keys, room, on, next) {
  const key = ['revision', room];
  on(keys.get(key), value => next(value ?? 0, key));
}

const prefClock = ['room-pref-clock'];
const prefKey = (scope, id) => ['room-pref', scope, id];
const prefChange = 'engawa-room-pref-change';

function advancePrefs(keys, on) {
  on(keys.get(prefClock), old => keys.put((old ?? 0) + 1, prefClock));
}

export function listRoomPrefs(scope, since) {
  return transaction(['keys'], (tx, on, finish) => {
    const keys = tx.objectStore('keys');
    on(keys.get(prefClock), value => {
      const version = value ?? 0;
      if (version === since) return finish(null);
      on(keys.getAll(prefix(['room-pref', scope])), rows => finish(JSON.stringify({version, rows})));
    });
  }, 'readonly');
}

export function roomBlocked(scope, id) {
  return transaction(['keys'], (tx, on, finish) => {
    on(tx.objectStore('keys').get(prefKey(scope, id)), row => finish(row?.visibility === 'blocked'));
  }, 'readonly');
}

function guardRoom(keys, on, scope, id) {
  on(keys.get(prefKey(scope, id)), pref => {
    if (pref?.visibility === 'blocked') throw storageFailure('RoomBlocked');
  });
}

export function watchRoomPrefs(callback) {
  const storage = event => {
    if (!event.key || event.key === prefChange) callback();
  };
  let channel;
  try {
    channel = new BroadcastChannel(prefChange);
    channel.onmessage = callback;
  } catch {}
  window.addEventListener('storage', storage);
  window.addEventListener(prefChange, callback);
  return () => {
    channel?.close();
    window.removeEventListener('storage', storage);
    window.removeEventListener(prefChange, callback);
  };
}

export async function changeRoomPref(scope, json, action, alias, capacity) {
  const room = JSON.parse(json);
  await transaction(['keys'], (tx, on) => {
    const keys = tx.objectStore('keys'), key = prefKey(scope, room.id);
    on(keys.get(key), old => {
      const row = old ?? {room, alias: null, visibility: 'normal'};
      if (action === 'mute' && row.visibility === 'blocked') throw storageFailure('RoomBlocked');
      switch (action) {
        case 'alias': row.alias = alias || null; break;
        case 'mute': row.visibility = 'muted'; break;
        case 'block': row.visibility = 'blocked'; break;
        case 'show': row.visibility = 'normal'; break;
        default: throw new TypeError('invalid room preference');
      }
      if (!row.alias && row.visibility === 'normal') {
        if (old) { keys.delete(key); advancePrefs(keys, on); }
        return;
      }
      const write = () => {
        keys.put(row, key);
        advancePrefs(keys, on);
      };
      const admit = () => {
        if (old) return write();
        on(keys.count(prefix(['room-pref'])), count => {
          if (count >= capacity) throw storageFailure('PrefLimit');
          write();
        });
      };
      if (!room.owner) return admit();
      on(keys.get(['managed', scope, room.id]), saved => {
        // A stale invitation or form must never roll back a signed rename/close.
        const official = saved && JSON.parse(saved).room;
        if (official?.owner.closed) throw storageFailure('RoomClosed');
        if (official) row.room = official;
        admit();
      });
    });
  });
  // The notification carries no preference, room name, private scope or invite.
  window.dispatchEvent(new Event(prefChange));
  try {
    localStorage.setItem(prefChange, crypto.randomUUID());
  } catch {
    try {
      const channel = new BroadcastChannel(prefChange);
      channel.postMessage(null);
      channel.close();
    } catch {}
  }
}

const ruleKey = (scope, room) => ['moderation', scope, room];

const avatarKey = ['avatar'];
const profileClock = room => ['profile-clock', room];

export function getAvatar() {
  return transaction(['keys'], (tx, on, finish) => {
    on(tx.objectStore('keys').get(avatarKey), value => finish(value ?? null));
  }, 'readonly');
}

export function putAvatar(scope, room, author, image) {
  return transaction(['keys'], (tx, on) => {
    const keys = tx.objectStore('keys');
    guardRoom(keys, on, scope, room);
    on(keys.get(ruleKey(scope, room)), rules => {
      if (rules?.rules.blocked.includes(author)) throw storageFailure('AvatarBlocked');
      keys.put(image ?? null, avatarKey);
    });
  });
}

export function readProfiles(scope, room, since) {
  return transaction(['keys', 'profiles'], (tx, on, finish) => {
    const keys = tx.objectStore('keys');
    guardRoom(keys, on, scope, room);
    on(keys.get(profileClock(room)), clock => {
      const revision = clock ?? 0;
      if (revision === since) return finish({revision});
      // Keep the raw JSON: JavaScript numbers cannot round-trip a signed u64 revision.
      on(tx.objectStore('profiles').getAll(prefix([room])), rows => {
        finish({revision, patch: `[${rows.map(row => row.wire).join(',')}]`});
      });
    });
  }, 'readonly');
}

export function putProfile(scope, room, author, expected, wire, capacity, own, saveChoice) {
  const update = JSON.parse(wire);
  return transaction(['keys', 'profiles'], (tx, on, finish) => {
    const keys = tx.objectStore('keys'), profiles = tx.objectStore('profiles');
    guardRoom(keys, on, scope, room);
    const key = [room, update.author];
    on(keys.get(ruleKey(scope, room)), rules => {
      if (rules?.rules.blocked.includes(update.author)) {
        if (saveChoice) throw storageFailure('AvatarBlocked');
        return finish(-2);
      }
      const save = () => on(keys.get(profileClock(room)), clock => {
        const revision = (clock ?? 0) + 1;
        if (!Number.isSafeInteger(revision)) throw storageFailure('ManagementClock');
        if (saveChoice) keys.put(update.image, avatarKey);
        profiles.put({signature: update.signature, wire}, key);
        keys.put(revision, profileClock(room));
        finish(revision);
      });
      const compare = () => on(profiles.get(key), old => {
        if ((old?.signature ?? '') !== expected) return finish(0);
        if (old) return save();
        on(profiles.count(prefix([room])), count => {
          if (count >= capacity) return finish(-1);
          if (update.author === author) return save();
          on(profiles.getKey([room, author]), local => {
            if (local === undefined && count === capacity - 1) return finish(-1);
            save();
          });
        });
      });
      if (own && !saveChoice) {
        on(keys.get(avatarKey), choice => {
          if ((choice ?? null) !== update.image) return finish(-3);
          compare();
        });
      } else compare();
    });
  });
}

export function roomState(scope, room, since, history) {
  return transaction(['keys'], (tx, on, finish) => {
    const keys = tx.objectStore('keys');
    guardRoom(keys, on, scope, room);
    on(keys.get(ruleKey(scope, room)), row => {
      const patch = (row?.version ?? 0) === since ? null : JSON.stringify(row ?? {version: 0, rules: {muted: [], blocked: [], words: []}});
      if (history) readRevision(keys, room, on, revision => finish({revision, patch}));
      else finish({revision: 0, patch});
    });
  }, 'readonly');
}

export async function setRules(scope, room, expected, json) {
  const saved = await transaction(['keys'], (tx, on, finish) => {
    const keys = tx.objectStore('keys'), key = ruleKey(scope, room);
    guardRoom(keys, on, scope, room);
    on(keys.get(key), row => {
      if ((row?.version ?? 0) !== expected) return finish(false);
      keys.put({version: expected + 1, rules: JSON.parse(json)}, key);
      finish(true);
    });
  });
  // Only an invalidation signal, never rule values. IDB is authoritative even if
  // another tab misses the event (suspension or unavailable localStorage).
  if (saved) {
    try { localStorage.setItem('engawa.moderation', crypto.randomUUID()); } catch {}
  }
  return saved;
}

function historyTransaction(room, now, work) {
  return transaction(['keys', 'records', 'floors', 'budget', 'blobs', 'thumbnails'], (tx, on, finish) => {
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

const portableTripKey = veranda => ['portable-trip', veranda];

export function loadTripKey(veranda) {
  // Room withdrawal keys have string IDs. An array ID cannot alias one, even
  // when posting in live rooms, where we must never open a history transaction.
  return transaction(['keys'], (tx, on, finish) => {
    const keys = tx.objectStore('keys');
    on(keys.get(portableTripKey(veranda)), key => {
      if (key === undefined) return getOrCreateKey(keys, ['trip', veranda], on, finish);
      if (!(key instanceof Uint8Array) || key.length !== 32) throw storageFailure('InvalidKey');
      finish(key);
    });
  });
}

export function setPortableTripKey(veranda, seed) {
  return transaction(['keys'], tx => {
    const keys = tx.objectStore('keys'), id = portableTripKey(veranda);
    if (seed == null) keys.delete(id);
    else keys.put(seed, id);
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
    on(keys.get(prefKey(scope, id)), pref => {
      if (!pref || pref.room.owner?.signature === row.room.owner.signature) return;
      if (row.room.owner.closed) keys.delete(prefKey(scope, id));
      else keys.put({...pref, room: row.room}, prefKey(scope, id));
      advancePrefs(keys, on);
    });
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

function countsTowardManagedCapacity(row, local) {
  return local ? Boolean(row.seed) && !row.room.owner?.closed : !row.seed;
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
      if (old) return write();
      if (capacity <= 0) return finish(null);
      // Local closed rooms stay as replay tombstones without consuming local creation
      // or remote discovery capacity; remote discovery counts all remote rows.
      const local = Boolean(seed);
      let used = 0;
      on(keys.openCursor(prefix(['managed', scope])), cursor => {
        if (!cursor) return write();
        if (countsTowardManagedCapacity(JSON.parse(cursor.value), local) && ++used >= capacity) {
          return finish(null);
        }
        cursor.continue();
      });
    });
  });
}

function encodeFloor(floor) {
  return floor ? JSON.stringify([floor.stamp, floor.id]) : null;
}

function pruneWithdrawals(records, room, on, now, policy, done) {
  if (policy.days <= syncDays) return done(); // Already removed by the global age sweep.
  const expired = IDBKeyRange.bound([room, 1], [room, 1, now - syncDays * day, []]);
  erase(records.index('rank'), expired, on, done);
}

export function loadRoom(room, now) {
  return historyTransaction(room, now, (keys, records, floors, on, finish, policy) => {
    getOrCreateKey(keys, room, on, key => {
      on(floors.get(room), floor => {
        pruneWithdrawals(records, room, on, now, policy, () => on(records.getAll(prefix([room])), rows => {
          on(keys.get(['budget-ready', room]), ready => {
            finish({key, floor: encodeFloor(floor), records: rows.map(row => row.wire), seedBudget: !ready});
          });
        }));
      });
    });
  });
}

// Read-only probe for existing retained posts, withdrawals, floors, or profiles.
// Never creates a room signing key or mutates storage.
export function existingRooms(rooms, now) {
  const ids = Array.from(rooms);
  if (!ids.length) return Promise.resolve([]);
  return transaction(['keys', 'records', 'floors'], (tx, on, finish) => {
    const keys = tx.objectStore('keys');
    const rank = tx.objectStore('records').index('rank');
    const floors = tx.objectStore('floors');
    readPolicy(keys, on, policy => {
      const postCutoff = now - day * policy.days;
      const receiptCutoff = now - syncDays * day;
      const found = [];
      let pending = ids.length;
      const done = () => { if (--pending === 0) finish(found); };
      for (const room of ids) {
        on(rank.getKey(IDBKeyRange.bound([room, 0, postCutoff, []], [room, 0, []], true, true)), post => {
          if (post !== undefined) { found.push(room); return done(); }
          on(rank.getKey(IDBKeyRange.bound([room, 1, receiptCutoff, []], [room, 1, []], true, true)), receipt => {
            if (receipt !== undefined) { found.push(room); return done(); }
            on(floors.get(room), floor => {
              if (floor && floor.stamp > receiptCutoff) { found.push(room); return done(); }
              on(keys.get(profileClock(room)), revision => {
                if (revision > 0) found.push(room);
                done();
              });
            });
          });
        });
      }
    });
  }, 'readonly');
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
  return transaction(['keys', 'records', 'floors', 'budget', 'blobs', 'thumbnails'], (tx, on, finish) => {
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

const totalKey = ['budget-size'];
const roomSizeKey = room => ['budget-size', room];

function sweepBudget(tx, on, now, next) {
  const store = tx.objectStore('budget'), keys = tx.objectStore('keys');
  const expired = new Map();
  let total = 0;
  on(store.index('through').openKeyCursor(IDBKeyRange.upperBound(now - syncDays * day)), cursor => {
    if (cursor) {
      const [room] = cursor.primaryKey;
      expired.set(room, (expired.get(room) ?? 0) + 1);
      total++;
      store.delete(cursor.primaryKey);
      return cursor.continue();
    }
    const subtract = (key, n) => on(keys.get(key), count => {
      if (count > n) keys.put(count - n, key);
      else keys.delete(key);
    });
    if (!total) return next();
    for (const [room, count] of expired) subtract(roomSizeKey(room), count);
    // Run subsequent reads only after the updated counts have been queued.
    on(keys.get(totalKey), count => { keys.put(count - total, totalKey); next(); });
  });
}

// Budget marks are IDs only. They survive withdrawal and history trimming.
// Only cryptographically verified legacy bodies, supplied by Rust, seed the ledger.
export function seedBudget(room, json, longMs, capacity) {
  return transaction(['keys', 'budget'], (tx, on, finish) => {
    const keys = tx.objectStore('keys'), marker = ['budget-ready', room];
    on(keys.get(marker), ready => {
      if (ready) return finish();
      const rows = JSON.parse(json);
      on(keys.get(totalKey), value => {
        const total = value ?? 0, budget = tx.objectStore('budget');
        if (total + rows.length <= capacity) {
          for (const [long, author, short, id] of rows) {
            budget.add({through: (long + 1) * longMs}, [room, long, author, short, id]);
          }
          if (rows.length) {
            keys.put(rows.length, roomSizeKey(room));
            keys.put(total + rows.length, totalKey);
          }
        } else {
          // Preserve the legacy archive without reopening any bucket whose marks
          // could not fit. Later signed buckets remain available.
          keys.put(Math.max(...rows.map(row => row[0])), ['legacy-budget-floor', room]);
        }
        keys.put(true, marker);
        finish();
      });
    });
  });
}

function admit(keys, on, room, author, id, stamp, policy, done) {
  const budget = keys.transaction.objectStore('budget');
  const [shortMs, longMs, shortLimit, longLimit, roomLimit, profileLimit] = policy;
  const long = Math.floor(stamp / longMs);
  const group = [room, long, author], burst = [...group, Math.floor(stamp / shortMs)];
  const mark = [...burst, id], sizeKey = roomSizeKey(room);
  on(budget.getKey(mark), existing => {
    // Already counted. A trimmed post may return to a slot that a withdrawal freed.
    if (existing !== undefined) return done();
    on(keys.get(['legacy-budget-floor', room]), floor => {
      if (long <= floor) return done('profile-full');
      on(budget.count(prefix(burst)), shortCount => {
        if (shortCount >= shortLimit) return done('rate');
        on(budget.count(prefix(group)), longCount => {
          if (longCount >= longLimit) return done('rate');
          on(keys.get(sizeKey), n => {
            const inRoom = n ?? 0;
            if (inRoom >= roomLimit) return done('room-full');
            on(keys.get(totalKey), size => {
              const total = size ?? 0;
              if (total >= profileLimit) return done('profile-full');
              done(() => {
                budget.add({through: (long + 1) * longMs}, mark);
                keys.put(inRoom + 1, sizeKey);
                keys.put(total + 1, totalKey);
              });
            });
          });
        });
      });
    });
  });
}

export async function putRecord(scope, room, id, wire, withdrawn, now, limits, data, cap, preview, previewCap) {
  const policyLimits = Array.from(limits); // The WASM slice is borrowed only during this call.
  const {author, stamp} = JSON.parse(wire);
  const upload = data ?? null;
  const outcome = await historyTransaction(room, now, (keys, records, floors, on, finish, policy) => {
    const blobs = records.transaction.objectStore('blobs');
    const thumbnails = records.transaction.objectStore('thumbnails');
    // Run in the record transaction: a concurrent block also excludes receipts
    // and signed local posts, without deleting anything committed before it.
    guardRoom(keys, on, scope, room);
    on(keys.getKey(room), key => {
      if (key === undefined) throw storageFailure('MissingRoomKey');
      on(floors.get(room), floor => {
        let modified = false;
        const result = (bound, kept, withdrawal = null) =>
          finish({ floor: encodeFloor(bound), kept, withdrawal }, modified);
        if (stamp <= now - syncDays * day) {
          return result(floor, false);
        }
        on(records.get([room, id]), previous => {
          if (!withdrawn && floor) {
            const relative = indexedDB.cmp([stamp, id], [floor.stamp, floor.id]);
            if (relative === 0 || (!previous && relative < 0)) return result(floor, false);
          }
          if (previous?.dead && !withdrawn) return result(floor, false, previous.wire);
          const store = mark => {
            const dead = Number(withdrawn); // Booleans are not IndexedDB keys.
            const complete = (bound, kept) => {
              if (kept && upload) return putBlob(blobs, on, room, id, stamp, upload, cap, () => result(bound, kept));
              result(bound, kept);
            };
            const write = () => {
              if (previous?.dead === dead && previous.stamp === stamp && previous.wire === wire) {
                return complete(floor, true);
              }
              records.put({ room, id, stamp, dead, wire });
              modified = true;
              if (previous?.dead === dead) return complete(floor, true);
              trim(records, floors, on, room, dead, policy.posts, cutoff => {
                const kept = !cutoff || indexedDB.cmp([stamp, id], [cutoff.stamp, cutoff.id]) > 0;
                if (kept) mark?.();
                const advanced = dead && cutoff && (!floor || indexedDB.cmp([cutoff.stamp, cutoff.id], [floor.stamp, floor.id]) > 0);
                complete(advanced ? cutoff : floor, kept);
              });
            };
            if (withdrawn) deleteBlob(blobs, on, [room, id], () => deleteBlob(thumbnails, on, [room, id], write));
            else write();
          };
          if (withdrawn) return store();
          on(keys.get(ruleKey(scope, room)), row => {
            const reject = reason => finish({floor: encodeFloor(floor), kept: false, reason});
            if (row?.rules.blocked.includes(author)) return reject('blocked');
            if (previous) return store();
            admit(keys, on, room, author, id, stamp, policyLimits, mark => {
              if (typeof mark === 'string') reject(mark); else store(mark);
            });
          });
        });
      });
    });
  });
  if (outcome.kept && preview) {
    // IndexedDB cannot roll back a subset of a transaction. Cache the optional
    // preview separately, rechecking the record in case another tab removed it.
    try {
      await transaction(['keys', 'records', 'thumbnails'], (tx, on, finish) => {
        on(tx.objectStore('records').get([room, id]), row => {
          if (!row || row.dead || row.wire !== wire) return finish();
          putBlob(tx.objectStore('thumbnails'), on, room, id, stamp, preview, previewCap, finish);
        });
      });
    } catch {
      // The original and record are already committed.
    }
  }
  return outcome;
}

// Preserve the original attachment accounting key when upgrading v3 databases.
const blobBytesKey = blobs => [blobs.name === 'blobs' ? 'blob-bytes' : 'thumbnail-bytes'];

// Account for deletion using the compound index, not the byte-bearing row.
// Every caller serializes the deletes inside its record/cache transaction.
function deleteBlob(blobs, on, key, done) {
  const keys = blobs.transaction.objectStore('keys');
  on(blobs.index('byPost').openKeyCursor(prefix(key)), cursor => {
    if (!cursor) return done();
    const size = cursor.key[2];
    blobs.delete(key);
    const bytesKey = blobBytesKey(blobs);
    on(keys.get(bytesKey), total => {
      keys.put(total - size, bytesKey);
      done();
    });
  });
}

// Bound the cache without scanning any body or any unaffected cached attachment.
function putBlob(blobs, on, room, id, stamp, data, cap, done) {
  const size = data.byteLength, keys = blobs.transaction.objectStore('keys');
  if (size > cap) throw new RangeError('invalid attachment size');
  const bytesKey = blobBytesKey(blobs);
  deleteBlob(blobs, on, [room, id], () => on(keys.get(bytesKey), previous => {
    let used = (previous ?? 0) + size;
    const save = () => {
      blobs.put({room, id, stamp, saved: Date.now(), size, data});
      keys.put(used, bytesKey);
      done();
    };
    if (used <= cap) return save();
    on(blobs.index('age').openKeyCursor(), cursor => {
      if (!cursor) throw new Error('invalid attachment accounting');
      used -= cursor.key[1];
      blobs.delete(cursor.primaryKey);
      if (used > cap) cursor.continue();
      else save();
    });
  }));
}

export function expireBlobs(now) {
  return transaction(['keys', 'blobs', 'thumbnails'], (tx, on, finish) => {
    readPolicy(tx.objectStore('keys'), on, policy => {
      const expired = IDBKeyRange.upperBound(now - day * policy.days);
      erase(tx.objectStore('blobs').index('stamp'), expired, on, () =>
        erase(tx.objectStore('thumbnails').index('stamp'), expired, on, finish));
    });
  });
}

// Check the latest record and local rules in the same transaction as the byte
// read/write. A different tab can retract the post, shrink retention, or block
// its sender even between a session's model refresh and an attachment operation.
function withBlobRecord(tx, on, scope, room, id, now, sharing, posts, skew, done) {
  const keys = tx.objectStore('keys'), records = tx.objectStore('records');
  on(keys.get(prefKey(scope, room)), pref => {
    if (pref?.visibility === 'blocked') return done(null);
    on(keys.get(['managed', scope, room]), managed => {
      if (managed && JSON.parse(managed).room.owner?.closed) return done(null);
      readPolicy(keys, on, policy => on(records.get([room, id]), row => {
        const days = sharing ? Math.min(syncDays, policy.days) : policy.days;
        if (!row || row.dead || row.stamp <= now - day * days || row.stamp > now + skew)
          return done(null);
        const {author, body} = JSON.parse(row.wire);
        if (!body.message?.rich?.image) return done(null);
        on(keys.get(ruleKey(scope, room)), saved => {
          const rules = saved?.rules;
          if (rules?.blocked.includes(author) || (!sharing &&
              (rules?.muted.includes(author) || rules?.words.some(word => body.message.text.includes(word)))))
            return done(null);
          if (!sharing) return done(row);
          const newer = IDBKeyRange.bound([room, 0, row.stamp, id], [room, 0, now + skew, []], true);
          on(records.index('rank').count(newer), count => done(count < posts ? row : null));
        });
      }));
    });
  });
}

export function getBlob(scope, room, id, now, sharing, posts, skew, name = 'blobs') {
  return transaction(['keys', 'records', name], (tx, on, finish) => {
    withBlobRecord(tx, on, scope, room, id, now, sharing, posts, skew, row => {
      if (!row) return finish([]);
      on(tx.objectStore(name).get([room, id]), blob => {
        finish(blob ? [row.wire, blob.data] : []);
      });
    });
  }, 'readonly');
}

export function cacheBlob(scope, room, id, wire, now, skew, data, cap, name = 'blobs') {
  // `data` is an owned JS Uint8Array supplied by Rust, not a borrowed WASM view.
  return transaction(['keys', 'records', name], (tx, on, finish) => {
    withBlobRecord(tx, on, scope, room, id, now, false, 0, skew, row => {
      if (!row || row.wire !== wire) return finish(false);
      putBlob(tx.objectStore(name), on, room, id, row.stamp, data, cap, () => finish(true));
    });
  });
}
