//! Alternative [`Store`] backends, each a swappable option (E122 bake-off).
//!
//! Every backend keeps the same contract as [`FsStore`](crate::FsStore):
//! objects are written once under their id, and refs move by compare-and-swap.
//! What differs is the layout on disk and when bytes become durable:
//!
//! - [`FsStore`](crate::FsStore) (the default) writes one file per object and
//!   fsyncs every object.
//! - [`PackStore`] appends objects to a pack file and makes them durable, with
//!   one fsync, when a ref moves. Sealed packs get a sorted index with a
//!   256-way fanout, as in git's pack index v2.
//! - The key-value engines ([`KvStore`] over SQLite, LMDB, redb, fjall or
//!   RocksDB, each behind a cargo feature) buffer new objects and commit them
//!   in the same transaction as the ref move, so a ref never points at an
//!   object that is not durable.
//!
//! None of these changes the bytes of any object: a store only keeps them.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use crate::store::check_ref_name;
use crate::{Error, Id, Store};

#[cfg(any(
    feature = "store-fjall",
    feature = "store-lmdb",
    feature = "store-redb",
    feature = "store-rocksdb",
    feature = "store-sqlite"
))]
fn other<E: std::fmt::Display>(e: E) -> Error {
    Error::Io(io::Error::other(e.to_string()))
}

// ---------------------------------------------------------------------------
// Key-value engines behind one adapter.

/// The two tables every key-value backend keeps.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Table {
    Objects,
    Refs,
}

/// One write in an atomic batch: `None` deletes the key.
pub struct KvOp<'a> {
    pub table: Table,
    pub key: &'a [u8],
    pub value: Option<&'a [u8]>,
}

/// One key and its value.
pub type Entry = (Vec<u8>, Vec<u8>);

/// The few operations a key-value engine must offer to back a [`Store`].
pub trait Kv {
    fn get(&self, table: Table, key: &[u8]) -> Result<Option<Vec<u8>>, Error>;
    fn contains(&self, table: Table, key: &[u8]) -> Result<bool, Error> {
        Ok(self.get(table, key)?.is_some())
    }
    /// Keys of `table` starting with `prefix`, in order.
    fn keys(&self, table: Table, prefix: &[u8]) -> Result<Vec<Vec<u8>>, Error>;
    fn entries(&self, table: Table) -> Result<Vec<Entry>, Error>;
    /// Apply `ops` atomically and durably. With a `guard`, first check inside
    /// the same transaction that ref `guard.0` currently holds `guard.1`, and
    /// fail with [`Error::RefConflict`] (applying nothing) if it does not.
    fn apply(&mut self, ops: &[KvOp], guard: Option<(&str, Option<&[u8]>)>) -> Result<(), Error>;
}

/// New objects wait in memory until a ref moves or this many bytes are
/// waiting; then they are committed in one transaction.
pub const KV_FLUSH_BYTES: usize = 64 << 20;

/// A [`Store`] over any [`Kv`] engine. Objects written since the last commit
/// are readable at once, and become durable together with the next ref move.
pub struct KvStore<K: Kv> {
    kv: K,
    pending: BTreeMap<Id, Option<Vec<u8>>>,
    pending_bytes: usize,
}

impl<K: Kv> KvStore<K> {
    pub fn new(kv: K) -> KvStore<K> {
        KvStore {
            kv,
            pending: BTreeMap::new(),
            pending_bytes: 0,
        }
    }

    pub fn engine(&self) -> &K {
        &self.kv
    }

    /// Commit waiting objects without moving a ref.
    pub fn sync(&mut self) -> Result<(), Error> {
        self.commit(None)
    }

    fn commit(&mut self, guard_and_ref: Option<(&str, Option<Id>, Id)>) -> Result<(), Error> {
        if self.pending.is_empty() && guard_and_ref.is_none() {
            return Ok(());
        }
        let expected = guard_and_ref.and_then(|(_, e, _)| e).map(|e| *e.as_bytes());
        let new = guard_and_ref.map(|(_, _, n)| *n.as_bytes());
        let mut ops: Vec<KvOp> = self
            .pending
            .iter()
            .map(|(id, v)| KvOp {
                table: Table::Objects,
                key: id.as_bytes(),
                value: v.as_deref(),
            })
            .collect();
        if let (Some((name, _, _)), Some(new)) = (guard_and_ref, new.as_ref()) {
            ops.push(KvOp {
                table: Table::Refs,
                key: name.as_bytes(),
                value: Some(new),
            });
        }
        let guard = guard_and_ref.map(|(name, _, _)| (name, expected.as_ref().map(|e| &e[..])));
        self.kv.apply(&ops, guard)?;
        self.pending.clear();
        self.pending_bytes = 0;
        Ok(())
    }

    fn stage(&mut self, id: Id, value: Option<Vec<u8>>) -> Result<(), Error> {
        self.pending_bytes += value.as_ref().map_or(0, Vec::len) + 32;
        self.pending.insert(id, value);
        if self.pending_bytes >= KV_FLUSH_BYTES {
            self.sync()?;
        }
        Ok(())
    }
}

impl<K: Kv> Drop for KvStore<K> {
    fn drop(&mut self) {
        let _ = self.sync();
    }
}

fn parse_id(key: &[u8]) -> Option<Id> {
    <[u8; 32]>::try_from(key).ok().map(Id::from_bytes)
}

impl<K: Kv> Store for KvStore<K> {
    fn sync(&mut self) -> Result<(), Error> {
        KvStore::sync(self)
    }
    fn write(&mut self, id: Id, encoded: &[u8]) -> Result<bool, Error> {
        if self.has(&id) {
            return Ok(false);
        }
        self.stage(id, Some(encoded.to_vec()))?;
        Ok(true)
    }

    fn replace(&mut self, id: Id, encoded: &[u8]) -> Result<(), Error> {
        self.stage(id, Some(encoded.to_vec()))
    }

    fn read(&self, id: &Id) -> Result<Vec<u8>, Error> {
        match self.pending.get(id) {
            Some(Some(v)) => Ok(v.clone()),
            Some(None) => Err(Error::NotFound(*id)),
            None => self
                .kv
                .get(Table::Objects, id.as_bytes())?
                .ok_or(Error::NotFound(*id)),
        }
    }

    fn has(&self, id: &Id) -> bool {
        match self.pending.get(id) {
            Some(v) => v.is_some(),
            None => self
                .kv
                .contains(Table::Objects, id.as_bytes())
                .unwrap_or(false),
        }
    }

    fn ids(&self) -> Result<Vec<Id>, Error> {
        self.ids_with_prefix(&[])
    }

    fn ids_with_prefix(&self, prefix: &[u8]) -> Result<Vec<Id>, Error> {
        let mut out: BTreeMap<Id, bool> = BTreeMap::new();
        for key in self.kv.keys(Table::Objects, prefix)? {
            if let Some(id) = parse_id(&key) {
                out.insert(id, true);
            }
        }
        for (id, v) in &self.pending {
            if id.as_bytes().starts_with(prefix) {
                out.insert(*id, v.is_some());
            }
        }
        Ok(out
            .into_iter()
            .filter(|(_, live)| *live)
            .map(|(id, _)| id)
            .collect())
    }

    fn delete(&mut self, id: &Id) -> Result<(), Error> {
        if !self.has(id) {
            return Err(Error::NotFound(*id));
        }
        self.stage(*id, None)
    }

    fn get_ref(&self, name: &str) -> Result<Option<Id>, Error> {
        check_ref_name(name)?;
        match self.kv.get(Table::Refs, name.as_bytes())? {
            None => Ok(None),
            Some(v) => parse_id(&v).map(Some).ok_or(Error::Decode("ref value")),
        }
    }

    fn set_ref(&mut self, name: &str, expected: Option<Id>, new: Id) -> Result<(), Error> {
        check_ref_name(name)?;
        self.commit(Some((name, expected, new)))
    }

    fn refs(&self) -> Result<Vec<(String, Id)>, Error> {
        let mut out = Vec::new();
        for (k, v) in self.kv.entries(Table::Refs)? {
            let name = String::from_utf8(k).map_err(|_| Error::Decode("ref name"))?;
            out.push((name, parse_id(&v).ok_or(Error::Decode("ref value"))?));
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// SQLite (WAL).

#[cfg(feature = "store-sqlite")]
pub mod sqlite {
    use super::*;
    use rusqlite::{Connection, OptionalExtension, params};

    /// `synchronous=FULL` syncs the WAL on every commit (durable); `NORMAL`
    /// syncs only at checkpoints, so a power cut can lose the last commits.
    #[derive(Clone, Copy, Debug)]
    pub enum Sync {
        Full,
        Normal,
    }

    pub struct Sqlite {
        conn: Connection,
    }

    fn table(t: Table) -> &'static str {
        match t {
            Table::Objects => "objects",
            Table::Refs => "refs",
        }
    }

    impl Sqlite {
        pub fn open(dir: impl AsRef<Path>, sync: Sync) -> Result<Sqlite, Error> {
            fs::create_dir_all(dir.as_ref())?;
            let conn = Connection::open(dir.as_ref().join("store.sqlite")).map_err(other)?;
            let sync = match sync {
                Sync::Full => "FULL",
                Sync::Normal => "NORMAL",
            };
            // On macOS, SQLite's fsync does not flush the drive's cache unless
            // asked (fullfsync is off by default); the other backends use
            // F_FULLFSYNC, so Full asks for it too, for a like-for-like test.
            let full = if cfg!(target_os = "macos") && sync == "FULL" {
                "PRAGMA fullfsync=ON; PRAGMA checkpoint_fullfsync=ON;"
            } else {
                ""
            };
            conn.execute_batch(&format!(
                "{full} PRAGMA journal_mode=WAL; PRAGMA synchronous={sync};
                 CREATE TABLE IF NOT EXISTS objects(k BLOB PRIMARY KEY, v BLOB NOT NULL);
                 CREATE TABLE IF NOT EXISTS refs(k BLOB PRIMARY KEY, v BLOB NOT NULL);"
            ))
            .map_err(other)?;
            Ok(Sqlite { conn })
        }
    }

    impl Kv for Sqlite {
        fn get(&self, t: Table, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
            let sql = format!("SELECT v FROM {} WHERE k = ?1", table(t));
            let mut st = self.conn.prepare_cached(&sql).map_err(other)?;
            st.query_row(params![key], |r| r.get(0))
                .optional()
                .map_err(other)
        }

        fn contains(&self, t: Table, key: &[u8]) -> Result<bool, Error> {
            let sql = format!("SELECT 1 FROM {} WHERE k = ?1", table(t));
            let mut st = self.conn.prepare_cached(&sql).map_err(other)?;
            Ok(st
                .query_row(params![key], |_| Ok(()))
                .optional()
                .map_err(other)?
                .is_some())
        }

        fn keys(&self, t: Table, prefix: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
            let sql = format!("SELECT k FROM {} WHERE k >= ?1 ORDER BY k", table(t));
            let mut st = self.conn.prepare_cached(&sql).map_err(other)?;
            let rows = st
                .query_map(params![prefix], |r| r.get::<_, Vec<u8>>(0))
                .map_err(other)?;
            let mut out = Vec::new();
            for k in rows {
                let k = k.map_err(other)?;
                if !k.starts_with(prefix) {
                    break;
                }
                out.push(k);
            }
            Ok(out)
        }

        fn entries(&self, t: Table) -> Result<Vec<Entry>, Error> {
            let sql = format!("SELECT k, v FROM {} ORDER BY k", table(t));
            let mut st = self.conn.prepare_cached(&sql).map_err(other)?;
            let rows = st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(other)?;
            rows.collect::<Result<_, _>>().map_err(other)
        }

        fn apply(
            &mut self,
            ops: &[KvOp],
            guard: Option<(&str, Option<&[u8]>)>,
        ) -> Result<(), Error> {
            let tx = self
                .conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(other)?;
            if let Some((name, expected)) = guard {
                let now: Option<Vec<u8>> = tx
                    .query_row(
                        "SELECT v FROM refs WHERE k = ?1",
                        params![name.as_bytes()],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(other)?;
                if now.as_deref() != expected {
                    return Err(Error::RefConflict(name.into()));
                }
            }
            for op in ops {
                match op.value {
                    Some(v) => {
                        let sql = format!(
                            "INSERT OR REPLACE INTO {} (k, v) VALUES (?1, ?2)",
                            table(op.table)
                        );
                        tx.prepare_cached(&sql)
                            .map_err(other)?
                            .execute(params![op.key, v])
                            .map_err(other)?;
                    }
                    None => {
                        let sql = format!("DELETE FROM {} WHERE k = ?1", table(op.table));
                        tx.prepare_cached(&sql)
                            .map_err(other)?
                            .execute(params![op.key])
                            .map_err(other)?;
                    }
                }
            }
            tx.commit().map_err(other)
        }
    }

    pub fn open(dir: impl AsRef<Path>, sync: Sync) -> Result<KvStore<Sqlite>, Error> {
        Ok(KvStore::new(Sqlite::open(dir, sync)?))
    }
}

// ---------------------------------------------------------------------------
// LMDB (through heed).

#[cfg(feature = "store-lmdb")]
pub mod lmdb {
    use super::*;
    use heed::types::Bytes;
    use heed::{Database, Env, EnvOpenOptions};

    pub struct Lmdb {
        env: Env,
        objects: Database<Bytes, Bytes>,
        refs: Database<Bytes, Bytes>,
    }

    /// The largest the map may grow. The file is sparse and grows as used.
    pub const MAP_SIZE: usize = 1 << 40;

    impl Lmdb {
        pub fn open(dir: impl AsRef<Path>) -> Result<Lmdb, Error> {
            fs::create_dir_all(dir.as_ref())?;
            // Safety: one Env per directory per process (the bake-off opens
            // each store once), and none of LMDB's unsafe flags is set.
            let env = unsafe {
                EnvOpenOptions::new()
                    .map_size(MAP_SIZE)
                    .max_dbs(2)
                    .open(dir.as_ref())
            }
            .map_err(other)?;
            let mut w = env.write_txn().map_err(other)?;
            let objects = env
                .create_database(&mut w, Some("objects"))
                .map_err(other)?;
            let refs = env.create_database(&mut w, Some("refs")).map_err(other)?;
            w.commit().map_err(other)?;
            Ok(Lmdb { env, objects, refs })
        }

        fn db(&self, t: Table) -> Database<Bytes, Bytes> {
            match t {
                Table::Objects => self.objects,
                Table::Refs => self.refs,
            }
        }
    }

    impl Kv for Lmdb {
        fn get(&self, t: Table, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
            let r = self.env.read_txn().map_err(other)?;
            Ok(self.db(t).get(&r, key).map_err(other)?.map(<[u8]>::to_vec))
        }

        fn keys(&self, t: Table, prefix: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
            let r = self.env.read_txn().map_err(other)?;
            let mut out = Vec::new();
            // LMDB rejects an empty key, so an empty prefix walks everything.
            if prefix.is_empty() {
                for kv in self.db(t).iter(&r).map_err(other)? {
                    out.push(kv.map_err(other)?.0.to_vec());
                }
            } else {
                for kv in self.db(t).prefix_iter(&r, prefix).map_err(other)? {
                    out.push(kv.map_err(other)?.0.to_vec());
                }
            }
            Ok(out)
        }

        fn entries(&self, t: Table) -> Result<Vec<Entry>, Error> {
            let r = self.env.read_txn().map_err(other)?;
            let mut out = Vec::new();
            for kv in self.db(t).iter(&r).map_err(other)? {
                let (k, v) = kv.map_err(other)?;
                out.push((k.to_vec(), v.to_vec()));
            }
            Ok(out)
        }

        fn apply(
            &mut self,
            ops: &[KvOp],
            guard: Option<(&str, Option<&[u8]>)>,
        ) -> Result<(), Error> {
            let mut w = self.env.write_txn().map_err(other)?;
            if let Some((name, expected)) = guard
                && self.refs.get(&w, name.as_bytes()).map_err(other)? != expected
            {
                return Err(Error::RefConflict(name.into()));
            }
            for op in ops {
                let db = self.db(op.table);
                match op.value {
                    Some(v) => db.put(&mut w, op.key, v).map_err(other)?,
                    None => {
                        db.delete(&mut w, op.key).map_err(other)?;
                    }
                }
            }
            w.commit().map_err(other)
        }
    }

    pub fn open(dir: impl AsRef<Path>) -> Result<KvStore<Lmdb>, Error> {
        Ok(KvStore::new(Lmdb::open(dir)?))
    }
}

// ---------------------------------------------------------------------------
// redb (copy-on-write B-trees, pure Rust).

#[cfg(feature = "store-redb")]
pub mod redb_store {
    use super::*;
    use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};

    const OBJECTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("objects");
    const REFS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("refs");

    fn def(t: Table) -> TableDefinition<'static, &'static [u8], &'static [u8]> {
        match t {
            Table::Objects => OBJECTS,
            Table::Refs => REFS,
        }
    }

    pub struct Redb {
        db: Database,
    }

    impl Redb {
        pub fn open(dir: impl AsRef<Path>) -> Result<Redb, Error> {
            fs::create_dir_all(dir.as_ref())?;
            let db = Database::create(dir.as_ref().join("store.redb")).map_err(other)?;
            let w = db.begin_write().map_err(other)?;
            w.open_table(OBJECTS).map_err(other)?;
            w.open_table(REFS).map_err(other)?;
            w.commit().map_err(other)?;
            Ok(Redb { db })
        }
    }

    impl Kv for Redb {
        fn get(&self, t: Table, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
            let r = self.db.begin_read().map_err(other)?;
            let table = r.open_table(def(t)).map_err(other)?;
            Ok(table.get(key).map_err(other)?.map(|v| v.value().to_vec()))
        }

        fn keys(&self, t: Table, prefix: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
            let r = self.db.begin_read().map_err(other)?;
            let table = r.open_table(def(t)).map_err(other)?;
            let mut out = Vec::new();
            for kv in table.range(prefix..).map_err(other)? {
                let k = kv.map_err(other)?.0.value().to_vec();
                if !k.starts_with(prefix) {
                    break;
                }
                out.push(k);
            }
            Ok(out)
        }

        fn entries(&self, t: Table) -> Result<Vec<Entry>, Error> {
            let r = self.db.begin_read().map_err(other)?;
            let table = r.open_table(def(t)).map_err(other)?;
            let mut out = Vec::new();
            for kv in table.iter().map_err(other)? {
                let (k, v) = kv.map_err(other)?;
                out.push((k.value().to_vec(), v.value().to_vec()));
            }
            Ok(out)
        }

        fn apply(
            &mut self,
            ops: &[KvOp],
            guard: Option<(&str, Option<&[u8]>)>,
        ) -> Result<(), Error> {
            let w = self.db.begin_write().map_err(other)?;
            {
                if let Some((name, expected)) = guard {
                    let refs = w.open_table(REFS).map_err(other)?;
                    let now = refs
                        .get(name.as_bytes())
                        .map_err(other)?
                        .map(|v| v.value().to_vec());
                    if now.as_deref() != expected {
                        drop(refs);
                        w.abort().map_err(other)?;
                        return Err(Error::RefConflict(name.into()));
                    }
                }
                let mut objects = w.open_table(OBJECTS).map_err(other)?;
                let mut refs = w.open_table(REFS).map_err(other)?;
                for op in ops {
                    let table = if op.table == Table::Objects {
                        &mut objects
                    } else {
                        &mut refs
                    };
                    match op.value {
                        Some(v) => {
                            table.insert(op.key, v).map_err(other)?;
                        }
                        None => {
                            table.remove(op.key).map_err(other)?;
                        }
                    }
                }
            }
            w.commit().map_err(other)
        }
    }

    pub fn open(dir: impl AsRef<Path>) -> Result<KvStore<Redb>, Error> {
        Ok(KvStore::new(Redb::open(dir)?))
    }
}

// ---------------------------------------------------------------------------
// fjall (a Rust LSM tree), with or without key-value separation.

#[cfg(feature = "store-fjall")]
pub mod fjall_store {
    use super::*;
    use fjall::{Database, Keyspace, KeyspaceCreateOptions, KvSeparationOptions, PersistMode};

