use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use http::{HeaderMap, Version};
use lru::LruCache;
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::prelude::*;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const MAX_ENTRIES: usize = 1024;
const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_BODY: usize = 1024 * 1024;
const MAX_HEADERS: usize = 16 * 1024;
const VARY: [&str; 4] = ["accept-encoding", "accept", "accept-language", "origin"];

pub(super) fn directive(headers: &HeaderMap, name: &str) -> bool {
    headers.get_all("cache-control").iter().any(|value| {
        value.to_str().map_or(true, |v| {
            v.split(',').any(|item| {
                let field = item.split_once('=').map_or(item, |(key, _)| key);
                field.trim().eq_ignore_ascii_case(name)
            })
        })
    })
}

pub(super) fn sensitive(headers: &HeaderMap) -> bool {
    ["authorization", "proxy-authorization", "cookie"]
        .iter()
        .any(|k| headers.contains_key(*k))
}

fn seconds(raw: &str) -> Option<Duration> {
    let v = raw.trim();
    let value = v
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(v);
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().map(Duration::from_secs)
}

fn date(headers: &HeaderMap, name: &str) -> Option<SystemTime> {
    httpdate::parse_http_date(headers.get(name)?.to_str().ok()?).ok()
}

#[derive(Clone, Debug)]
pub(super) struct Freshness {
    age: Duration,
    lifetime: Duration,
    received: Instant,
}

impl Freshness {
    pub(super) fn file(ttl: Duration) -> Self {
        Self {
            age: Duration::ZERO,
            lifetime: ttl,
            received: Instant::now(),
        }
    }

    pub(super) fn upstream(headers: &HeaderMap, ttl: Duration) -> Option<Self> {
        if [
            "set-cookie",
            "content-range",
            "trailer",
            "upgrade",
            "transfer-encoding",
            "www-authenticate",
        ]
        .iter()
        .any(|k| headers.contains_key(*k))
        {
            return None;
        }
        // Unrecognized dimensions cannot safely share one cache entry.
        if headers.get_all("vary").iter().any(|line| {
            line.to_str().map_or(true, |v| {
                v.split(',')
                    .any(|field| !VARY.iter().any(|k| field.trim().eq_ignore_ascii_case(k)))
            })
        }) {
            return None;
        }
        let (mut public, mut shared, mut max) = (false, None, None);
        for value in headers.get_all("cache-control") {
            for part in value.to_str().ok()?.split(',') {
                let (name, raw) = part.trim().split_once('=').unwrap_or((part.trim(), ""));
                match name.trim().to_ascii_lowercase().as_str() {
                    "private" | "no-store" | "no-cache" => return None,
                    "public" => public = true,
                    "max-age" if max.is_none() => max = Some(seconds(raw)?),
                    "s-maxage" if shared.is_none() => shared = Some(seconds(raw)?),
                    "max-age" | "s-maxage" => return None,
                    _ => {}
                }
            }
        }
        let now = SystemTime::now();
        let base = if headers.contains_key("date") {
            date(headers, "date")?
        } else {
            now
        };
        let current = if let Some(value) = headers.get("age") {
            seconds(value.to_str().ok()?)?
        } else {
            Duration::ZERO
        };
        let age = current.max(now.duration_since(base).unwrap_or_default());
        let lifetime = if let Some(duration) = shared.or(max) {
            duration
        } else if headers.contains_key("expires") {
            date(headers, "expires")?.duration_since(base).ok()?
        } else if public {
            ttl
        } else {
            // An unmarked backend response might contain personalized data.
            return None;
        };
        let lifetime = lifetime.min(ttl);
        (age < lifetime).then(|| Self {
            age,
            lifetime,
            received: Instant::now(),
        })
    }

    fn age(&self) -> Option<u64> {
        let age = self.age.checked_add(self.received.elapsed())?;
        (age < self.lifetime).then_some(age.as_secs())
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) struct FileVersion {
    pub mtime: SystemTime,
    pub length: u64,
    pub index: Option<usize>,
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) struct Key {
    https: bool,
    local_port: Option<u16>,
    version: Version,
    host: Vec<u8>,
    uri: Vec<u8>,
    variants: [Vec<Vec<u8>>; 4],
    file: Option<FileVersion>,
}

impl Key {
    pub(super) fn new(
        req: &RequestHeader,
        https: bool,
        local_port: Option<u16>,
        file: Option<FileVersion>,
    ) -> Option<Self> {
        let headers = &req.headers;
        // Use the effective wire target including the query. A display-form
        // URI may lose information from an absolute or non-UTF8 target.
        let uri = req.raw_path();
        if sensitive(headers)
            || headers.keys().any(|name| name.as_str().starts_with("if-"))
            || uri.len() > MAX_HEADERS
            || header_size(headers) > MAX_HEADERS
        {
            return None;
        }
        let host = headers
            .get("host")
            .map(|v| v.as_bytes())
            .or_else(|| req.uri.authority().map(|a| a.as_str().as_bytes()))?;
        Some(Self {
            https,
            local_port,
            version: req.version,
            host: host.to_vec(),
            uri: uri.to_vec(),
            variants: VARY.map(|key| {
                headers
                    .get_all(key)
                    .iter()
                    .map(|v| v.as_bytes().to_vec())
                    .collect()
            }),
            file,
        })
    }

