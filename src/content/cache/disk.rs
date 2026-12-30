//! One bounded worker per active disk cache. HTTP workers never wait on a
//! filesystem lock. A full command queue turns reads and fills into misses.
use super::{Entry, Freshness, Key, MAX_BODY, MAX_HEADERS, header_size};
use bytes::Bytes;
use http::{HeaderName, HeaderValue};
use pingora::http::ResponseHeader;
use ring::digest::{self, SHA256};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{OwnedSemaphorePermit, mpsc, oneshot};

type Id = [u8; 32];
type Lookup = (Option<Arc<Entry>>, u64);
const BYPASS: u64 = u64::MAX;

#[derive(Debug)]
pub(super) struct Disk {
    namespace: Id,
    sender: mpsc::Sender<Command>,
    disabled: Arc<AtomicBool>,
}

enum Command {
    Read(Id, oneshot::Sender<Lookup>),
    Current(u64, oneshot::Sender<bool>),
    Write(Id, u64, Box<Entry>, OwnedSemaphorePermit),
    Purge(Option<Id>, Option<i64>, oneshot::Sender<bool>),
}

fn hash(parts: &[&[u8]]) -> Id {
    let mut sha = digest::Context::new(&SHA256);
    for part in parts {
        sha.update(&(part.len() as u64).to_le_bytes());
        sha.update(part);
    }
    let mut result = [0; 32];
    result.copy_from_slice(sha.finish().as_ref());
    result
}