    pub struct Fjall {
        db: Database,
        objects: Keyspace,
        refs: Keyspace,
    }

    impl Fjall {
        /// `separate`: keep values of 1 KiB or more in blob files beside the
        /// tree (WiscKey-style key-value separation), so compaction moves only keys.
        pub fn open(dir: impl AsRef<Path>, separate: bool) -> Result<Fjall, Error> {
            let db = Database::builder(dir.as_ref()).open().map_err(other)?;
            let objects = db
                .keyspace("objects", || {
                    let o = KeyspaceCreateOptions::default();
                    if separate {
                        o.with_kv_separation(Some(KvSeparationOptions::default()))
                    } else {
                        o
                    }
                })
                .map_err(other)?;
            let refs = db
                .keyspace("refs", KeyspaceCreateOptions::default)
                .map_err(other)?;
            Ok(Fjall { db, objects, refs })
        }

        fn ks(&self, t: Table) -> &Keyspace {
            match t {
                Table::Objects => &self.objects,
                Table::Refs => &self.refs,
            }
        }
    }

    impl Kv for Fjall {
        fn get(&self, t: Table, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
            Ok(self.ks(t).get(key).map_err(other)?.map(|v| v.to_vec()))
        }

        fn contains(&self, t: Table, key: &[u8]) -> Result<bool, Error> {
            self.ks(t).contains_key(key).map_err(other)
        }

        fn keys(&self, t: Table, prefix: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
            let mut out = Vec::new();
            for g in self.ks(t).prefix(prefix) {
                out.push(g.key().map_err(other)?.to_vec());
            }
            Ok(out)
        }

        fn entries(&self, t: Table) -> Result<Vec<Entry>, Error> {
            let mut out = Vec::new();
            for g in self.ks(t).iter() {
                let (k, v) = g.into_inner().map_err(other)?;
                out.push((k.to_vec(), v.to_vec()));
            }
            Ok(out)
        }

        fn apply(
            &mut self,
            ops: &[KvOp],
            guard: Option<(&str, Option<&[u8]>)>,
        ) -> Result<(), Error> {
            // fjall locks its directory to one process, and `&mut self` makes
            // this the only writer, so checking before the batch is a true CAS.
            if let Some((name, expected)) = guard
                && self.refs.get(name.as_bytes()).map_err(other)?.as_deref() != expected
            {
                return Err(Error::RefConflict(name.into()));
            }
            let mut batch = self.db.batch().durability(Some(PersistMode::SyncAll));
            for op in ops {
                match op.value {
                    Some(v) => batch.insert(self.ks(op.table), op.key, v),
                    None => batch.remove(self.ks(op.table), op.key),
                }
            }
            batch.commit().map_err(other)
        }
    }

    pub fn open(dir: impl AsRef<Path>, separate: bool) -> Result<KvStore<Fjall>, Error> {
        Ok(KvStore::new(Fjall::open(dir, separate)?))
    }
}

// ---------------------------------------------------------------------------
// RocksDB, with or without BlobDB (key-value separation).

#[cfg(feature = "store-rocksdb")]
pub mod rocks {
    use super::*;
    use rocksdb::{
        ColumnFamilyDescriptor, DB, DBCompressionType, Options, WriteBatch, WriteOptions,
    };

    pub struct Rocks {
        db: DB,
    }

    fn cf(t: Table) -> &'static str {
        match t {
            Table::Objects => "objects",
            Table::Refs => "refs",
        }
    }

    impl Rocks {
        /// Objects are already compressed by the kernel, so the objects column
        /// family stores them uncompressed. `blobs`: BlobDB for values of 1 KiB or more.
        pub fn open(dir: impl AsRef<Path>, blobs: bool) -> Result<Rocks, Error> {
            let mut db_opts = Options::default();
            db_opts.create_if_missing(true);
            db_opts.create_missing_column_families(true);
            let mut objects = Options::default();
            objects.set_compression_type(DBCompressionType::None);
            if blobs {
                objects.set_enable_blob_files(true);
                objects.set_min_blob_size(1024);
                objects.set_blob_compression_type(DBCompressionType::None);
            }
            let cfs = vec![
                ColumnFamilyDescriptor::new("objects", objects),
                ColumnFamilyDescriptor::new("refs", Options::default()),
            ];
            let db = DB::open_cf_descriptors(&db_opts, dir.as_ref(), cfs).map_err(other)?;
            Ok(Rocks { db })
        }
    }

    impl Kv for Rocks {
        fn get(&self, t: Table, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
            let h = self.db.cf_handle(cf(t)).unwrap();
            self.db.get_cf(h, key).map_err(other)
        }

        fn keys(&self, t: Table, prefix: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
            let h = self.db.cf_handle(cf(t)).unwrap();
            let mode = rocksdb::IteratorMode::From(prefix, rocksdb::Direction::Forward);
            let mut out = Vec::new();
            for kv in self.db.iterator_cf(h, mode) {
                let (k, _) = kv.map_err(other)?;
                if !k.starts_with(prefix) {
                    break;
                }
                out.push(k.to_vec());
            }
            Ok(out)
        }

        fn entries(&self, t: Table) -> Result<Vec<Entry>, Error> {
            let h = self.db.cf_handle(cf(t)).unwrap();
            let mut out = Vec::new();
            for kv in self.db.iterator_cf(h, rocksdb::IteratorMode::Start) {
                let (k, v) = kv.map_err(other)?;
                out.push((k.to_vec(), v.to_vec()));
            }
            Ok(out)
        }

        fn apply(
            &mut self,
            ops: &[KvOp],
            guard: Option<(&str, Option<&[u8]>)>,
        ) -> Result<(), Error> {
            // RocksDB locks its directory to one process; `&mut self` makes this
            // the only writer, so checking before the batch is a true CAS.
            if let Some((name, expected)) = guard
                && self.get(Table::Refs, name.as_bytes())?.as_deref() != expected
            {
                return Err(Error::RefConflict(name.into()));
            }
            let mut batch = WriteBatch::default();
            for op in ops {
                let h = self.db.cf_handle(cf(op.table)).unwrap();
                match op.value {
                    Some(v) => batch.put_cf(h, op.key, v),
                    None => batch.delete_cf(h, op.key),
                }
            }
            let mut w = WriteOptions::default();
            w.set_sync(true);
            self.db.write_opt(batch, &w).map_err(other)
        }
    }

    pub fn open(dir: impl AsRef<Path>, blobs: bool) -> Result<KvStore<Rocks>, Error> {
        Ok(KvStore::new(Rocks::open(dir, blobs)?))
    }
}

// ---------------------------------------------------------------------------
// Pack files: append-only, one fsync per ref move, git-style sorted index.

/// A pack is sealed (indexed, then never written again) once it reaches this size.
pub const PACK_SEAL_BYTES: u64 = 512 << 20;
/// The open pack's index is checkpointed after this many new bytes, and on close.
pub const PACK_CKPT_BYTES: u64 = 64 << 20;
const TOMBSTONE: u32 = u32::MAX;
const RECORD_HEAD: u64 = 32 + 4;
const IDX_MAGIC: &[u8; 8] = b"ikamidx1";
const IDX_ENTRY: u64 = 32 + 8 + 4;
const IDX_HEAD: u64 = 8 + 8 + 256 * 4;

/// One sealed pack and its index, opened lazily: only the fanout is read at open.
struct Sealed {
    pack: File,
    idx: File,
    fanout: [u32; 256],
    filter: Option<Box<Filter>>, // E175
}

impl Sealed {
    fn entry(&self, i: u32) -> Result<(Id, u64, u32), Error> {
        let mut e = [0u8; IDX_ENTRY as usize];
        self.idx
            .read_exact_at(&mut e, IDX_HEAD + i as u64 * IDX_ENTRY)?;
        let id = Id::from_bytes(e[..32].try_into().unwrap());
        Ok((
            id,
            u64::from_le_bytes(e[32..40].try_into().unwrap()),
            u32::from_le_bytes(e[40..44].try_into().unwrap()),
        ))
    }

    /// Every entry of the index, in id order, read in large blocks (E367)
    /// rather than one read an entry.
    fn entries(&self) -> Result<Vec<(Id, u64, u32)>, Error> {
        let n = self.fanout[255] as u64;
        let mut out = Vec::with_capacity(n as usize);
        let per = (1u64 << 20) / IDX_ENTRY; // entries a block
        let mut buf = Vec::new();
        let mut i = 0u64;
        while i < n {
            let k = per.min(n - i);
            buf.resize((k * IDX_ENTRY) as usize, 0);
            self.idx.read_exact_at(&mut buf, IDX_HEAD + i * IDX_ENTRY)?;
            for e in buf.chunks_exact(IDX_ENTRY as usize) {
                out.push((
                    Id::from_bytes(e[..32].try_into().unwrap()),
                    u64::from_le_bytes(e[32..40].try_into().unwrap()),
                    u32::from_le_bytes(e[40..44].try_into().unwrap()),
                ));
            }
            i += k;
        }
        Ok(out)
    }

    /// Offset and length of `id` (length `TOMBSTONE` if deleted here).
    fn find(&self, id: &Id) -> Result<Option<(u64, u32)>, Error> {
        if let Some(f) = &self.filter
            && !f.may_have(id)
        {
            return Ok(None);
        }
        let b = id.as_bytes()[0] as usize;
        let (mut lo, mut hi) = (if b == 0 { 0 } else { self.fanout[b - 1] }, self.fanout[b]);
        let mut key = [0u8; 32];
        // Ids are hashes, so uniform: guess the position from the id's next
        // bytes (interpolation search, about log log n reads), then fall
        // back to halving if the guesses stop closing in.
        let pos = |k: &[u8]| u64::from_be_bytes(k[1..9].try_into().unwrap());
        let target = pos(id.as_bytes());
        let (mut lo_key, mut hi_key) = (0u64, u64::MAX);
        let mut guesses = 0;
        while lo < hi {
            let mid = if guesses < 6 && hi - lo > 8 && lo_key < hi_key {
                guesses += 1;
                let span = (hi - lo) as u128;
                let frac =
                    (target.saturating_sub(lo_key)) as u128 * span / (hi_key - lo_key) as u128;
                lo + (frac as u32).min(hi - lo - 1)
            } else {
                lo + (hi - lo) / 2
            };
            self.idx
                .read_exact_at(&mut key, IDX_HEAD + mid as u64 * IDX_ENTRY)?;
            match key[..].cmp(id.as_bytes()) {
                std::cmp::Ordering::Less => {
                    lo = mid + 1;
                    lo_key = pos(&key);
                }
                std::cmp::Ordering::Greater => {
                    hi = mid;
                    hi_key = pos(&key);
                }
                std::cmp::Ordering::Equal => {
                    let (_, off, len) = self.entry(mid)?;
                    return Ok(Some((off, len)));
                }
            }
        }
        Ok(None)
    }