    fn size(&self) -> usize {
        self.uri.len()
            + self.host.len()
            + self
                .variants
                .iter()
                .flatten()
                .map(|value| value.len() + std::mem::size_of::<Vec<u8>>())
                .sum::<usize>()
    }
}

fn header_size(headers: &HeaderMap) -> usize {
    headers
        .iter()
        .map(|(key, value)| key.as_str().len() + value.as_bytes().len() + 32)
        .sum()
}

struct Entry {
    response: ResponseHeader,
    payload: Bytes,
    fresh: Freshness,
}

impl Entry {
    fn size(&self) -> usize {
        self.payload.len() + header_size(&self.response.headers)
    }
}

#[derive(Debug)]
struct Store {
    entries: LruCache<Key, Arc<Entry>>,
    used: usize,
    generation: u64,
}

impl Store {
    fn insert(&mut self, key: Key, entry: Entry) {
        if let Some(old) = self.entries.pop(&key) {
            self.used -= old.size() + key.size();
        }
        let size = entry.size() + key.size();
        while self.used + size > MAX_BYTES || self.entries.len() >= MAX_ENTRIES {
            let Some((old_key, old)) = self.entries.pop_lru() else {
                return;
            };
            self.used -= old.size() + old_key.size();
        }
        self.used += size;
        self.entries.put(key, Arc::new(entry));
    }
}

#[derive(Debug)]
pub(super) struct Cache {
    pub ttl: Duration,
    store: Mutex<Store>,
    captures: Arc<Semaphore>,
}

impl Cache {
    pub(super) fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            captures: Arc::new(Semaphore::new(MAX_BYTES / MAX_BODY)),
            store: Mutex::new(Store {
                entries: LruCache::unbounded(),
                used: 0,
                generation: 0,
            }),
        }
    }

    pub(super) fn clear(&self) {
        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        store.entries.clear();
        store.used = 0;
        store.generation = store.generation.wrapping_add(1);
    }

    pub(super) fn discard(&self, key: &Key) {
        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = store.entries.pop(key) {
            store.used -= old.size() + key.size();
        }
        store.generation = store.generation.wrapping_add(1);
    }

    pub(super) async fn lookup(
        self: &Arc<Self>,
        key: Key,
        session: &mut Session,
        config: &super::Content,
    ) -> Result<Option<Miss>> {
        let (entry, generation) = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            (store.entries.get(&key).cloned(), store.generation)
        };
        if let Some(entry) = entry
            && let Some(age) = entry.fresh.age()
        {
            let mut response = entry.response.clone();
            response.insert_header("Age", age.to_string())?;
            crate::http3::advertise(config, session, &mut response)?;
            session
                .write_response_header(Box::new(response), entry.payload.is_empty())
                .await?;
            if !entry.payload.is_empty() {
                session
                    .write_response_body(Some(entry.payload.clone()), true)
                    .await?;
            }
            return Ok(None);
        }
        Ok(Some(Miss {
            cache: Arc::clone(self),
            key,
            generation,
        }))
    }
}

pub(super) struct Miss {
    pub cache: Arc<Cache>,
    key: Key,
    generation: u64,
}

impl Miss {
    pub(super) fn capture(
        self,
        response: &ResponseHeader,
        fresh: Freshness,
        len: u64,
    ) -> Option<Capture> {
        if len > MAX_BODY as u64 || header_size(&response.headers) > MAX_HEADERS {
            return None;
        }
        for value in response.headers.get_all("connection") {
            for key in value.to_str().ok()?.split(',').map(str::trim) {
                if !key.eq_ignore_ascii_case("keep-alive") && !key.eq_ignore_ascii_case("close") {
                    return None;
                }
            }
        }
        // Filling the cache must never stall unrelated clients. Limit
        // concurrent captures independently from completed cache entries.
        let permit = self.cache.captures.clone().try_acquire_owned().ok()?;
        let mut response = response.clone();
        for name in [
            "age",
            "connection",
            "keep-alive",
            "proxy-connection",
            "transfer-encoding",
            "te",
            "content-length",
        ] {
            response.remove_header(name);
        }
        response.set_version(Version::HTTP_11);
        Some(Capture {
            _permit: permit,
            miss: self,
            response,
            fresh,
            data: Vec::new(),
        })
    }
}

