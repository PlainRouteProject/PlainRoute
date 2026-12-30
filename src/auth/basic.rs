use super::{Decision, Denied};
use argon2::{Argon2, Params, PasswordHash, PasswordVerifier};
use base64::{Engine, engine::general_purpose::STANDARD};
use http::HeaderValue;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Semaphore;

static PASSWORD_JOBS: Semaphore = Semaphore::const_new(2);

pub(super) struct Users {
    hashes: HashMap<String, Arc<str>>,
    fallback: Arc<str>,
}

fn invalid() -> Denied {
    Denied::Challenge(HeaderValue::from_static(
        "Basic realm=\"Plainroute\", charset=\"UTF-8\"",
    ))
}

fn valid_hash(value: &str) -> bool {
    let Ok(hash) = PasswordHash::new(value) else {
        return false;
    };
    if hash.algorithm.as_str() != "argon2id"
        || hash.version != Some(19)
        || hash.hash.is_none_or(|h| h.len() < 16)
        || hash.salt.is_none_or(|v| {
            v.decode_b64(&mut [0u8; 64])
                .map_or(true, |decoded| decoded.len() < 8)
        })
    {
        return false;
    }
    let Ok(params) = Params::try_from(&hash) else {
        return false;
    };
    ["m", "t", "p"]
        .iter()
        .all(|n| hash.params.get_decimal(*n).is_some())
        && (8192..=65536).contains(&params.m_cost())
        && (2..=10).contains(&params.t_cost())
        && (1..=8).contains(&params.p_cost())
}

impl Users {
    pub(super) fn load(path: &Path) -> Result<Self, String> {
        let data = crate::expand::Reader::default()
            .read(path)
            .map_err(|_| "cannot read auth basic password file")?;
        let mut hashes = HashMap::new();
        for (i, line) in data.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let fail = || {
                format!(
                    "auth basic password file line {}: expected a unique user and Argon2id hash",
                    i + 1
                )
            };
            let (user, hash) = line.split_once(':').ok_or_else(fail)?;
            if user.is_empty()
                || user.len() > 255
                || user.chars().any(|c| c.is_control() || c.is_whitespace())
                || !valid_hash(hash)
                || hashes
                    .insert(user.to_owned(), Arc::<str>::from(hash))
                    .is_some()
            {
                return Err(fail());
            }
        }
        let fallback = hashes
            .values()
            .next()
            .cloned()
            .ok_or("auth basic password file is empty")?;
        Ok(Self { hashes, fallback })
    }

    pub(super) async fn verify(&self, encoded: Option<&str>) -> Decision {
        let bytes = STANDARD
            .decode(encoded.ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
        let (name, password) = std::str::from_utf8(&bytes)
            .ok()
            .and_then(|v| v.split_once(':'))
            .ok_or_else(invalid)?;
        if password.is_empty() || name.len() > 255 {
            return Err(invalid());
        }
        let entry = self.hashes.get(name);
        let known = entry.is_some();
        let hash = entry.unwrap_or(&self.fallback).clone();
        let password = password.to_owned();
        // Keep memory-hard jobs off the worker reactor and bound them across sites
        // and reloads. Dropping the request must not release a running job's permit.
        let permit = PASSWORD_JOBS
            .try_acquire()
            .map_err(|_| Denied::Unavailable)?;
        let verified = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            PasswordHash::new(&hash).is_ok_and(|v| {
                Argon2::default()
                    .verify_password(password.as_bytes(), &v)
                    .is_ok()
            })
        })
        .await
        .map_err(|_| Denied::Unavailable)?;
        if known && verified {
            Ok(())
        } else {
            Err(invalid())
        }
    }
}