    fn range(&self, prefix: &[u8]) -> (u32, u32) {
        match prefix.first() {
            None => (0, self.fanout[255]),
            Some(&b) => (
                if b == 0 {
                    0
                } else {
                    self.fanout[b as usize - 1]
                },
                self.fanout[b as usize],
            ),
        }
    }
}

/// Objects appended to pack files, refs as files (as in [`FsStore`](crate::FsStore)).
///
/// Layout: `packs/<n>.pack` holds records `id (32) | len u32 | bytes | crc32`;
/// a sealed pack has `packs/<n>.idx` (sorted ids, offsets and lengths, with a
/// 256-entry fanout). The open pack's index lives in memory and is rebuilt on
/// open by scanning it, stopping at the first torn or corrupt record, which is
/// cut off. New records reach disk with one `sync_data` when a ref moves, before
/// the ref file is renamed into place, so a ref never points past durable data.
/// One process writes at a time (a lock file is held while open).
/// Settings for [`PackStore`]; every one is off by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PackOptions {
    /// E171: open the open pack's checkpoint as a sorted on-disk index, read
    /// on lookup, instead of loading every entry into memory (and hashing the
    /// file) at open. Checkpoints are then fsynced, like a sealed pack's index.
    /// No format change: the same checkpoint file, read differently.
    pub lazy_checkpoint: bool,
    /// E172: refs are records in the pack, after the objects they reach, so
    /// one `sync_data` makes a commit durable (in place of the pack's sync,
    /// then a ref file written, synced and renamed). A format addition: a
    /// store written this way keeps its refs only in its packs, and code
    /// without this option does not see them.
    ///
    /// E676: the store's own mode wins. A store that logs its refs (it has
    /// a `REFLOG` marker, or a `refs.snap` from before E676) is opened with
    /// the log whatever this says. A store that keeps refs as files and is
    /// opened with this on moves to the log once: each ref file becomes a
    /// record in the pack, synced, then the marker is written and synced, so
    /// a crash part way leaves the files in charge and the next open starts
    /// again. The ref files are left as they were, unread from then on.
    pub ref_log: bool,
    /// E175: a Bloom filter beside each sealed index (`.flt`) and lazy
    /// checkpoint (`.cflt`), held in memory, so a lookup searches on disk
    /// only the packs that may hold the id. Filters are derived files: one
    /// that is missing or fails its hash is rebuilt from its index at open.
    pub filters: bool,
    /// E678: on a store that keeps its refs as files, refs moved with
    /// [`Store::set_refs_later`] (the step cache's, whose loss in a crash
    /// costs only work done again) are records in the pack after the
    /// objects they name, in place of a file each, made durable with the
    /// pack's next sync, as with the ref log (E677). Their records end with
    /// a byte that code before E678 does not parse, so it skips them and
    /// keeps every ref it knows as a file. The store's own mode wins: a
    /// store with a `LATERLOG` marker is opened with it. A name kept this
    /// way stays a record: a durable move of it is a record and a sync. With
    /// `ref_log` every ref is a record already, and this changes nothing.
    pub later_log: bool,
}

/// E175: a Bloom filter over one index's ids (10 bits an id, 7 probes: about
/// 1% false positives). Ids are BLAKE3 hashes, so their bytes are the hashes.
struct Filter {
    m: u64,
    bits: Vec<u64>,
}

const FLT_MAGIC: &[u8; 8] = b"ikamflt1";
const FLT_K: u64 = 7;

impl Filter {
    fn build<'a>(ids: impl ExactSizeIterator<Item = &'a Id>) -> Filter {
        let m = (ids.len() as u64 * 10).max(64);
        let mut f = Filter {
            m,
            bits: vec![0; m.div_ceil(64) as usize],
        };
        for id in ids {
            for b in f.probes(id) {
                f.bits[(b / 64) as usize] |= 1 << (b % 64);
            }
        }
        f
    }

    /// `build` over the ids of an index in the `.idx` layout (E384).
    fn build_from_idx(idx: &[u8]) -> Filter {
        let body = &idx[IDX_HEAD as usize..];
        let n = body.len() / IDX_ENTRY as usize;
        let m = (n as u64 * 10).max(64);
        let mut f = Filter {
            m,
            bits: vec![0; m.div_ceil(64) as usize],
        };
        for e in body.chunks_exact(IDX_ENTRY as usize) {
            let id = Id::from_bytes(e[..32].try_into().unwrap());
            for b in f.probes(&id) {
                f.bits[(b / 64) as usize] |= 1 << (b % 64);
            }
        }
        f
    }

    fn probes(&self, id: &Id) -> impl Iterator<Item = u64> + use<> {
        let b = id.as_bytes();
        let h1 = u64::from_le_bytes(b[8..16].try_into().unwrap());
        let h2 = u64::from_le_bytes(b[16..24].try_into().unwrap()) | 1;
        let m = self.m;
        (0..FLT_K).map(move |i| h1.wrapping_add(i.wrapping_mul(h2)) % m)
    }

    fn may_have(&self, id: &Id) -> bool {
        self.probes(id)
            .all(|b| self.bits[(b / 64) as usize] & (1 << (b % 64)) != 0)
    }

    /// magic, the index's entry count, m, the words, then BLAKE3 of all that.
    /// Not synced: a lost or torn filter is rebuilt.
    fn write(&self, path: &Path, count: u32) -> Result<(), Error> {
        let mut out = Vec::with_capacity(20 + self.bits.len() * 8 + 32);
        out.extend_from_slice(FLT_MAGIC);
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&self.m.to_le_bytes());
        for w in &self.bits {
            out.extend_from_slice(&w.to_le_bytes());
        }
        let h = blake3::hash(&out);
        out.extend_from_slice(h.as_bytes());
        let tmp = path.with_extension("flt-tmp");
        fs::write(&tmp, &out)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    fn load(path: &Path, count: u32) -> Option<Filter> {
        let b = fs::read(path).ok()?;
        if b.len() < 20 + 32 || &b[..8] != FLT_MAGIC {
            return None;
        }
        let (body, h) = b.split_at(b.len() - 32);
        if blake3::hash(body).as_bytes() != h
            || u32::from_le_bytes(body[8..12].try_into().unwrap()) != count
        {
            return None;
        }
        let m = u64::from_le_bytes(body[12..20].try_into().unwrap());
        let words = &body[20..];
        if m == 0 || words.len() as u64 != m.div_ceil(64) * 8 {
            return None;
        }
        let bits = words
            .chunks_exact(8)
            .map(|w| u64::from_le_bytes(w.try_into().unwrap()))
            .collect();
        Some(Filter { m, bits })
    }

    /// The filter at `path` if it matches the index, or one built from it.
    fn load_or_build(path: &Path, idx: &File, count: u32) -> Result<Filter, Error> {
        if let Some(f) = Filter::load(path, count) {
            return Ok(f);
        }
        let mut body = vec![0u8; count as usize * IDX_ENTRY as usize];
        idx.read_exact_at(&mut body, IDX_HEAD)?;
        let ids: Vec<Id> = body
            .chunks_exact(IDX_ENTRY as usize)
            .map(|e| Id::from_bytes(e[..32].try_into().unwrap()))
            .collect();
        let f = Filter::build(ids.iter());
        f.write(path, count)?;
        Ok(f)
    }
}

/// E172: the id field of a ref record. No object has it (ids are BLAKE3).
fn ref_marker() -> Id {
    Id::from_bytes([0xff; 32])
}

/// E172: a ref record's body: name length (u16), name, new id.
fn ref_body(name: &str, new: &Id) -> Vec<u8> {
    let mut b = Vec::with_capacity(2 + name.len() + 32);
    b.extend_from_slice(&(name.len() as u16).to_le_bytes());
    b.extend_from_slice(name.as_bytes());
    b.extend_from_slice(new.as_bytes());
    b
}

fn parse_ref_body(b: &[u8]) -> Option<(String, Id)> {
    let n = u16::from_le_bytes(b.get(..2)?.try_into().ok()?) as usize;
    let name = std::str::from_utf8(b.get(2..2 + n)?).ok()?.to_string();
    let id: [u8; 32] = b.get(2 + n..2 + n + 32)?.try_into().ok()?;
    (b.len() == 2 + n + 32).then(|| (name, Id::from_bytes(id)))
}

const SNAP_MAGIC: &[u8; 8] = b"ikamref1";

/// E676: the file that marks a pack store as logging its refs (E172).
const REFLOG: &str = "REFLOG";

/// E678: the file that marks a pack store with ref files as logging its
/// later refs, and holds where their records start (pack, offset).
const LATERLOG: &str = "LATERLOG";
/// E678: every later ref as of a point in the packs, as `refs.snap` is for
/// the ref log; open replays the later records after it.
const LATER_SNAP: &str = "later.snap";
const LATER_MAGIC: &[u8; 8] = b"ikamlat1";
/// E678: the last byte of a later ref record's body. Its body is a ref
/// record's and one byte more, so code that parses only ref records
/// (E172) skips it, and a ref record never parses as one.
const LATER_KIND: u8 = b'L';

/// E678: a later ref record's body.
fn later_body(name: &str, new: &Id) -> Vec<u8> {
    let mut b = ref_body(name, new);
    b.push(LATER_KIND);
    b
}

fn parse_later_body(b: &[u8]) -> Option<(String, Id)> {
    let (&last, body) = b.split_last()?;
    if last != LATER_KIND {
        return None;
    }
    parse_ref_body(body)
}

/// E678: mark a store with ref files as logging its later refs from
/// (pack, offset) on: written, synced and renamed into place, then the
/// folder synced, before any later record is written.
fn write_later_marker(root: &Path, pack: u32, off: u64) -> Result<(), Error> {
    let mut out = LATER_MAGIC.to_vec();
    out.extend_from_slice(&pack.to_le_bytes());
    out.extend_from_slice(&off.to_le_bytes());
    let h = blake3::hash(&out);
    out.extend_from_slice(h.as_bytes());
    let tmp = root.join("LATERLOG.tmp");
    let mut f = File::create(&tmp)?;
    f.write_all(&out)?;
    f.sync_all()?;
    fs::rename(&tmp, root.join(LATERLOG))?;
    sync_dir(root)
}

/// Where a store's later records start; a marker that does not read back
/// means from the first pack.
fn read_later_marker(root: &Path) -> (u32, u64) {
    let read = || -> Option<(u32, u64)> {
        let b = fs::read(root.join(LATERLOG)).ok()?;
        if b.len() != 8 + 4 + 8 + 32 || &b[..8] != LATER_MAGIC {
            return None;
        }
        let (body, hash) = b.split_at(20);
        if blake3::hash(body).as_bytes() != hash {
            return None;
        }
        let pack = u32::from_le_bytes(body[8..12].try_into().ok()?);
        let off = u64::from_le_bytes(body[12..20].try_into().ok()?);
        Some((pack, off))
    };
    read().unwrap_or((0, 0))
}