pub(super) struct Capture {
    _permit: OwnedSemaphorePermit,
    miss: Miss,
    response: ResponseHeader,
    fresh: Freshness,
    data: Vec<u8>,
}

impl Capture {
    pub(super) fn append(&mut self, data: &[u8]) -> bool {
        if self.data.len() + data.len() > MAX_BODY {
            return false;
        }
        self.data.extend_from_slice(data);
        true
    }

    pub(super) fn commit(mut self) {
        if self.fresh.age().is_none() || self.response.set_content_length(self.data.len()).is_err()
        {
            return;
        }
        let mut store = self
            .miss
            .cache
            .store
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Never repopulate the cache with an in-flight read after a write.
        if store.generation == self.miss.generation {
            store.insert(
                self.miss.key,
                Entry {
                    response: self.response,
                    payload: self.data.into_boxed_slice().into(),
                    fresh: self.fresh,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TTL: Duration = Duration::from_secs(60);

    #[test]
    fn shared_freshness_accounts_for_age_and_expires() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "cache-control",
            "max-age=90, s-maxage=\"30\"".parse().unwrap(),
        );
        headers.insert("age", "20".parse().unwrap());
        let mut fresh = Freshness::upstream(&headers, TTL).unwrap();
        assert_eq!(fresh.lifetime, Duration::from_secs(30));
        fresh.received -= Duration::from_secs(10);
        assert_eq!(fresh.age(), None);
        headers.remove("age");
        headers.insert("cache-control", "max-age=300".parse().unwrap());
        assert_eq!(Freshness::upstream(&headers, TTL).unwrap().lifetime, TTL);
        headers.append("cache-control", "max-age=2".parse().unwrap());
        assert!(Freshness::upstream(&headers, TTL).is_none());
        headers.remove("cache-control");
        headers.insert("expires", "Sun, 06 Nov 1994 08:49:37 GMT".parse().unwrap());
        assert!(Freshness::upstream(&headers, TTL).is_none());
        let expires = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(300));
        headers.insert("expires", expires.parse().unwrap());
        assert_eq!(Freshness::upstream(&headers, TTL).unwrap().lifetime, TTL);
    }

    fn key(i: usize) -> Key {
        let mut req = RequestHeader::build("GET", format!("/{i}").as_bytes(), None).unwrap();
        req.insert_header("Host", "example.test").unwrap();
        Key::new(&req, false, None, None).unwrap()
    }

    #[test]
    fn lru_respects_byte_and_entry_limits() {
        let cache = Cache::new(TTL);
        let mut store = cache.store.lock().unwrap();
        let insert = |store: &mut Store, index, data| {
            store.insert(
                key(index),
                Entry {
                    response: ResponseHeader::build(200, None).unwrap(),
                    fresh: Freshness::file(TTL),
                    payload: data,
                },
            );
        };
        for i in 0..MAX_ENTRIES {
            insert(&mut store, i, Bytes::new());
        }
        assert!(store.entries.get(&key(0)).is_some());
        insert(&mut store, MAX_ENTRIES, Bytes::new());
        assert_eq!(store.entries.len(), MAX_ENTRIES);
        assert!(store.entries.contains(&key(0)));
        assert!(!store.entries.contains(&key(1)));
        let payload = Bytes::from(vec![0; MAX_BODY]);
        for i in 0..=MAX_BYTES / MAX_BODY {
            insert(&mut store, i, payload.clone());
            assert!(store.used <= MAX_BYTES);
        }
        assert!(!store.entries.contains(&key(0)));
        assert!(store.entries.contains(&key(MAX_BYTES / MAX_BODY)));
    }

    #[test]
    fn oversized_and_invalidated_captures_are_discarded() {
        let cache = Arc::new(Cache::new(TTL));
        let capture = |size| {
            let miss = Miss {
                key: key(0),
                cache: cache.clone(),
                generation: 0,
            };
            miss.capture(
                &ResponseHeader::build(200, None).unwrap(),
                Freshness::file(TTL),
                size,
            )
        };
        assert!(capture((MAX_BODY + 1) as u64).is_none());
        let mut in_flight = capture(2).unwrap();
        let held: Vec<_> = (0..64).filter_map(|_| capture(2)).collect();
        assert_eq!(held.len(), 15);
        drop(held);
        assert!(capture(2).is_some());
        assert!(in_flight.append(b"ok"));
        cache.clear();
        in_flight.commit();
        assert!(cache.store.lock().unwrap().entries.is_empty());
    }
}
