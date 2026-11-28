// IndexedDB copy of every audio frame not yet confirmed on the daemon's disk. A frame is saved
// here before it is sent, and deleted only once the daemon acknowledges it, so a closed browser,
// a crashed extension or a dropped connection loses nothing: the next connection replays it.

const DB_NAME = 'vxscribe-live';
const STORE = 'frames';

function request(req) {
  return new Promise((resolve, reject) => {
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error);
  });
}

function done(tx) {
  return new Promise((resolve, reject) => {
    tx.oncomplete = () => resolve();
    tx.onabort = tx.onerror = () => reject(tx.error || new Error('IndexedDB transaction failed'));
  });
}

export class IdbFrameStore {
  constructor(indexedDB = globalThis.indexedDB) {
    if (!indexedDB) throw new Error('IndexedDB is not available, so audio cannot be kept safe locally');
    this.idb = indexedDB;
    this.db = null;
  }

  async open() {
    if (this.db) return this.db;
    const req = this.idb.open(DB_NAME, 1);
    req.onupgradeneeded = () => {
      req.result.createObjectStore(STORE, { keyPath: ['session', 'seq'] });
    };
    this.db = await request(req);
    return this.db;
  }

  async put(session, seq, bytes) {
    const db = await this.open();
    const tx = db.transaction(STORE, 'readwrite');
    tx.objectStore(STORE).put({ session, seq, bytes });
    await done(tx);
  }

  /** Frames with from <= seq < to, in order. */
  async range(session, from, to) {
    if (to <= from) return [];
    const db = await this.open();
    const tx = db.transaction(STORE, 'readonly');
    const rows = await request(tx.objectStore(STORE).getAll(IDBKeyRange.bound([session, from], [session, to - 1])));
    return rows.map((r) => ({ seq: r.seq, bytes: r.bytes }));
  }

  async deleteBelow(session, seq) {
    if (seq <= 0) return;
    const db = await this.open();
    const tx = db.transaction(STORE, 'readwrite');
    tx.objectStore(STORE).delete(IDBKeyRange.bound([session, 0], [session, seq - 1]));
    await done(tx);
  }

  /** Highest stored seq for the session, or -1. */
  async maxSeq(session) {
    const db = await this.open();
    const tx = db.transaction(STORE, 'readonly');
    const range = IDBKeyRange.bound([session, 0], [session, Number.MAX_SAFE_INTEGER]);
    const cursor = await request(tx.objectStore(STORE).openCursor(range, 'prev'));
    return cursor ? cursor.value.seq : -1;
  }

  async count(session) {
    const db = await this.open();
    const tx = db.transaction(STORE, 'readonly');
    return request(tx.objectStore(STORE).count(IDBKeyRange.bound([session, 0], [session, Number.MAX_SAFE_INTEGER])));
  }

  async clear(session) {
    await this.deleteBelow(session, Number.MAX_SAFE_INTEGER);
  }
}