impl Disk {
    pub(super) fn open(
        path: &Path,
        capacity: usize,
        base: &Path,
        input: &str,
    ) -> Result<Self, String> {
        let setup = || -> Result<Self, Box<dyn std::error::Error>> {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(path)?;
            let file = path.canonicalize()?.join(".plainroute-cache.sqlite");
            let mut db = Connection::open_with_flags(
                file,
                OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_CREATE
                    | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?;
            db.busy_timeout(Duration::from_secs(2))?;
            db.pragma_update(None, "trusted_schema", false)?;
            let page: usize = db.query_row("PRAGMA page_size", [], |row| row.get(0))?;
            let limit = (capacity / page).min(2_000_000_000);
            let accepted: usize =
                db.pragma_update_and_check(None, "max_page_count", limit, |row| row.get(0))?;
            if accepted > limit {
                return Err(
                    "existing database exceeds requested size, select a new cache directory".into(),
                );
            }
            db.execute_batch("CREATE TABLE IF NOT EXISTS epoch(id INTEGER PRIMARY KEY, version INTEGER NOT NULL);
                INSERT OR IGNORE INTO epoch VALUES(1,0);
                CREATE TABLE IF NOT EXISTS entries(
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    key BLOB UNIQUE NOT NULL, stamp INTEGER NOT NULL, age INTEGER NOT NULL,
                    lifetime INTEGER NOT NULL, headers BLOB NOT NULL, payload BLOB NOT NULL
                );")?;
            let (sender, mut receiver) = mpsc::channel::<Command>(32);
            let disabled = Arc::new(AtomicBool::new(false));
            let broken = disabled.clone();
            std::thread::Builder::new()
                .name("plainroute-cache".into())
                .spawn(move || {
                    while let Some(cmd) = receiver.blocking_recv() {
                        handle(&mut db, cmd, &broken);
                    }
                })?;
            let namespace = hash(&[
                b"plainroute-disk-v1",
                base.as_os_str().as_encoded_bytes(),
                input.as_bytes(),
            ]);
            Ok(Self {
                namespace,
                sender,
                disabled,
            })
        };
        setup().map_err(|e| format!("cache_disk {}: {e}", path.display()))
    }

    fn key(&self, key: &Key) -> Id {
        // JSON arrays delimit each variant and preserve header repetitions.
        let variant = serde_json::to_vec(&key.variants).expect("serializing byte vectors");
        hash(&[
            &self.namespace,
            &key.route.to_le_bytes(),
            &[key.https as u8],
            &key.local_port.unwrap_or_default().to_le_bytes(),
            format!("{:?}", key.version).as_bytes(),
            &key.host,
            &key.uri,
            &variant,
        ])
    }

    pub(super) async fn lookup(&self, key: &Key) -> Lookup {
        let (tx, rx) = oneshot::channel();
        if self.disabled.load(Ordering::Acquire)
            || self
                .sender
                .try_send(Command::Read(self.key(key), tx))
                .is_err()
        {
            return (None, BYPASS);
        }
        rx.await.unwrap_or((None, BYPASS))
    }

    pub(super) async fn current(&self, epoch: u64) -> bool {
        let (tx, rx) = oneshot::channel();
        !self.disabled.load(Ordering::Acquire)
            && self.sender.try_send(Command::Current(epoch, tx)).is_ok()
            && rx.await.unwrap_or(false)
    }

    pub(super) fn insert(&self, key: &Key, epoch: u64, entry: Entry, permit: OwnedSemaphorePermit) {
        if epoch != BYPASS {
            let _ = self.sender.try_send(Command::Write(
                self.key(key),
                epoch,
                Box::new(entry),
                permit,
            ));
        }
    }

    pub(super) async fn remove(&self, key: Option<&Key>, expected: Option<i64>) -> bool {
        let (tx, rx) = oneshot::channel();
        if self
            .sender
            .send(Command::Purge(key.map(|key| self.key(key)), expected, tx))
            .await
            .is_ok()
        {
            return rx.await.unwrap_or(false);
        }
        false
    }

    #[cfg(test)]
    pub(super) fn clear(&self) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        if self
            .sender
            .blocking_send(Command::Purge(None, None, tx))
            .is_ok()
            && rx.blocking_recv().unwrap_or(false)
        {
            Ok(())
        } else {
            Err("cache_disk purge failed".into())
        }
    }
}

fn handle(db: &mut Connection, cmd: Command, broken: &AtomicBool) {
    match cmd {
        Command::Read(id, tx) => {
            let result = if broken.load(Ordering::Acquire) {
                (None, BYPASS)
            } else {
                read(db, &id).unwrap_or((None, BYPASS))
            };
            let _ = tx.send(result);
        }
        Command::Current(epoch, tx) => {
            let _ = tx.send(!broken.load(Ordering::Acquire) && generation(db).ok() == Some(epoch));
        }
        Command::Write(id, epoch, entry, _permit) => {
            // A failed fill cannot invalidate a successful HTTP response.
            let _ = write(db, &id, epoch, *entry);
        }
        Command::Purge(id, expected, tx) => {
            let result = purge(db, id, expected);
            if result.is_err() {
                broken.store(true, Ordering::Release);
                eprintln!("plainroute: cache_disk invalidation failed, disk reads disabled");
            }
            let _ = tx.send(result.unwrap_or(false));
        }
    }
}

fn generation(db: &Connection) -> rusqlite::Result<u64> {
    db.query_row("SELECT version FROM epoch WHERE id=1", [], |row| row.get(0))
}

fn purge(db: &mut Connection, key: Option<Id>, expected: Option<i64>) -> rusqlite::Result<bool> {
    let tx = db.transaction()?;
    if let Some(key) = key {
        let deleted = tx.execute(
            "DELETE FROM entries WHERE key=?1 AND (?2 IS NULL OR rowid=?2)",
            params![key.as_slice(), expected],
        )?;
        if expected.is_some() && deleted == 0 {
            return Ok(false);
        }
    } else {
        tx.execute("DELETE FROM entries", [])?;
    }
    tx.execute("UPDATE epoch SET version=version+1 WHERE id=1", [])?;
    tx.commit()?;
    Ok(true)
}

fn millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn read(db: &Connection, id: &Id) -> rusqlite::Result<Lookup> {
    let epoch = generation(db)?;
    let sql = "SELECT stamp,age,lifetime,headers,payload,rowid FROM entries
               WHERE key=?1 AND length(headers)<=?2 AND length(payload)<=?3";
    let entry = db
        .query_row(
            sql,
            params![id.as_slice(), MAX_HEADERS * 5, MAX_BODY],
            |r| {
                let stamp = r.get(0)?;
                let age = r.get(1)?;
                let lifetime = r.get(2)?;
                let headers: Vec<u8> = r.get(3)?;
                let payload = r.get(4)?;
                let id = r.get(5)?;
                Ok(
                    decode(stamp, age, lifetime, &headers, payload).map(|mut entry| {
                        entry.disk_id = Some(id);
                        Arc::new(entry)
                    }),
                )
            },
        )
        .optional()?
        .flatten();
    Ok((entry, epoch))
}

fn decode(stamp: u64, age: u64, lifetime: u64, headers: &[u8], payload: Vec<u8>) -> Option<Entry> {
    let age = Duration::from_millis(age.checked_add(millis().checked_sub(stamp)?)?);
    let fields: Vec<(String, Vec<u8>)> = serde_json::from_slice(headers).ok()?;
    let mut response = ResponseHeader::build(200, None).ok()?;
    for (name, value) in fields {
        let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
        let value = HeaderValue::from_bytes(&value).ok()?;
        response.append_header(name, value).ok()?;
    }
    if payload.is_empty() || header_size(&response.headers) > MAX_HEADERS {
        return None;
    }
    response.set_content_length(payload.len()).ok()?;
    Some(Entry {
        disk_id: None,
        fresh: Freshness {
            age,
            lifetime: Duration::from_millis(lifetime),
            received: Instant::now(),
        },
        response,
        payload: Bytes::from(payload),
    })
}

fn write(db: &mut Connection, id: &Id, epoch: u64, entry: Entry) -> rusqlite::Result<()> {
    if entry.fresh.age().is_none() {
        return Ok(());
    }
    let fields: Vec<_> = entry
        .response
        .headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_bytes()))
        .collect();
    let headers = serde_json::to_vec(&fields).expect("serializing header bytes");
    let age = entry
        .fresh
        .age
        .saturating_add(entry.fresh.received.elapsed())
        .as_millis()
        .min(i64::MAX as u128) as i64;
    let lifetime = entry.fresh.lifetime.as_millis().min(i64::MAX as u128) as i64;
    let stamp = millis();
    // Insert and epoch check share one statement, even with overlapping reloads.
    // Bound the effort even when the filesystem itself has run out of space.
    for _ in 0..3 {
        let result = db.execute(
            "INSERT OR REPLACE INTO entries(key,stamp,age,lifetime,headers,payload)
            SELECT ?1,?2,?3,?4,?5,?6 WHERE (SELECT version FROM epoch WHERE id=1)=?7",
            params![
                id.as_slice(),
                stamp,
                age,
                lifetime,
                headers,
                entry.payload.as_ref(),
                epoch
            ],
        );
        match result {
            Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) => {
                let evict = "DELETE FROM entries WHERE rowid IN
                           (SELECT rowid FROM entries ORDER BY rowid LIMIT 8)";
                if db.execute(evict, [])? == 0 {
                    break;
                }
            }
            result => return result.map(|_| ()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Semaphore;

    fn key(n: u8) -> Key {
        Key {
            route: 1,
            https: false,
            local_port: Some(8080),
            version: http::Version::HTTP_11,
            host: b"example.test".to_vec(),
            uri: vec![b'/', n],
            variants: Default::default(),
            file: None,
        }
    }

    fn put(disk: &Disk, key: &Key, epoch: u64) {
        let response = ResponseHeader::build(200, None).unwrap();
        let entry = Entry {
            disk_id: None,
            response,
            fresh: Freshness::file(Duration::from_secs(60)),
            payload: Bytes::from(vec![b'x'; 400_000]),
        };
        let permit = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        disk.insert(key, epoch, entry, permit);
    }

    #[tokio::test]
    async fn database_budget_and_generation_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let cap = 1024 * 1024;
        let open = |input| Disk::open(dir.path(), cap, dir.path(), input).unwrap();
        let store = open("config A");
        let (empty, epoch) = store.lookup(&key(1)).await;
        assert!(empty.is_none());
        assert_eq!(epoch, 0);
        for n in 1..=4 {
            put(&store, &key(n), epoch);
            let hit = store.lookup(&key(n)).await.0.unwrap();
            assert_eq!(hit.payload.len(), 400_000);
            assert_eq!(hit.response.headers["content-length"], "400000");
        }
        assert!(store.lookup(&key(1)).await.0.is_none());
        let database = dir.path().join(".plainroute-cache.sqlite");
        assert!(std::fs::metadata(database).unwrap().len() <= cap as u64);
        let reopened = open("config A");
        assert!(reopened.lookup(&key(4)).await.0.is_some());
        assert!(open("config B").lookup(&key(4)).await.0.is_none());
        reopened.remove(None, None).await;
        // An older worker must not resurrect the row after another worker purges it.
        put(&store, &key(4), epoch);
        let (hit, next) = store.lookup(&key(4)).await;
        assert!(hit.is_none());
        assert_eq!(next, epoch + 1);
        assert!(!store.current(epoch).await);
    }
}