/// E172: every ref as of a point in the packs (pack number, offset); open
/// loads it and replays the ref records after that point. Losing it only
/// means a longer replay: the records stay in the packs.
fn write_snap(
    path: &Path,
    pack: u32,
    covers: u64,
    refs: &BTreeMap<String, Id>,
) -> Result<(), Error> {
    let mut out = SNAP_MAGIC.to_vec();
    out.extend_from_slice(&pack.to_le_bytes());
    out.extend_from_slice(&covers.to_le_bytes());
    out.extend_from_slice(&(refs.len() as u32).to_le_bytes());
    for (name, id) in refs {
        out.extend_from_slice(&ref_body(name, id));
    }
    let h = blake3::hash(&out);
    out.extend_from_slice(h.as_bytes());
    let tmp = path.with_extension("snap.tmp");
    fs::write(&tmp, &out)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn read_snap(path: &Path) -> Option<(u32, u64, BTreeMap<String, Id>)> {
    let b = fs::read(path).ok()?;
    if b.len() < 8 + 4 + 8 + 4 + 32 || &b[..8] != SNAP_MAGIC {
        return None;
    }
    let (body, hash) = b.split_at(b.len() - 32);
    if blake3::hash(body).as_bytes() != hash {
        return None;
    }
    let pack = u32::from_le_bytes(body[8..12].try_into().ok()?);
    let covers = u64::from_le_bytes(body[12..20].try_into().ok()?);
    let count = u32::from_le_bytes(body[20..24].try_into().ok()?);
    let mut refs = BTreeMap::new();
    let mut at = 24;
    for _ in 0..count {
        let n = u16::from_le_bytes(body.get(at..at + 2)?.try_into().ok()?) as usize;
        let (name, id) = parse_ref_body(body.get(at..at + 2 + n + 32)?)?;
        refs.insert(name, id);
        at += 2 + n + 32;
    }
    (at == body.len()).then_some((pack, covers, refs))
}

fn sync_dir(dir: &Path) -> Result<(), Error> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// E684: how many refs moved with [`Store::set_refs_later`] a pack store
/// with ref files keeps waiting in memory, by default, before it writes
/// them as files without waiting for a sync ([`PackStore::set_waiting_refs`]
/// sets another number).
pub const WAITING_REFS: usize = 4096;

pub struct PackStore {
    root: PathBuf,
    opts: PackOptions,
    /// E171: the open pack's checkpoint, searched on disk; `active_index`
    /// then holds only the records after it.
    base: Option<Box<Sealed>>, // boxed: a fanout is 1 KiB
    /// E172: refs, when they live in the packs.
    log_refs: BTreeMap<String, Id>,
    /// E684: with ref files and no later log, refs moved with
    /// [`Store::set_refs_later`] (the step cache's), waiting in memory to
    /// be written as files at the next sync or close.
    waiting: BTreeMap<String, Id>,
    /// E684: how many may wait ([`WAITING_REFS`] unless set).
    waiting_limit: usize,
    sealed: Vec<Sealed>, // oldest first; lookups go newest first
    active: File,
    active_no: u32,
    active_index: HashMap<Id, (u64, u32)>,
    /// E190: the open pack's ids in order, built on the first prefix lookup
    /// (`ids_with_prefix`, which the ledger runs once per short derivation
    /// record), so that lookup is a binary search, not a scan of every
    /// record in the open pack. Point lookups and open are unchanged.
    prefix_ix: std::sync::Mutex<PrefixIx>,
    buf: Vec<u8>,
    flushed: u64,
    ckpt_at: u64, // where the open pack's last checkpoint ends
    _lock: File,
}

/// E190: ids of the open pack, sorted, plus those written since the sort.
#[derive(Default)]
struct PrefixIx {
    sorted: Option<Vec<Id>>,
    recent: Vec<Id>,
}

impl PrefixIx {
    /// How many writes may wait unsorted before they are merged in.
    const RECENT: usize = 4096;

    fn note(&mut self, id: Id) {
        if let Some(sorted) = &mut self.sorted {
            self.recent.push(id);
            if self.recent.len() >= Self::RECENT {
                sorted.append(&mut self.recent);
                sorted.sort_unstable();
                sorted.dedup();
            }
        }
    }

    fn clear(&mut self) {
        *self = PrefixIx::default();
    }
}

fn crc(id: &Id, len: u32, bytes: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(id.as_bytes());
    h.update(&len.to_le_bytes());
    h.update(bytes);
    h.finalize()
}

impl PackStore {
    pub fn open(root: impl Into<PathBuf>) -> Result<PackStore, Error> {
        PackStore::open_with(root, PackOptions::default())
    }

    pub fn open_with(root: impl Into<PathBuf>, opts: PackOptions) -> Result<PackStore, Error> {
        let root = root.into();
        fs::create_dir_all(root.join("packs"))?;
        fs::create_dir_all(root.join("refs"))?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join("LOCK"))?;
        lock.try_lock()
            .map_err(|_| Error::RefConflict("LOCK".into()))?;
        // E676: a store that logs its refs is opened with the log.
        let logged = root.join(REFLOG).exists() || root.join("refs.snap").exists();
        let mut opts = opts;
        opts.ref_log |= logged;
        // E678: so is a store that logs its later refs.
        let later_marked = root.join(LATERLOG).exists();
        opts.later_log |= later_marked;
        let mut nos: Vec<u32> = fs::read_dir(root.join("packs"))?
            .filter_map(|e| {
                e.ok()?
                    .file_name()
                    .to_str()?
                    .strip_suffix(".pack")?
                    .parse()
                    .ok()
            })
            .collect();
        nos.sort();
        let mut sealed = Vec::new();
        let last = nos.last().copied();
        for &n in &nos {
            let idx_path = root.join(format!("packs/{n:08}.idx"));
            if !idx_path.exists() && Some(n) != last {
                // Sealing was cut short: rebuild the index from the pack.
                let (index, _) = scan(&root.join(format!("packs/{n:08}.pack")), 0, HashMap::new())?;
                write_idx(&idx_path, &index)?;
            }
            if idx_path.exists() {
                let mut s = open_sealed(&root, n)?;
                if opts.filters {
                    let f = root.join(format!("packs/{n:08}.flt"));
                    s.filter = Some(Box::new(Filter::load_or_build(&f, &s.idx, s.fanout[255])?));
                }
                sealed.push(s);
            }
        }
        let active_no = match last {
            Some(n) if !root.join(format!("packs/{n:08}.idx")).exists() => n,
            Some(n) => n + 1,
            None => 0,
        };
        let path = root.join(format!("packs/{active_no:08}.pack"));
        let ckpt = root.join(format!("packs/{active_no:08}.ckpt"));
        let mut base_ckpt = None;
        // E179: where the saved checkpoint ends; what follows was scanned.
        let mut ckpt_end = 0;
        let (active_index, good) = if path.exists() {
            let len = fs::metadata(&path)?.len();
            let lazy = if opts.lazy_checkpoint {
                open_ckpt_lazy(&ckpt, len)
            } else {
                None
            };
            match lazy {
                Some((idx, fanout, covers)) => {
                    base_ckpt = Some((idx, fanout));
                    ckpt_end = covers;
                    scan(&path, covers, HashMap::new())?
                }
                None => {
                    let (index, start) = read_ckpt(&ckpt, len).unwrap_or_default();
                    ckpt_end = start;
                    scan(&path, start, index)?
                }
            }
        } else {
            (HashMap::new(), 0)
        };
        let active = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?;
        let mut log_refs = BTreeMap::new();
        // E676: a store moving from ref files has no ref records but those a
        // cut-short move left, which its files outrank: no scan of its packs.
        let moving = opts.ref_log && !logged && !file_refs(&root)?.is_empty();
        if opts.ref_log && !moving {
            let snap = read_snap(&root.join("refs.snap"));
            let (from_pack, from_off) = match snap {
                Some((p, c, r)) => {
                    log_refs = r;
                    (p, c)
                }
                None => (0, 0),
            };
            // Replay ref records after the snapshot, in pack order: later
            // ref records too (E678), which are ref records here.
            for &n in nos.iter().filter(|&&n| n >= from_pack) {
                let start = if n == from_pack { from_off } else { 0 };
                let p = root.join(format!("packs/{n:08}.pack"));
                scan_with(&p, start, HashMap::new(), Some(&mut log_refs), false)?;
            }
        }
        // E678: with ref files, the later refs; a store moving to the ref
        // log takes them along. Only later records count: a ref record in
        // a store with ref files is what a cut-short move (E676) left.
        if later_marked && (moving || !opts.ref_log) {
            let (mp, mo) = read_later_marker(&root);
            let snap = read_snap(&root.join(LATER_SNAP)).filter(|(p, c, _)| (*p, *c) >= (mp, mo));
            let (from_pack, from_off) = match snap {
                Some((p, c, r)) => {
                    log_refs = r;
                    (p, c)
                }
                None => (mp, mo),
            };
            for &n in nos.iter().filter(|&&n| n >= from_pack) {
                let start = if n == from_pack { from_off } else { 0 };
                let p = root.join(format!("packs/{n:08}.pack"));
                scan_with(&p, start, HashMap::new(), Some(&mut log_refs), true)?;
            }
        }
        let base = match base_ckpt {
            Some((idx, fanout)) => {
                let filter = if opts.filters {
                    let f = root.join(format!("packs/{active_no:08}.cflt"));
                    Some(Box::new(Filter::load_or_build(&f, &idx, fanout[255])?))
                } else {
                    None
                };
                Some(Box::new(Sealed {
                    pack: active.try_clone()?,
                    idx,
                    fanout,
                    filter,
                }))
            }
            None => None,
        };
        if active.metadata()?.len() != good {
            active.set_len(good)?; // cut a torn tail
            active.sync_all()?;
        }
        let mut store = PackStore {
            root,
            opts,
            base,
            log_refs,
            waiting: BTreeMap::new(),
            waiting_limit: WAITING_REFS,
            sealed,
            active,
            active_no,
            active_index,
            prefix_ix: Default::default(),
            buf: Vec::new(),
            flushed: good,
            // E179: not `good`: a tail scanned after a crash is not saved,
            // so the next checkpoint (or a drop) must still save it.
            ckpt_at: ckpt_end.min(good),
            _lock: lock,
        };
        if store.opts.ref_log && !logged {
            store.adopt_ref_files()?;
        }
        if store.later_log() && !later_marked {
            write_later_marker(&store.root, store.active_no, store.flushed)?;
        }
        // E179: a store killed before each 64 MiB checkpoint would otherwise
        // rescan an ever longer tail on every open. Save it now.
        if store.flushed - store.ckpt_at >= PACK_CKPT_BYTES {
            store.active.sync_data()?; // a checkpoint names only durable records
            store.checkpoint()?;
        }
        Ok(store)
    }

    /// Whether this store keeps its refs as records in its packs (E172):
    /// asked for, or the store's own mode (E676).
    pub fn ref_log(&self) -> bool {
        self.opts.ref_log
    }

    /// Whether this store keeps its refs as files and its later refs
    /// ([`Store::set_refs_later`]) as records in its packs (E678): asked
    /// for, or the store's own mode.
    pub fn later_log(&self) -> bool {
        !self.opts.ref_log && self.opts.later_log
    }

    /// The bytes of a later ref record (E678), appended after what is
    /// buffered.
    fn append_later_record(&mut self, name: &str, new: &Id) {
        let body = later_body(name, new);
        let marker = ref_marker();
        let len = body.len() as u32;
        self.buf.extend_from_slice(marker.as_bytes());
        self.buf.extend_from_slice(&len.to_le_bytes());
        self.buf.extend_from_slice(&body);
        self.buf
            .extend_from_slice(&crc(&marker, len, &body).to_le_bytes());
    }

    /// Every logged ref as of `(pack, covers)`: `refs.snap` with the ref
    /// log, `later.snap` with the later log (E678), nothing otherwise.
    fn write_ref_snap(&self, pack: u32, covers: u64) -> Result<(), Error> {
        let name = if self.opts.ref_log {
            "refs.snap"
        } else if self.opts.later_log {
            LATER_SNAP
        } else {
            return Ok(());
        };
        write_snap(&self.root.join(name), pack, covers, &self.log_refs)
    }

    /// E676: move a store's refs from files to the log, or mark a new store
    /// as logging its refs. Every ref file becomes a record in the pack (a
    /// file's value wins over a record a cut-short move left), the pack is
    /// synced, and only then is the marker written and synced: until it is
    /// there the files are in charge, and the next open does this again.
    ///
    /// E678: a store that logged its later refs holds them in `log_refs`
    /// here; each outranks a file of its name, and every ref, later ones
    /// too, is logged again as a ref record.
    fn adopt_ref_files(&mut self) -> Result<(), Error> {
        let files = file_refs(&self.root)?;
        for (name, id) in &files {
            check_ref_name(name)?;
            self.log_refs.entry(name.clone()).or_insert(*id);
        }
        let all: Vec<(String, Id)> = self.log_refs.iter().map(|(n, id)| (n.clone(), *id)).collect();
        for (name, id) in &all {
            self.append_ref_record(name, id);
        }
        self.flush()?;
        self.active.sync_data()?;
        let path = self.root.join(REFLOG);
        let mut f = File::create(&path)?;
        f.write_all(b"refs are records in the packs (E172, E676)\n")?;
        f.sync_all()?;
        sync_dir(&self.root)?;
        // A hint, as at a checkpoint: the next open replays from here.
        write_snap(
            &self.root.join("refs.snap"),
            self.active_no,
            self.flushed,
            &self.log_refs,
        )
    }

    /// The bytes of a ref record (E172), appended after what is buffered.
    fn append_ref_record(&mut self, name: &str, new: &Id) {
        let body = ref_body(name, new);
        let marker = ref_marker();
        let len = body.len() as u32;
        self.buf.extend_from_slice(marker.as_bytes());
        self.buf.extend_from_slice(&len.to_le_bytes());
        self.buf.extend_from_slice(&body);
        self.buf
            .extend_from_slice(&crc(&marker, len, &body).to_le_bytes());
    }

    fn append(&mut self, id: Id, bytes: Option<&[u8]>) -> Result<(), Error> {
        let len = bytes.map_or(TOMBSTONE, |b| b.len() as u32);
        let body = bytes.unwrap_or(&[]);
        let off = self.flushed + self.buf.len() as u64;
        self.buf.extend_from_slice(id.as_bytes());
        self.buf.extend_from_slice(&len.to_le_bytes());
        self.buf.extend_from_slice(body);
        self.buf
            .extend_from_slice(&crc(&id, len, body).to_le_bytes());
        if self.active_index.insert(id, (off, len)).is_none() {
            self.prefix_ix.get_mut().unwrap().note(id);
        }
        if self.buf.len() >= 1 << 20 {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Error> {
        if !self.buf.is_empty() {
            self.active.write_all_at(&self.buf, self.flushed)?;
            self.flushed += self.buf.len() as u64;
            self.buf.clear();
        }
        Ok(())
    }

    /// Make everything appended so far durable, and seal the pack if it is full.
    /// Refs waiting to be written as files (E684) are written with it.
    pub fn sync(&mut self) -> Result<(), Error> {
        if !self.waiting.is_empty() {
            return self.write_ref_files(Vec::new());
        }
        self.flush()?;
        self.active.sync_data()?;
        self.maintain()
    }

    /// E684: how many refs moved with [`Store::set_refs_later`] may wait in
    /// memory on a store with ref files before they are written without a
    /// sync ([`WAITING_REFS`] by default). 0 writes them at once, durable
    /// as they move, in one round of syncs a call.
    pub fn set_waiting_refs(&mut self, limit: usize) {
        self.waiting_limit = limit;
    }

    /// E684: write `refs` and every waiting ref as files, after the
    /// objects they reach: what is buffered is written out, each ref's file
    /// is written beside its name, one round of syncs makes the pack and
    /// every file durable (`sync_files`: one `syncfs` on Linux), and then
    /// each is renamed into place, so a ref is never on disk ahead of what
    /// it names. A waiting ref that is not moved stays waiting.
    fn write_ref_files(&mut self, refs: Vec<(String, Id)>) -> Result<(), Error> {
        let (overridden, mut all): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.waiting)
                .into_iter()
                .partition(|(n, _)| refs.iter().any(|(m, _)| m == n));
        let waited = all.len();
        all.extend(refs);
        let mut written: Vec<(File, PathBuf, PathBuf)> = Vec::with_capacity(all.len());
        let mut moved = 0;
        let result = (|| {
            self.flush()?;
            for (name, new) in &all {
                let path = self.root.join("refs").join(name);
                fs::create_dir_all(path.parent().unwrap())?;
                let tmp = path.with_file_name(format!(
                    "{}.lock",
                    path.file_name().unwrap().to_string_lossy()
                ));
                let mut f = File::create(&tmp)?;
                f.write_all(format!("{new}\n").as_bytes())?;
                written.push((f, tmp, path));
            }
            let mut files: Vec<&File> = vec![&self.active];
            files.extend(written.iter().map(|(f, _, _)| f));
            crate::store::sync_files(&self.root, &files)?;
            for (_, tmp, path) in &written {
                fs::rename(tmp, path)?;
                moved += 1;
            }
            Ok::<(), Error>(())
        })();
        if result.is_err() {
            for (_, tmp, _) in &written[moved.min(written.len())..] {
                let _ = fs::remove_file(tmp);
            }
            // What did not move keeps waiting, as before the call.
            let unmoved = |n: &str| all.iter().position(|(m, _)| m == n).is_none_or(|i| i >= moved);
            let back: Vec<_> = overridden.into_iter().filter(|(n, _)| unmoved(n)).collect();
            self.waiting.extend(all.into_iter().take(waited).skip(moved).chain(back));
            return result;
        }
        self.maintain()
    }

    /// Seal a full pack, or checkpoint a grown one.
    fn maintain(&mut self) -> Result<(), Error> {
        if self.flushed >= PACK_SEAL_BYTES {
            self.seal()?;
        } else if self.flushed - self.ckpt_at >= PACK_CKPT_BYTES {
            self.checkpoint()?;
        }
        Ok(())
    }

    /// Save the open pack's index, so the next open scans only what follows.
    fn checkpoint(&mut self) -> Result<(), Error> {
        let path = self.root.join(format!("packs/{:08}.ckpt", self.active_no));
        let bytes = self.active_idx_bytes()?;
        write_ckpt_bytes(&path, &bytes, self.flushed, self.opts.lazy_checkpoint)?;
        self.ckpt_at = self.flushed;
        self.write_ref_snap(self.active_no, self.flushed)?;
        if self.opts.lazy_checkpoint
            && let Some((idx, fanout, _)) = open_ckpt_lazy(&path, self.flushed)
        {
            let filter = if self.opts.filters {
                let f = Filter::build_from_idx(&bytes);
                f.write(&path.with_extension("cflt"), fanout[255])?;
                Some(Box::new(f))
            } else {
                None
            };
            self.base = Some(Box::new(Sealed {
                pack: self.active.try_clone()?,
                idx,
                fanout,
                filter,
            }));
            self.active_index.clear();
            self.prefix_ix.get_mut().unwrap().clear();
        }
        Ok(())
    }

    /// The open pack's whole index: the lazily read checkpoint (E171), if
    /// any, under the records that followed it.
    #[cfg(test)]
    fn full_active_index(&self) -> Result<PackIndex, Error> {
        let Some(b) = &self.base else {
            return Ok(self.active_index.clone());
        };
        let n = b.fanout[255] as usize;
        let mut body = vec![0u8; n * IDX_ENTRY as usize];
        b.idx.read_exact_at(&mut body, IDX_HEAD)?;
        let mut full = HashMap::with_capacity(n + self.active_index.len());
        for e in body.chunks_exact(IDX_ENTRY as usize) {
            let id = Id::from_bytes(e[..32].try_into().unwrap());
            let off = u64::from_le_bytes(e[32..40].try_into().unwrap());
            let len = u32::from_le_bytes(e[40..44].try_into().unwrap());
            full.insert(id, (off, len));
        }
        full.extend(self.active_index.iter().map(|(k, v)| (*k, *v)));
        Ok(full)
    }

    /// The open pack's whole index in the `.idx` layout, the bytes
    /// `idx_bytes(&self.full_active_index()?)` gives (E384): the lazily read
    /// checkpoint, already sorted, is read in blocks and merged with the
    /// sorted records that followed it (a later record of an id wins), so no
    /// second index of the pack is built in memory to write one.
    fn active_idx_bytes(&self) -> Result<Vec<u8>, Error> {
        let mut tail: Vec<(Id, (u64, u32))> =
            self.active_index.iter().map(|(k, v)| (*k, *v)).collect();
        tail.sort_unstable_by_key(|(id, _)| *id);
        let n = self.base.as_ref().map_or(0, |b| b.fanout[255] as u64);
        // The header is filled in once the entries are counted.
        let mut entries: Vec<u8> = Vec::with_capacity(
            IDX_HEAD as usize + ((n as usize) + tail.len()) * IDX_ENTRY as usize,
        );
        entries.resize(IDX_HEAD as usize, 0);
        let mut fanout = [0u32; 256];
        let mut push = |out: &mut Vec<u8>, id: &Id, off: u64, len: u32| {
            fanout[id.as_bytes()[0] as usize] += 1;
            out.extend_from_slice(id.as_bytes());
            out.extend_from_slice(&off.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
        };
        let mut t = tail.iter().peekable();
        if let Some(b) = &self.base {
            let per = (1u64 << 20) / IDX_ENTRY;
            let mut block = Vec::new();
            let mut i = 0;
            while i < n {
                let k = per.min(n - i);
                block.resize((k * IDX_ENTRY) as usize, 0);
                b.idx.read_exact_at(&mut block, IDX_HEAD + i * IDX_ENTRY)?;
                for e in block.chunks_exact(IDX_ENTRY as usize) {
                    let id = Id::from_bytes(e[..32].try_into().unwrap());
                    while let Some((tid, (off, len))) = t.next_if(|(tid, _)| *tid < id) {
                        push(&mut entries, tid, *off, *len);
                    }
                    if let Some((tid, (off, len))) = t.next_if(|(tid, _)| *tid == id) {
                        push(&mut entries, tid, *off, *len);
                    } else {
                        let off = u64::from_le_bytes(e[32..40].try_into().unwrap());
                        let len = u32::from_le_bytes(e[40..44].try_into().unwrap());
                        push(&mut entries, &id, off, len);
                    }
                }
                i += k;
            }
        }
        for (tid, (off, len)) in t {
            push(&mut entries, tid, *off, *len);
        }
        for i in 1..256 {
            fanout[i] += fanout[i - 1];
        }
        entries[..8].copy_from_slice(IDX_MAGIC);
        entries[8..16].copy_from_slice(&(fanout[255] as u64).to_le_bytes());
        for (i, f) in fanout.iter().enumerate() {
            entries[16 + 4 * i..20 + 4 * i].copy_from_slice(&f.to_le_bytes());
        }
        Ok(entries)
    }

    fn seal(&mut self) -> Result<(), Error> {
        let n = self.active_no;
        let idx = self.active_idx_bytes()?;
        // Every logged ref so far, as of the start of the next pack.
        self.write_ref_snap(n + 1, 0)?;
        write_idx_bytes(&self.root.join(format!("packs/{n:08}.idx")), &idx)?;
        self.base = None;
        let _ = fs::remove_file(self.root.join(format!("packs/{n:08}.ckpt")));
        let _ = fs::remove_file(self.root.join(format!("packs/{n:08}.cflt")));
        let mut sealed = open_sealed(&self.root, n)?;
        if self.opts.filters {
            let f = Filter::build_from_idx(&idx);
            f.write(
                &self.root.join(format!("packs/{n:08}.flt")),
                sealed.fanout[255],
            )?;
            sealed.filter = Some(Box::new(f));
        }
        self.sealed.push(sealed);
        self.active_no += 1;
        let path = self.root.join(format!("packs/{:08}.pack", self.active_no));
        self.active = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        // E172: the new pack's name must be durable before records in it are.
        sync_dir(&self.root.join("packs"))?;
        self.active_index.clear();
        self.prefix_ix.get_mut().unwrap().clear();
        self.flushed = 0;
        self.ckpt_at = 0;
        Ok(())
    }

    /// Where `id` lives: `(sealed pack or None for the open one, offset, len)`.
    fn locate(&self, id: &Id) -> Result<Option<(Option<usize>, u64, u32)>, Error> {
        if let Some(&(off, len)) = self.active_index.get(id) {
            return Ok(Some((None, off, len)));
        }
        if let Some(b) = &self.base
            && let Some((off, len)) = b.find(id)?
        {
            return Ok(Some((None, off, len)));
        }
        for (i, s) in self.sealed.iter().enumerate().rev() {
            if let Some((off, len)) = s.find(id)? {
                return Ok(Some((Some(i), off, len)));
            }
        }
        Ok(None)
    }

    pub fn packs(&self) -> usize {
        self.sealed.len() + 1
    }

    /// E176: the pack cleaner. Seals the open pack, copies every object whose
    /// newest record is in a sealed pack into new packs (dropping deleted and
    /// replaced records and tombstones), then removes the old packs, oldest
    /// first. A kill at any point leaves a store that reads the same: until
    /// an old pack is removed the copies only duplicate its newest records,
    /// and removing oldest first never uncovers a record a newer tombstone
    /// hid. With `ref_log` the refs are logged again after the copies.
    pub fn compact(&mut self) -> Result<Compacted, Error> {
        self.flush()?;
        if self.flushed > 0 {
            self.active.sync_data()?;
            self.seal()?;
        }
        let old = self.sealed.len();
        let old_nos: Vec<u32> = (0..self.active_no)
            .filter(|n| self.root.join(format!("packs/{n:08}.pack")).exists())
            .collect();
        let mut out = Compacted {
            packs_before: old,
            bytes_before: self.pack_bytes()?,
            ..Compacted::default()
        };
        const CHUNK: u32 = 1 << 16;
        let mut body = Vec::new();
        for i in 0..old {
            let count = self.sealed[i].fanout[255];
            let mut at = 0;
            while at < count {
                let n = CHUNK.min(count - at);
                body.resize(n as usize * IDX_ENTRY as usize, 0);
                self.sealed[i]
                    .idx
                    .read_exact_at(&mut body, IDX_HEAD + at as u64 * IDX_ENTRY)?;
                for e in body.chunks_exact(IDX_ENTRY as usize) {
                    let id = Id::from_bytes(e[..32].try_into().unwrap());
                    let off = u64::from_le_bytes(e[32..40].try_into().unwrap());
                    let len = u32::from_le_bytes(e[40..44].try_into().unwrap());
                    let newest =
                        matches!(self.locate(&id)?, Some((Some(j), o, _)) if j == i && o == off);
                    if len == TOMBSTONE || !newest {
                        out.dropped += 1;
                        continue;
                    }
                    let bytes = self.read(&id)?; // CRC-checked
                    self.append(id, Some(&bytes))?;
                    out.kept += 1;
                    if self.flushed >= PACK_SEAL_BYTES {
                        self.sync()?; // seals
                    }
                }
                at += n;
            }
        }
        // E678: later refs are logged again too, as later records.
        let logged: Vec<(String, Id)> = if self.opts.ref_log || self.opts.later_log {
            self.log_refs.iter().map(|(n, id)| (n.clone(), *id)).collect()
        } else {
            Vec::new()
        };
        for (name, new) in &logged {
            if self.opts.ref_log {
                self.append_ref_record(name, new);
            } else {
                self.append_later_record(name, new);
            }
        }
        self.flush()?;
        if self.flushed > 0 {
            self.active.sync_data()?;
            self.seal()?;
        }
        self.write_ref_snap(self.active_no, 0)?;
        let packs = self.root.join("packs");
        sync_dir(&packs)?;
        for n in old_nos {
            // The pack first: an index or filter without its pack is ignored.
            fs::remove_file(packs.join(format!("{n:08}.pack")))?;
            for ext in ["idx", "flt", "ckpt", "cflt"] {
                let _ = fs::remove_file(packs.join(format!("{n:08}.{ext}")));
            }
        }
        sync_dir(&packs)?;
        self.sealed.drain(..old);
        out.packs_after = self.sealed.len();
        out.bytes_after = self.pack_bytes()?;
        Ok(out)
    }

    /// Bytes in the packs folder.
    pub fn pack_bytes(&self) -> Result<u64, Error> {
        let mut n = 0;
        for e in fs::read_dir(self.root.join("packs"))? {
            n += e?.metadata()?.len();
        }
        Ok(n)
    }

    /// E177: move a ref in memory and append its record, without making
    /// it durable. Needs the ref log. The caller must not report the ref
    /// as moved until a later [`PackStore::sync`] or group flush covers it.
    pub fn stage_ref(&mut self, name: &str, expected: Option<Id>, new: Id) -> Result<(), Error> {
        if !self.opts.ref_log {
            return Err(Error::Io(io::Error::other("stage_ref needs the ref log")));
        }
        check_ref_name(name)?;
        if self.get_ref(name)? != expected {
            return Err(Error::RefConflict(name.into()));
        }
        let body = ref_body(name, &new);
        let marker = ref_marker();
        let len = body.len() as u32;
        self.buf.extend_from_slice(marker.as_bytes());
        self.buf.extend_from_slice(&len.to_le_bytes());
        self.buf.extend_from_slice(&body);
        self.buf
            .extend_from_slice(&crc(&marker, len, &body).to_le_bytes());
        self.log_refs.insert(name.to_string(), new);
        Ok(())
    }

    /// E177: write out what is buffered and hand back a handle to the open
    /// pack, so the flush to disk can run without holding the store.
    fn flush_for_group(&mut self) -> Result<File, Error> {
        self.flush()?;
        Ok(self.active.try_clone()?)
    }

    /// E177: after a group flush, seal or checkpoint if due. Records may have
    /// been appended while the flush ran, so a due seal syncs again first:
    /// an index or snapshot must never name records that are not durable.
    fn maintain_after_group(&mut self) -> Result<(), Error> {
        if self.flushed + self.buf.len() as u64 >= PACK_SEAL_BYTES
            || self.flushed - self.ckpt_at >= PACK_CKPT_BYTES
        {
            self.sync()?;
        }
        Ok(())
    }
}

/// E177: many writers sharing one pack store, with one flush to disk
/// covering every commit that is waiting (group commit). Each commit's
/// objects and ref record are appended under the lock; the first waiter
/// to find no flush running becomes the flusher, flushes outside the lock,
/// and wakes everyone its flush covered. A commit returns only once a flush
/// that started after its records were appended has finished.
pub struct GroupCommit {
    state: std::sync::Mutex<GroupState>,
    done: std::sync::Condvar,
}

struct GroupState {
    store: PackStore,
    staged: u64,
    durable: u64,
    flushing: bool,
    failed: bool,
    flushes: u64,
}

impl GroupCommit {
    /// Needs a store opened with the ref log on.
    pub fn new(store: PackStore) -> Result<GroupCommit, Error> {
        if !store.opts.ref_log {
            return Err(Error::Io(io::Error::other(
                "group commit needs the ref log",
            )));
        }
        Ok(GroupCommit {
            state: std::sync::Mutex::new(GroupState {
                store,
                staged: 0,
                durable: 0,
                flushing: false,
                failed: false,
                flushes: 0,
            }),
            done: std::sync::Condvar::new(),
        })
    }

    /// Write `objects`, then move `name` from `expected` to `new`, and
    /// return once both are durable.
    pub fn commit(
        &self,
        objects: &[(Id, Vec<u8>)],
        name: &str,
        expected: Option<Id>,
        new: Id,
    ) -> Result<(), Error> {
        let failed = || Error::Io(io::Error::other("an earlier group flush failed"));
        let mut st = self.state.lock().unwrap();
        if st.failed {
            return Err(failed());
        }
        for (id, bytes) in objects {
            st.store.write(*id, bytes)?;
        }
        st.store.stage_ref(name, expected, new)?;
        st.staged += 1;
        let mine = st.staged;
        loop {
            if st.failed {
                return Err(failed());
            }
            if st.durable >= mine {
                return Ok(());
            }
            if st.flushing {
                st = self.done.wait(st).unwrap();
                continue;
            }
            // Become the flusher for everything staged so far.
            st.flushing = true;
            let target = st.staged;
            let file = match st.store.flush_for_group() {
                Ok(f) => f,
                Err(e) => {
                    st.failed = true;
                    st.flushing = false;
                    self.done.notify_all();
                    return Err(e);
                }
            };
            drop(st);
            let r = file.sync_data();
            st = self.state.lock().unwrap();
            st.flushing = false;
            let r = r
                .map_err(Error::from)
                .and_then(|_| st.store.maintain_after_group());
            match r {
                Ok(()) => {
                    st.durable = st.durable.max(target);
                    st.flushes += 1;
                }
                Err(e) => {
                    st.failed = true;
                    self.done.notify_all();
                    return Err(e);
                }
            }
            self.done.notify_all();
        }
    }

    pub fn get_ref(&self, name: &str) -> Result<Option<Id>, Error> {
        self.state.lock().unwrap().store.get_ref(name)
    }

    pub fn read(&self, id: &Id) -> Result<Vec<u8>, Error> {
        self.state.lock().unwrap().store.read(id)
    }

    /// Flushes to disk so far (commits per flush shows the grouping).
    pub fn flushes(&self) -> u64 {
        self.state.lock().unwrap().flushes
    }

    pub fn into_inner(self) -> PackStore {
        self.state.into_inner().unwrap().store
    }
}

/// What [`PackStore::compact`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Compacted {
    /// Sealed packs before and after (the open pack is sealed first).
    pub packs_before: usize,
    pub packs_after: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
    /// Objects copied, and records dropped (old versions, deleted, tombstones).
    pub kept: u64,
    pub dropped: u64,
}

fn open_sealed(root: &Path, n: u32) -> Result<Sealed, Error> {
    let pack = File::open(root.join(format!("packs/{n:08}.pack")))?;
    let mut idx = File::open(root.join(format!("packs/{n:08}.idx")))?;
    let mut head = vec![0u8; IDX_HEAD as usize];
    idx.read_exact(&mut head)?;
    if &head[..8] != IDX_MAGIC {
        return Err(Error::Decode("pack index magic"));
    }
    let mut fanout = [0u32; 256];
    for (i, f) in fanout.iter_mut().enumerate() {
        let at = 16 + i * 4;
        *f = u32::from_le_bytes(head[at..at + 4].try_into().unwrap());
    }
    Ok(Sealed {
        pack,
        idx,
        fanout,
        filter: None,
    })
}

/// Where each object of a pack starts and how long its record is.
type PackIndex = HashMap<Id, (u64, u32)>;

/// Read a pack's records from `start`, stopping at the first torn or
/// corrupt one. Returns the index and the length of the good prefix.
fn scan(path: &Path, start: u64, index: PackIndex) -> Result<(PackIndex, u64), Error> {
    scan_with(path, start, index, None, false)
}

/// [`scan`], collecting ref records (E172) into `refs` in pack order
/// rather than indexing them.
fn scan_with(
    path: &Path,
    start: u64,
    mut index: PackIndex,
    mut refs: Option<&mut BTreeMap<String, Id>>,
    later_only: bool,
) -> Result<(PackIndex, u64), Error> {
    let mut f = File::open(path)?;
    let total = f.metadata()?.len();
    f.seek(SeekFrom::Start(start))?;
    // Records are read in order, so one buffered pass with no seeks.
    let mut f = io::BufReader::with_capacity(1 << 20, f);
    let mut off = start;
    let mut head = [0u8; RECORD_HEAD as usize];
    let mut body = Vec::new();
    while off + RECORD_HEAD + 4 <= total {
        f.read_exact(&mut head)?;
        let id = Id::from_bytes(head[..32].try_into().unwrap());
        let len = u32::from_le_bytes(head[32..36].try_into().unwrap());
        let n = if len == TOMBSTONE { 0 } else { len as u64 };
        if off + RECORD_HEAD + n + 4 > total {
            break;
        }
        body.resize(n as usize, 0);
        f.read_exact(&mut body)?;
        let mut c = [0u8; 4];
        f.read_exact(&mut c)?;
        if u32::from_le_bytes(c) != crc(&id, len, &body) {
            break;
        }
        if id == ref_marker() {
            if let Some(r) = refs.as_deref_mut() {
                // E678: a later ref record, or with `later_only` off a ref
                // record (E172); the two bodies differ in length.
                let rec = parse_later_body(&body)
                    .or_else(|| if later_only { None } else { parse_ref_body(&body) });
                if let Some((name, to)) = rec {
                    r.insert(name, to);
                }
            }
        } else {
            index.insert(id, (off, len));
        }
        off += RECORD_HEAD + n + 4;
    }
    Ok((index, off))
}

/// A checkpoint of the open pack's index: the index file's bytes for the
/// records before `covers`, then `covers` (u64) and a BLAKE3 hash of all of
/// it. Open loads it and scans only what came after; a missing, torn or
/// stale checkpoint only means a longer scan.
/// A checkpoint from an index already in the `.idx` layout (E384).
fn write_ckpt_bytes(path: &Path, idx: &[u8], covers: u64, durable: bool) -> Result<(), Error> {
    let mut h = blake3::Hasher::new();
    h.update(idx);
    h.update(&covers.to_le_bytes());
    let mut trailer = covers.to_le_bytes().to_vec();
    trailer.extend_from_slice(h.finalize().as_bytes());
    let tmp = path.with_extension("ckpt.tmp");
    if durable {
        // E171: read lazily, unhashed, so written like a sealed index.
        let mut f = File::create(&tmp)?;
        f.write_all(idx)?;
        f.write_all(&trailer)?;
        f.sync_all()?;
    } else {
        // No fsync: losing it costs a scan, nothing more.
        let mut f = File::create(&tmp)?;
        f.write_all(idx)?;
        f.write_all(&trailer)?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

/// E171: a checkpoint to search on disk: its file, fanout and the pack
/// length it covers. Checked for size, magic, sorted fanout and coverage;
/// its hash is not read (that would read the whole file). Each record read
/// through it still checks the record's id and CRC.
fn open_ckpt_lazy(path: &Path, pack_len: u64) -> Option<(File, [u32; 256], u64)> {
    let f = File::open(path).ok()?;
    let size = f.metadata().ok()?.len();
    let mut head = vec![0u8; IDX_HEAD as usize];
    f.read_exact_at(&mut head, 0).ok()?;
    if &head[..8] != IDX_MAGIC {
        return None;
    }
    let count = u64::from_le_bytes(head[8..16].try_into().ok()?);
    if size != IDX_HEAD + count * IDX_ENTRY + 8 + 32 {
        return None;
    }
    let mut fanout = [0u32; 256];
    for (i, x) in fanout.iter_mut().enumerate() {
        *x = u32::from_le_bytes(head[16 + i * 4..20 + i * 4].try_into().ok()?);
    }
    if fanout.windows(2).any(|w| w[0] > w[1]) || fanout[255] as u64 != count {
        return None;
    }
    let mut c = [0u8; 8];
    f.read_exact_at(&mut c, size - 40).ok()?;
    let covers = u64::from_le_bytes(c);
    if covers > pack_len {
        return None;
    }
    Some((f, fanout, covers))
}

fn read_ckpt(path: &Path, pack_len: u64) -> Option<(PackIndex, u64)> {
    let b = fs::read(path).ok()?;
    if b.len() < (IDX_HEAD + 8 + 32) as usize || &b[..8] != IDX_MAGIC {
        return None;
    }
    let (body, hash) = b.split_at(b.len() - 32);
    if blake3::hash(body).as_bytes() != hash {
        return None;
    }
    let count = u64::from_le_bytes(body[8..16].try_into().ok()?) as usize;
    if body.len() != IDX_HEAD as usize + count * IDX_ENTRY as usize + 8 {
        return None;
    }
    let covers = u64::from_le_bytes(body[body.len() - 8..].try_into().ok()?);
    if covers > pack_len {
        return None; // the pack lost records the checkpoint names
    }
    let mut index = HashMap::with_capacity(count);
    for i in 0..count {
        let e = &body[IDX_HEAD as usize + i * IDX_ENTRY as usize..][..IDX_ENTRY as usize];
        let id = Id::from_bytes(e[..32].try_into().ok()?);
        let off = u64::from_le_bytes(e[32..40].try_into().ok()?);
        let len = u32::from_le_bytes(e[40..44].try_into().ok()?);
        index.insert(id, (off, len));
    }
    Some((index, covers))
}

fn idx_bytes(index: &HashMap<Id, (u64, u32)>) -> Vec<u8> {
    let mut entries: Vec<(&Id, &(u64, u32))> = index.iter().collect();
    entries.sort_by_key(|(id, _)| **id);
    let mut fanout = [0u32; 256];
    for (id, _) in &entries {
        fanout[id.as_bytes()[0] as usize] += 1;
    }
    for i in 1..256 {
        fanout[i] += fanout[i - 1];
    }
    let mut out = Vec::with_capacity(IDX_HEAD as usize + entries.len() * IDX_ENTRY as usize);
    out.extend_from_slice(IDX_MAGIC);
    out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    for f in fanout {
        out.extend_from_slice(&f.to_le_bytes());
    }
    for (id, (off, len)) in entries {
        out.extend_from_slice(id.as_bytes());
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
    }
    out
}

fn write_idx(path: &Path, index: &HashMap<Id, (u64, u32)>) -> Result<(), Error> {
    write_idx_bytes(path, &idx_bytes(index))
}

fn write_idx_bytes(path: &Path, out: &[u8]) -> Result<(), Error> {
    let tmp = path.with_extension("idx.tmp");
    let mut f = File::create(&tmp)?;
    f.write_all(out)?;
    f.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

impl PackStore {
    /// Up to `n` bytes of the record for `id`, from its start.
    fn read_prefix(&self, id: &Id, n: usize) -> Result<Vec<u8>, Error> {
        match self.locate(id)? {
            None => Err(Error::NotFound(*id)),
            Some((_, _, TOMBSTONE)) => Err(Error::NotFound(*id)),
            Some((pack, off, len)) => {
                let len = (len as usize).min(n) as u32;
                let mut out = vec![0u8; len as usize];
                let at = off + RECORD_HEAD;
                match pack {
                    Some(i) => self.sealed[i].pack.read_exact_at(&mut out, at)?,
                    None if at >= self.flushed => {
                        let s = (at - self.flushed) as usize;
                        out.copy_from_slice(&self.buf[s..s + len as usize]);
                    }
                    None => self.active.read_exact_at(&mut out, at)?,
                }
                Ok(out)
            }
        }
    }
}

impl Drop for PackStore {
    fn drop(&mut self) {
        if !self.waiting.is_empty() {
            let _ = self.write_ref_files(Vec::new());
        }
        let _ = self
            .flush()
            .and_then(|_| self.active.sync_data().map_err(Error::Io));
        if self.flushed > self.ckpt_at {
            let _ = self.checkpoint();
        }
    }
}

impl Store for PackStore {
    fn sync(&mut self) -> Result<(), Error> {
        PackStore::sync(self)
    }
    fn write(&mut self, id: Id, encoded: &[u8]) -> Result<bool, Error> {
        if self.has(&id) {
            return Ok(false);
        }
        self.append(id, Some(encoded))?;
        Ok(true)
    }

    fn replace(&mut self, id: Id, encoded: &[u8]) -> Result<(), Error> {
        self.append(id, Some(encoded))
    }

    fn read(&self, id: &Id) -> Result<Vec<u8>, Error> {
        match self.locate(id)? {
            None => Err(Error::NotFound(*id)),
            Some((_, _, TOMBSTONE)) => Err(Error::NotFound(*id)),
            Some((pack, off, len)) => {
                let at = off + RECORD_HEAD;
                if pack.is_none() && at >= self.flushed {
                    let s = (at - self.flushed) as usize;
                    return Ok(self.buf[s..s + len as usize].to_vec());
                }
                // On disk: the whole record in one read, its CRC checked, so
                // a record a checkpoint or index names is still verified.
                let mut rec = vec![0u8; RECORD_HEAD as usize + len as usize + 4];
                match pack {
                    Some(i) => self.sealed[i].pack.read_exact_at(&mut rec, off)?,
                    None => self.active.read_exact_at(&mut rec, off)?,
                }
                let (head, rest) = rec.split_at(RECORD_HEAD as usize);
                let (body, c) = rest.split_at(len as usize);
                if &head[..32] != id.as_bytes()
                    || u32::from_le_bytes(c.try_into().unwrap()) != crc(id, len, body)
                {
                    return Err(Error::Corrupt(*id));
                }
                Ok(body.to_vec())
            }
        }
    }

    // E139: the first `n` bytes of a record, read from the pack alone.
    fn read_head(&self, id: &Id, n: usize) -> Result<Vec<u8>, Error> {
        self.read_prefix(id, n)
    }

    // E367: every live record's head in one pass: the indexes read in large
    // blocks, then each pack's heads in offset order, in large blocks, in
    // place of a lookup and a read for each id.
    fn heads(&self, n: usize, f: &mut dyn FnMut(Id, &[u8])) -> Result<(), Error> {
        // Newest wins, as in `locate`: sealed oldest first, then the open
        // pack's checkpoint, then the records after it. `None` is the open
        // pack. Each source is in id order, so a stable sort of them all,
        // oldest first, only merges runs, and the last of each id is newest.
        let mut all: Vec<(Id, Option<usize>, u64, u32)> = Vec::new();
        for (i, s) in self.sealed.iter().enumerate() {
            all.extend(
                s.entries()?
                    .into_iter()
                    .map(|(id, o, l)| (id, Some(i), o, l)),
            );
        }
        if let Some(b) = &self.base {
            all.extend(b.entries()?.into_iter().map(|(id, o, l)| (id, None, o, l)));
        }
        let mut open: Vec<_> = self
            .active_index
            .iter()
            .map(|(id, &(o, l))| (*id, None, o, l))
            .collect();
        open.sort_unstable_by_key(|e| e.0);
        all.extend(open);
        all.sort_by_key(|e| e.0);
        let mut by_pack: Vec<Vec<(u64, u32, Id)>> = vec![Vec::new(); self.sealed.len() + 1];
        for (k, &(id, pack, off, len)) in all.iter().enumerate() {
            let newest = all.get(k + 1).is_none_or(|next| next.0 != id);
            if newest && len != TOMBSTONE {
                by_pack[pack.unwrap_or(self.sealed.len())].push((off, len, id));
            }
        }
        drop(all);
        const BLOCK: u64 = 1 << 20;
        let mut block = Vec::new();
        for (p, mut recs) in by_pack.into_iter().enumerate() {
            recs.sort_unstable_by_key(|r| r.0);
            let (file, end) = match self.sealed.get(p) {
                Some(s) => (&s.pack, s.pack.metadata()?.len()),
                None => (&self.active, self.flushed),
            };
            let mut at0 = 0u64; // where `block` starts in the file
            block.clear();
            for (off, len, id) in recs {
                let at = off + RECORD_HEAD;
                let k = (len as usize).min(n);
                if p == self.sealed.len() && at >= self.flushed {
                    let s = (at - self.flushed) as usize;
                    f(id, &self.buf[s..s + k]);
                    continue;
                }
                if at < at0 || at + k as u64 > at0 + block.len() as u64 {
                    let want = BLOCK.max(k as u64).min(end.saturating_sub(at));
                    if want < k as u64 {
                        return Err(Error::Corrupt(id));
                    }
                    block.resize(want as usize, 0);
                    file.read_exact_at(&mut block, at)?;
                    at0 = at;
                }
                let s = (at - at0) as usize;
                f(id, &block[s..s + k]);
            }
        }
        Ok(())
    }

    // E147: from the index alone.
    fn stored_len(&self, id: &Id) -> Result<usize, Error> {
        match self.locate(id)? {
            Some((_, _, len)) if len != TOMBSTONE => Ok(len as usize),
            _ => Err(Error::NotFound(*id)),
        }
    }

    fn has(&self, id: &Id) -> bool {
        matches!(self.locate(id), Ok(Some((_, _, len))) if len != TOMBSTONE)
    }

    fn ids(&self) -> Result<Vec<Id>, Error> {
        self.ids_with_prefix(&[])
    }

    fn ids_with_prefix(&self, prefix: &[u8]) -> Result<Vec<Id>, Error> {
        // Oldest first, so newer packs overwrite: a later tombstone wins.
        let mut live: BTreeMap<Id, bool> = BTreeMap::new();
        for s in &self.sealed {
            let (lo, hi) = s.range(prefix);
            for i in lo..hi {
                let (id, _, len) = s.entry(i)?;
                if id.as_bytes().starts_with(prefix) {
                    live.insert(id, len != TOMBSTONE);
                }
            }
        }
        if let Some(b) = &self.base {
            let (lo, hi) = b.range(prefix);
            for i in lo..hi {
                let (id, _, len) = b.entry(i)?;
                if id.as_bytes().starts_with(prefix) {
                    live.insert(id, len != TOMBSTONE);
                }
            }
        }
        let mut ix = self.prefix_ix.lock().unwrap();
        let ix = &mut *ix;
        let sorted = ix.sorted.get_or_insert_with(|| {
            let mut v: Vec<Id> = self.active_index.keys().copied().collect();
            v.sort_unstable();
            v
        });
        let lo = sorted.partition_point(|id| id.as_bytes()[..] < *prefix);
        let found = sorted[lo..]
            .iter()
            .take_while(|id| id.as_bytes().starts_with(prefix))
            .chain(
                ix.recent
                    .iter()
                    .filter(|id| id.as_bytes().starts_with(prefix)),
            );
        for id in found {
            live.insert(*id, self.active_index[id].1 != TOMBSTONE);
        }
        Ok(live
            .into_iter()
            .filter(|(_, l)| *l)
            .map(|(id, _)| id)
            .collect())
    }

    fn delete(&mut self, id: &Id) -> Result<(), Error> {
        if !self.has(id) {
            return Err(Error::NotFound(*id));
        }
        self.append(*id, None)
    }

    fn get_ref(&self, name: &str) -> Result<Option<Id>, Error> {
        check_ref_name(name)?;
        if self.opts.ref_log {
            return Ok(self.log_refs.get(name).copied());
        }
        // E678: a later ref outranks a file of its name; E684: so does a
        // ref waiting to be written as one.
        if let Some(id) = self.log_refs.get(name).or_else(|| self.waiting.get(name)) {
            return Ok(Some(*id));
        }
        match fs::read_to_string(self.root.join("refs").join(name)) {
            Ok(s) => Ok(Some(s.trim().parse()?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn set_ref(&mut self, name: &str, expected: Option<Id>, new: Id) -> Result<(), Error> {
        check_ref_name(name)?;
        if self.get_ref(name)? != expected {
            return Err(Error::RefConflict(name.into()));
        }
        if self.opts.ref_log {
            // E172: the ref record follows the objects in the same file, and
            // a scan stops at the first bad record, so one sync covers both.
            let body = ref_body(name, &new);
            let marker = ref_marker();
            let len = body.len() as u32;
            self.buf.extend_from_slice(marker.as_bytes());
            self.buf.extend_from_slice(&len.to_le_bytes());
            self.buf.extend_from_slice(&body);
            self.buf
                .extend_from_slice(&crc(&marker, len, &body).to_le_bytes());
            self.flush()?;
            self.active.sync_data()?;
            self.log_refs.insert(name.to_string(), new);
            return self.maintain();
        }
        if self.log_refs.contains_key(name) {
            // E678: a later ref stays a record: one more, then a sync.
            self.append_later_record(name, &new);
            self.log_refs.insert(name.to_string(), new);
            return self.sync();
        }
        if !self.waiting.is_empty() {
            // E684: with the refs waiting, in one round of syncs.
            return self.write_ref_files(vec![(name.to_string(), new)]);
        }
        self.sync()?; // objects first, then the ref that reaches them
        let path = self.root.join("refs").join(name);
        fs::create_dir_all(path.parent().unwrap())?;
        let tmp = path.with_file_name(format!(
            "{}.lock",
            path.file_name().unwrap().to_string_lossy()
        ));
        let mut f = File::create(&tmp)?;
        f.write_all(format!("{new}\n").as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// E677: with the ref log, each ref's record follows what is buffered
    /// (the objects it names among it) and waits for the next sync, durable
    /// ref move or close, as [`PackStore::stage_ref`] (E177); a pack due to
    /// be sealed or checkpointed is synced at once. Records are read back
    /// in order up to the first bad one, so whatever of them reaches the
    /// disk never names more than reached it before. With ref files and
    /// the later log (E678) the same, as later records. With ref files
    /// alone (E684) the refs wait in memory, where lookups and listings
    /// find them, and are written as files with the next sync, durable ref
    /// move or close, after the objects they name, in one round of syncs
    /// for all; once [`PackStore::set_waiting_refs`]'s number of them wait
    /// ([`WAITING_REFS`] by default), at once.
    fn set_refs_later(&mut self, refs: &[(String, Option<Id>, Id)]) -> Result<(), Error> {
        let later = self.later_log();
        for (name, expected, _) in refs {
            check_ref_name(name)?;
            if self.get_ref(name)? != *expected {
                return Err(Error::RefConflict(name.clone()));
            }
        }
        if !self.opts.ref_log && !later {
            for (name, _, new) in refs {
                self.waiting.insert(name.clone(), *new);
            }
            if self.waiting.len() >= self.waiting_limit {
                return self.write_ref_files(Vec::new());
            }
            return Ok(());
        }
        for (name, _, new) in refs {
            if later {
                self.append_later_record(name, new);
            } else {
                self.append_ref_record(name, new);
            }
            self.log_refs.insert(name.clone(), *new);
        }
        // A seal or checkpoint names what precedes it, so it syncs first
        // (as after a group flush, E177).
        self.maintain_after_group()?;
        if self.buf.len() >= 1 << 20 {
            self.flush()?;
        }
        Ok(())
    }

    /// E671: every expected value checked first; with the ref log, every
    /// ref record after the objects and one sync for all; with ref files,
    /// every ref's file written, one round of syncs for the objects and all
    /// of them (`sync_files`, E684: the pack among them, where E671 synced
    /// it first), then each renamed into place.
    fn set_refs(&mut self, refs: &[(String, Option<Id>, Id)]) -> Result<(), Error> {
        for (name, expected, _) in refs {
            check_ref_name(name)?;
            if self.get_ref(name)? != *expected {
                return Err(Error::RefConflict(name.clone()));
            }
        }
        if !self.opts.ref_log && refs.iter().any(|(n, _, _)| self.log_refs.contains_key(n)) {
            // E678: later refs stay records, made durable by the sync the
            // ref files take first (or one of their own); then the rest.
            let (logged, files): (Vec<_>, Vec<_>) =
                refs.iter().cloned().partition(|(n, _, _)| self.log_refs.contains_key(n));
            for (name, _, new) in &logged {
                self.append_later_record(name, new);
                self.log_refs.insert(name.clone(), *new);
            }
            if files.is_empty() {
                return self.sync();
            }
            return self.set_refs(&files);
        }
        if refs.len() < 2 {
            return (refs.iter()).try_for_each(|(n, e, new)| self.set_ref(n, *e, *new));
        }
        if self.opts.ref_log {
            let marker = ref_marker();
            for (name, _, new) in refs {
                let body = ref_body(name, new);
                let len = body.len() as u32;
                self.buf.extend_from_slice(marker.as_bytes());
                self.buf.extend_from_slice(&len.to_le_bytes());
                self.buf.extend_from_slice(&body);
                self.buf
                    .extend_from_slice(&crc(&marker, len, &body).to_le_bytes());
            }
            self.flush()?;
            self.active.sync_data()?;
            for (name, _, new) in refs {
                self.log_refs.insert(name.clone(), *new);
            }
            return self.maintain();
        }
        // E684: objects first, then the refs that reach them, with any
        // waiting, in one round of syncs.
        self.write_ref_files(refs.iter().map(|(n, _, new)| (n.clone(), *new)).collect())
    }

    fn refs(&self) -> Result<Vec<(String, Id)>, Error> {
        if self.opts.ref_log {
            return Ok(self.log_refs.iter().map(|(k, v)| (k.clone(), *v)).collect());
        }
        if self.log_refs.is_empty() && self.waiting.is_empty() {
            return file_refs(&self.root);
        }
        // E678: files, each later ref in place of a file of its name; E684:
        // and each waiting ref.
        let mut all: BTreeMap<String, Id> = file_refs(&self.root)?.into_iter().collect();
        all.extend(self.log_refs.iter().map(|(k, v)| (k.clone(), *v)));
        all.extend(self.waiting.iter().map(|(k, v)| (k.clone(), *v)));
        Ok(all.into_iter().collect())
    }

    /// Every mode's later refs wait (E684: with ref files alone, in memory).
    fn later_refs_wait(&self) -> bool {
        true
    }
}

/// Refs kept as files under `root/refs`, sorted by name.
fn file_refs(root: &Path) -> Result<Vec<(String, Id)>, Error> {
    let mut out = Vec::new();
    let base = root.join("refs");
    let mut stack = vec![base.clone()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir)? {
            let e = e?;
            let p = e.path();
            if e.file_type()?.is_dir() {
                stack.push(p);
            } else if !p.to_string_lossy().ends_with(".lock") {
                let name = p
                    .strip_prefix(&base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.push((name, fs::read_to_string(&p)?.trim().parse()?));
            }
        }
    }
    out.sort();
    Ok(out)
}

// ---------------------------------------------------------------------------
// E170: packs for content, RocksDB for refs (and optionally the index).

#[cfg(feature = "store-rocksdb")]
pub mod hybrid {
    //! Two hybrids of [`PackStore`](super::PackStore) and RocksDB (E170).
    //!
    //! - [`RefsHybrid`]: objects in packs with their own index, as in
    //!   `PackStore`; refs in RocksDB. A commit is the pack's `sync_data`, then
    //!   one synced RocksDB write of the ref, in place of a ref file written,
    //!   synced and renamed.
    //! - [`IndexHybrid`]: objects in append-only pack files with no index of
    //!   their own; where each object lives, and the refs, in RocksDB. A
    //!   commit is the pack's `sync_data`, then one synced RocksDB batch that
    //!   holds the new objects' locations and the ref. Open reads no pack
    //!   index or checkpoint: RocksDB's open is the whole cost.
    //!
    //! Both keep the store contract: bytes reach disk before the ref (or
    //! location) that names them, and every read checks the record's CRC.
    use super::rocks::Rocks;
    use super::*;

    /// Packs for objects, RocksDB for refs.
    pub struct RefsHybrid {
        packs: PackStore,
        refs: Rocks,
    }

    impl RefsHybrid {
        pub fn open(root: impl AsRef<Path>) -> Result<RefsHybrid, Error> {
            let root = root.as_ref();
            Ok(RefsHybrid {
                packs: PackStore::open(root.join("packs-store"))?,
                refs: Rocks::open(root.join("refs-db"), false)?,
            })
        }
    }

    impl Store for RefsHybrid {
        fn sync(&mut self) -> Result<(), Error> {
            self.packs.sync()
        }
        fn write(&mut self, id: Id, encoded: &[u8]) -> Result<bool, Error> {
            self.packs.write(id, encoded)
        }
        fn replace(&mut self, id: Id, encoded: &[u8]) -> Result<(), Error> {
            self.packs.replace(id, encoded)
        }
        fn read(&self, id: &Id) -> Result<Vec<u8>, Error> {
            self.packs.read(id)
        }
        fn read_head(&self, id: &Id, n: usize) -> Result<Vec<u8>, Error> {
            self.packs.read_head(id, n)
        }
        fn stored_len(&self, id: &Id) -> Result<usize, Error> {
            self.packs.stored_len(id)
        }
        fn has(&self, id: &Id) -> bool {
            self.packs.has(id)
        }
        fn ids(&self) -> Result<Vec<Id>, Error> {
            self.packs.ids()
        }
        fn ids_with_prefix(&self, prefix: &[u8]) -> Result<Vec<Id>, Error> {
            self.packs.ids_with_prefix(prefix)
        }
        fn delete(&mut self, id: &Id) -> Result<(), Error> {
            self.packs.delete(id)
        }
        fn get_ref(&self, name: &str) -> Result<Option<Id>, Error> {
            check_ref_name(name)?;
            Ok(self
                .refs
                .get(Table::Refs, name.as_bytes())?
                .and_then(|v| parse_id(&v)))
        }
        fn set_ref(&mut self, name: &str, expected: Option<Id>, new: Id) -> Result<(), Error> {
            check_ref_name(name)?;
            if self.get_ref(name)? != expected {
                return Err(Error::RefConflict(name.into()));
            }
            self.packs.sync()?; // objects first, then the ref that reaches them
            let e = expected.map(|e| *e.as_bytes());
            self.refs.apply(
                &[KvOp {
                    table: Table::Refs,
                    key: name.as_bytes(),
                    value: Some(new.as_bytes()),
                }],
                Some((name, e.as_ref().map(|e| &e[..]))),
            )
        }
        fn refs(&self) -> Result<Vec<(String, Id)>, Error> {
            let mut out = Vec::new();
            for (k, v) in self.refs.entries(Table::Refs)? {
                if let (Ok(name), Some(id)) = (String::from_utf8(k), parse_id(&v)) {
                    out.push((name, id));
                }
            }
            Ok(out)
        }
    }

    /// Where an object's record starts: pack number, offset, body length.
    #[derive(Clone, Copy)]
    struct Loc {
        pack: u32,
        off: u64,
        len: u32,
    }

    impl Loc {
        fn bytes(&self) -> [u8; 16] {
            let mut b = [0u8; 16];
            b[..4].copy_from_slice(&self.pack.to_le_bytes());
            b[4..12].copy_from_slice(&self.off.to_le_bytes());
            b[12..].copy_from_slice(&self.len.to_le_bytes());
            b
        }
        fn parse(b: &[u8]) -> Option<Loc> {
            (b.len() == 16).then(|| Loc {
                pack: u32::from_le_bytes(b[..4].try_into().unwrap()),
                off: u64::from_le_bytes(b[4..12].try_into().unwrap()),
                len: u32::from_le_bytes(b[12..].try_into().unwrap()),
            })
        }
    }

    /// Append-only pack files for objects; every location and every ref in
    /// RocksDB. Records are `PackStore`'s (`id | len | bytes | crc32`).
    pub struct IndexHybrid {
        root: PathBuf,
        db: Rocks,
        packs: Vec<File>, // by number; the last is open for appends
        buf: Vec<u8>,
        flushed: u64,
        /// Written since the last commit: readable now, durable with the next.
        pending: BTreeMap<Id, Option<Loc>>,
    }

    impl IndexHybrid {
        pub fn open(root: impl Into<PathBuf>) -> Result<IndexHybrid, Error> {
            let root = root.into();
            fs::create_dir_all(root.join("packs"))?;
            let db = Rocks::open(root.join("index-db"), false)?;
            let mut nos: Vec<u32> = fs::read_dir(root.join("packs"))?
                .filter_map(|e| {
                    e.ok()?
                        .file_name()
                        .to_str()?
                        .strip_suffix(".pack")?
                        .parse()
                        .ok()
                })
                .collect();
            nos.sort();
            if nos.is_empty() {
                nos.push(0);
            }
            let mut packs = Vec::new();
            for n in 0..=*nos.last().unwrap() {
                packs.push(
                    OpenOptions::new()
                        .create(true)
                        .truncate(false)
                        .read(true)
                        .write(true)
                        .open(root.join(format!("packs/{n:08}.pack")))?,
                );
            }
            // A torn tail is past every location RocksDB holds, so it is
            // unreachable; new records simply follow it.
            let flushed = packs.last().unwrap().metadata()?.len();
            Ok(IndexHybrid {
                root,
                db,
                packs,
                buf: Vec::new(),
                flushed,
                pending: BTreeMap::new(),
            })
        }

        fn active(&self) -> u32 {
            self.packs.len() as u32 - 1
        }

        fn append(&mut self, id: Id, bytes: &[u8]) -> Result<(), Error> {
            let len = bytes.len() as u32;
            let off = self.flushed + self.buf.len() as u64;
            self.buf.extend_from_slice(id.as_bytes());
            self.buf.extend_from_slice(&len.to_le_bytes());
            self.buf.extend_from_slice(bytes);
            self.buf
                .extend_from_slice(&crc(&id, len, bytes).to_le_bytes());
            let pack = self.active();
            self.pending.insert(id, Some(Loc { pack, off, len }));
            if self.buf.len() >= 1 << 20 {
                self.flush()?;
            }
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Error> {
            if !self.buf.is_empty() {
                let f = self.packs.last().unwrap();
                f.write_all_at(&self.buf, self.flushed)?;
                self.flushed += self.buf.len() as u64;
                self.buf.clear();
            }
            Ok(())
        }

        /// Pack bytes durable, then one synced batch: locations and the ref.
        fn commit(&mut self, guard: Option<(&str, Option<Id>, Id)>) -> Result<(), Error> {
            if self.pending.is_empty() && guard.is_none() {
                return Ok(());
            }
            self.flush()?;
            if !self.pending.is_empty() {
                self.packs.last().unwrap().sync_data()?;
            }
            let locs: Vec<(Id, Option<[u8; 16]>)> = self
                .pending
                .iter()
                .map(|(id, l)| (*id, l.map(|l| l.bytes())))
                .collect();
            let mut ops: Vec<KvOp> = locs
                .iter()
                .map(|(id, l)| KvOp {
                    table: Table::Objects,
                    key: id.as_bytes(),
                    value: l.as_ref().map(|b| &b[..]),
                })
                .collect();
            let expected = guard.and_then(|(_, e, _)| e).map(|e| *e.as_bytes());
            let new = guard.map(|(_, _, n)| *n.as_bytes());
            if let (Some((name, _, _)), Some(new)) = (guard, new.as_ref()) {
                ops.push(KvOp {
                    table: Table::Refs,
                    key: name.as_bytes(),
                    value: Some(new),
                });
            }
            let g = guard.map(|(name, _, _)| (name, expected.as_ref().map(|e| &e[..])));
            self.db.apply(&ops, g)?;
            self.pending.clear();
            if self.flushed >= PACK_SEAL_BYTES {
                let n = self.active() + 1;
                self.packs.push(
                    OpenOptions::new()
                        .create(true)
                        .truncate(false)
                        .read(true)
                        .write(true)
                        .open(self.root.join(format!("packs/{n:08}.pack")))?,
                );
                self.flushed = 0;
            }
            Ok(())
        }

        fn locate(&self, id: &Id) -> Result<Option<Loc>, Error> {
            if let Some(l) = self.pending.get(id) {
                return Ok(*l);
            }
            Ok(self
                .db
                .get(Table::Objects, id.as_bytes())?
                .and_then(|b| Loc::parse(&b)))
        }

        pub fn sync(&mut self) -> Result<(), Error> {
            self.commit(None)
        }
    }

    impl Drop for IndexHybrid {
        fn drop(&mut self) {
            let _ = self.commit(None);
        }
    }

    impl Store for IndexHybrid {
        fn sync(&mut self) -> Result<(), Error> {
            IndexHybrid::sync(self)
        }
        fn write(&mut self, id: Id, encoded: &[u8]) -> Result<bool, Error> {
            if self.has(&id) {
                return Ok(false);
            }
            self.append(id, encoded)?;
            Ok(true)
        }
        fn replace(&mut self, id: Id, encoded: &[u8]) -> Result<(), Error> {
            self.append(id, encoded)
        }
        fn read(&self, id: &Id) -> Result<Vec<u8>, Error> {
            let Some(l) = self.locate(id)? else {
                return Err(Error::NotFound(*id));
            };
            let at = l.off + RECORD_HEAD;
            if l.pack == self.active() && at >= self.flushed {
                let s = (at - self.flushed) as usize;
                return Ok(self.buf[s..s + l.len as usize].to_vec());
            }
            let mut rec = vec![0u8; RECORD_HEAD as usize + l.len as usize + 4];
            self.packs[l.pack as usize].read_exact_at(&mut rec, l.off)?;
            let (head, rest) = rec.split_at(RECORD_HEAD as usize);
            let (body, c) = rest.split_at(l.len as usize);
            if &head[..32] != id.as_bytes()
                || u32::from_le_bytes(c.try_into().unwrap()) != crc(id, l.len, body)
            {
                return Err(Error::Corrupt(*id));
            }
            Ok(body.to_vec())
        }
        fn stored_len(&self, id: &Id) -> Result<usize, Error> {
            match self.locate(id)? {
                Some(l) => Ok(l.len as usize),
                None => Err(Error::NotFound(*id)),
            }
        }
        fn has(&self, id: &Id) -> bool {
            matches!(self.locate(id), Ok(Some(_)))
        }
        fn ids(&self) -> Result<Vec<Id>, Error> {
            self.ids_with_prefix(&[])
        }
        fn ids_with_prefix(&self, prefix: &[u8]) -> Result<Vec<Id>, Error> {
            let mut live: BTreeMap<Id, bool> = BTreeMap::new();
            for k in self.db.keys(Table::Objects, prefix)? {
                if let Some(id) = parse_id(&k) {
                    live.insert(id, true);
                }
            }
            for (id, l) in &self.pending {
                if id.as_bytes().starts_with(prefix) {
                    live.insert(*id, l.is_some());
                }
            }
            Ok(live
                .into_iter()
                .filter(|(_, l)| *l)
                .map(|(id, _)| id)
                .collect())
        }
        fn delete(&mut self, id: &Id) -> Result<(), Error> {
            if !self.has(id) {
                return Err(Error::NotFound(*id));
            }
            // The record stays in its pack until a cleaner runs; the
            // location goes with the next commit.
            self.pending.insert(*id, None);
            Ok(())
        }
        fn get_ref(&self, name: &str) -> Result<Option<Id>, Error> {
            check_ref_name(name)?;
            Ok(self
                .db
                .get(Table::Refs, name.as_bytes())?
                .and_then(|v| parse_id(&v)))
        }
        fn set_ref(&mut self, name: &str, expected: Option<Id>, new: Id) -> Result<(), Error> {
            check_ref_name(name)?;
            if self.get_ref(name)? != expected {
                return Err(Error::RefConflict(name.into()));
            }
            self.commit(Some((name, expected, new)))
        }
        fn refs(&self) -> Result<Vec<(String, Id)>, Error> {
            let mut out = Vec::new();
            for (k, v) in self.db.entries(Table::Refs)? {
                if let (Ok(name), Some(id)) = (String::from_utf8(k), parse_id(&v)) {
                    out.push((name, id));
                }
            }
            Ok(out)
        }
    }
}

#[cfg(test)]
mod pack_index_tests {
    use super::*;

    /// E678: with ref files, open reads only later ref records: a ref
    /// record a cut-short move to the ref log left (E676) never stands in
    /// for a ref file, and code that reads only ref records (E172) skips
    /// later ones, whose bodies are a byte longer.
    #[test]
    fn later_records_and_ref_records_do_not_mix() {
        let id = |n: u8| Id::from_bytes([n; 32]);
        let files = PackOptions {
            lazy_checkpoint: true,
            filters: true,
            ref_log: false,
            later_log: false,
        };
        let later = PackOptions { later_log: true, ..files };
        let dir = tempfile::tempdir().unwrap();
        let mut s = PackStore::open_with(dir.path(), later).unwrap();
        s.write(id(1), b"one").unwrap();
        s.set_ref("heads/main", None, id(1)).unwrap();
        // As a cut-short move would leave it: a ref record, files in charge.
        s.append_ref_record("heads/main", &id(7));
        s.write(id(2), b"two").unwrap();
        s.set_refs_later(&[("steps/a/pinned".into(), None, id(2))])
            .unwrap();
        s.sync().unwrap();
        drop(s);
        let s = PackStore::open_with(dir.path(), later).unwrap();
        assert_eq!(s.get_ref("heads/main").unwrap(), Some(id(1)));
        assert_eq!(s.get_ref("steps/a/pinned").unwrap(), Some(id(2)));
        drop(s);
        let pack = dir.path().join("packs/00000000.pack");
        let mut only_refs = BTreeMap::new();
        scan_with(&pack, 0, HashMap::new(), Some(&mut only_refs), false).unwrap();
        let mut only_later = BTreeMap::new();
        scan_with(&pack, 0, HashMap::new(), Some(&mut only_later), true).unwrap();
        assert_eq!(only_later.len(), 1);
        assert_eq!(only_later.get("steps/a/pinned"), Some(&id(2)));
        assert_eq!(only_refs.get("heads/main"), Some(&id(7)));
        // The ref log reads both kinds.
        assert_eq!(only_refs.get("steps/a/pinned"), Some(&id(2)));
        assert!(parse_ref_body(&later_body("steps/a/pinned", &id(2))).is_none());
        // A ref record whose id ends in the later byte is still not one.
        let ends_in_l = Id::from_bytes([LATER_KIND; 32]);
        assert!(parse_later_body(&ref_body("steps/a/pinned", &ends_in_l)).is_none());
    }

    /// E384: a checkpoint and a seal written by merging the lazy checkpoint
    /// with the records after it hold the bytes a full in-memory copy gave,
    /// with rewritten and deleted ids, and the store reads the same after.
    #[test]
    fn merged_index_bytes_equal_a_full_copy() {
        let dir = tempfile::tempdir().unwrap();
        let opts = PackOptions {
            lazy_checkpoint: true,
            filters: true,
            ..Default::default()
        };
        let mut st = PackStore::open_with(dir.path(), opts).unwrap();
        let body = |n: u32, v: u32| format!("object {n} version {v}").into_bytes();
        let id = |n: u32| Id::of(&n.to_le_bytes());
        let check = |st: &PackStore| {
            let old = idx_bytes(&st.full_active_index().unwrap());
            assert_eq!(st.active_idx_bytes().unwrap(), old);
            old
        };
        // Empty, then records only, then a checkpoint under new records.
        check(&st);
        let mut model: HashMap<u32, Option<Vec<u8>>> = HashMap::new();
        for n in 0..30_000 {
            st.write(id(n), &body(n, 0)).unwrap();
            model.insert(n, Some(body(n, 0)));
        }
        check(&st);
        let mut want = None;
        for round in 1..4u32 {
            st.flush().unwrap();
            let full = check(&st);
            st.checkpoint().unwrap();
            let ckpt = fs::read(dir.path().join("packs/00000000.ckpt")).unwrap();
            assert_eq!(&ckpt[..full.len()], &full[..], "round {round}");
            let flt = Filter::build(st.full_active_index().unwrap().keys());
            assert_eq!(Filter::build_from_idx(&full).bits, flt.bits);
            // New ids on both sides of old ones, rewrites and deletes of
            // ids the checkpoint holds.
            for n in (0..40_000).step_by(3 + round as usize) {
                if n % 7 == 0 {
                    if model.get(&n).is_some_and(|v| v.is_some()) {
                        st.delete(&id(n)).unwrap();
                        model.insert(n, None);
                    }
                } else {
                    st.replace(id(n), &body(n, round)).unwrap();
                    model.insert(n, Some(body(n, round)));
                }
            }
            want = Some(check(&st));
        }
        // A seal writes the same index.
        st.flush().unwrap();
        let full = want.take().unwrap();
        assert_eq!(check(&st), full);
        st.seal().unwrap();
        assert_eq!(
            fs::read(dir.path().join("packs/00000000.idx")).unwrap(),
            full
        );
        st.sync().unwrap();
        drop(st);
        let st = PackStore::open_with(dir.path(), opts).unwrap();
        for n in 0..40_000u32 {
            match model.get(&n) {
                Some(Some(b)) => assert_eq!(&st.read(&id(n)).unwrap(), b, "{n}"),
                _ => assert!(st.read(&id(n)).is_err(), "{n} should be absent"),
            }
        }
    }

    #[test]
    fn sealed_lookup_finds_every_id_and_no_other() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("packs")).unwrap();
        File::create(dir.path().join("packs/00000000.pack")).unwrap();
        let mut index = HashMap::new();
        for n in 0..200_000u32 {
            index.insert(Id::of(&n.to_le_bytes()), (n as u64 * 7, n));
        }
        write_idx(&dir.path().join("packs/00000000.idx"), &index).unwrap();
        let s = open_sealed(dir.path(), 0).unwrap();
        for (id, at) in &index {
            assert_eq!(s.find(id).unwrap(), Some(*at));
        }
        for n in 200_000..210_000u32 {
            assert_eq!(s.find(&Id::of(&n.to_le_bytes())).unwrap(), None);
        }
        // Clustered ids (not hash-like) still work through the fallback.
        let mut index = HashMap::new();
        for n in 0..5_000u32 {
            let mut b = [0u8; 32];
            b[0] = 7;
            b[28..].copy_from_slice(&n.to_be_bytes());
            index.insert(Id::from_bytes(b), (n as u64, 1));
        }
        write_idx(&dir.path().join("packs/00000000.idx"), &index).unwrap();
        let s = open_sealed(dir.path(), 0).unwrap();
        for (id, at) in &index {
            assert_eq!(s.find(id).unwrap(), Some(*at));
        }
    }

    /// E175: through a filter every id is still found, few others are
    /// searched for, and a damaged or stale filter file is rebuilt.
    #[test]
    fn sealed_filter_has_no_false_negatives() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("packs")).unwrap();
        File::create(dir.path().join("packs/00000000.pack")).unwrap();
        let mut index = HashMap::new();
        for n in 0..100_000u32 {
            index.insert(Id::of(&n.to_le_bytes()), (n as u64 * 7, n));
        }
        write_idx(&dir.path().join("packs/00000000.idx"), &index).unwrap();
        let flt = dir.path().join("packs/00000000.flt");
        let mut s = open_sealed(dir.path(), 0).unwrap();
        let f = Filter::load_or_build(&flt, &s.idx, s.fanout[255]).unwrap();
        s.filter = Some(Box::new(f));
        for (id, at) in &index {
            assert_eq!(s.find(id).unwrap(), Some(*at));
        }
        let f = s.filter.as_ref().unwrap();
        let passed = (100_000..200_000u32)
            .filter(|n| f.may_have(&Id::of(&n.to_le_bytes())))
            .count();
        assert!(passed < 2_000, "false positives {passed} of 100,000");
        // A filter written for another index (wrong count) or damaged is not used.
        assert!(Filter::load(&flt, 99_999).is_none());
        let mut b = fs::read(&flt).unwrap();
        b[100] ^= 1;
        fs::write(&flt, &b).unwrap();
        assert!(Filter::load(&flt, 100_000).is_none());
        let f = Filter::load_or_build(&flt, &s.idx, 100_000).unwrap();
        s.filter = Some(Box::new(f));
        for (id, at) in &index {
            assert_eq!(s.find(id).unwrap(), Some(*at));
        }
        assert!(
            Filter::load(&flt, 100_000).is_some(),
            "rebuilt and rewritten"
        );
    }
}
