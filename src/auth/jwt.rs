use super::{Decision, Denied, Endpoint};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use http::HeaderValue;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const MAX_JWKS: usize = 1024 * 1024;
const TTL: Duration = Duration::from_secs(300);
const REFRESH_DELAY: Duration = Duration::from_secs(15);
type Keys = HashMap<String, Arc<Key>>;

struct Key {
    algorithm: Algorithm,
    verifier: DecodingKey,
}

fn field<'a>(item: &'a Value, name: &str) -> Result<&'a str, &'static str> {
    item[name]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or("missing JWKS key field")
}

fn parse_keys(data: &[u8]) -> Result<Keys, &'static str> {
    if data.len() > MAX_JWKS {
        return Err("JWKS exceeds 1 MiB");
    }
    let value: Value = serde_json::from_slice(data).map_err(|_| "invalid JWKS JSON")?;
    let list = value["keys"].as_array().ok_or("expected JWKS keys array")?;
    let mut keys = HashMap::new();
    for item in list {
        if item.get("use").is_some_and(|v| v != "sig")
            || item.get("key_ops").is_some_and(|v| {
                !v.as_array()
                    .is_some_and(|ops| ops.iter().any(|op| op == "verify"))
            })
        {
            continue;
        }
        // Pin each public key to a single algorithm. Never accept a key or URL
        // supplied in a bearer token, even when it declares a recognized kid.
        let (algorithm, label) = match (item["kty"].as_str(), item["crv"].as_str()) {
            (Some("RSA"), _) => (Algorithm::RS256, "RS256"),
            (Some("EC"), Some("P-256")) => (Algorithm::ES256, "ES256"),
            (Some("OKP"), Some("Ed25519")) => (Algorithm::EdDSA, "EdDSA"),
            _ => continue,
        };
        if item.get("alg").is_some_and(|alg| alg != label) {
            continue;
        }
        let kid = field(item, "kid")?;
        if kid.len() > 256 || item.get("d").is_some() {
            return Err("expected public verification keys with short kid");
        }
        let verify_size =
            |key: &str, sizes: std::ops::RangeInclusive<usize>| -> Result<(), &'static str> {
                if URL_SAFE_NO_PAD
                    .decode(field(item, key)?)
                    .is_ok_and(|v| sizes.contains(&v.len()))
                {
                    Ok(())
                } else {
                    Err("invalid JWKS public key length")
                }
            };
        let verifier = match algorithm {
            Algorithm::RS256 => {
                let n = URL_SAFE_NO_PAD
                    .decode(field(item, "n")?)
                    .map_err(|_| "invalid RSA modulus")?;
                let e = URL_SAFE_NO_PAD
                    .decode(field(item, "e")?)
                    .map_err(|_| "invalid RSA exponent")?;
                if !(256..=512).contains(&n.len())
                    || n[0] == 0
                    || n.len() == 256 && n[0] < 128
                    || n[n.len() - 1] & 1 == 0
                    || !(1..=4).contains(&e.len())
                    || e[0] == 0
                    || e[e.len() - 1] & 1 == 0
                    || e == [1]
                {
                    return Err("invalid RSA public key");
                }
                Ok(DecodingKey::from_rsa_raw_components(&n, &e))
            }
            Algorithm::ES256 => {
                verify_size("x", 32..=32)?;
                verify_size("y", 32..=32)?;
                DecodingKey::from_ec_components(field(item, "x")?, field(item, "y")?)
            }
            Algorithm::EdDSA => {
                verify_size("x", 32..=32)?;
                DecodingKey::from_ed_components(field(item, "x")?)
            }
            _ => return Err("unsupported JWKS algorithm"),
        }
        .map_err(|_| "invalid verification key")?;
        // Ask the configured library to import the actual point now so a
        // malformed rotation cannot replace working EC keys on reload.
        (jsonwebtoken::crypto::rust_crypto::DEFAULT_PROVIDER.verifier_factory)(
            &algorithm, &verifier,
        )
        .map_err(|_| "invalid verification key")?;
        if keys
            .insert(
                kid.into(),
                Arc::new(Key {
                    algorithm,
                    verifier,
                }),
            )
            .is_some()
        {
            return Err("duplicate JWKS key id");
        }
    }
    if keys.is_empty() {
        return Err("expected at least one RS256, ES256 or EdDSA verification key");
    }
    Ok(keys)
}

#[derive(Default)]
struct State {
    keys: Keys,
    updated: Option<Instant>,
    attempted: Option<Instant>,
}

enum Source {
    Local(Keys),
    Remote(Endpoint, Mutex<State>),
}

fn invalid() -> Denied {
    Denied::Challenge(HeaderValue::from_static("Bearer"))
}

async fn fetch(endpoint: &Endpoint) -> Result<Keys, Denied> {
    let mut response = endpoint
        .client
        .get(endpoint.url.clone())
        .send()
        .await
        .map_err(|_| Denied::Unavailable)?;
    if response.status() != http::StatusCode::OK
        || response
            .content_length()
            .is_some_and(|n| n > MAX_JWKS as u64)
    {
        return Err(Denied::Unavailable);
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Denied::Unavailable)? {
        if chunk.len() > MAX_JWKS - data.len() {
            return Err(Denied::Unavailable);
        }
        data.extend_from_slice(&chunk);
    }
    parse_keys(&data).map_err(|_| Denied::Unavailable)
}

impl Source {
    async fn lookup(&self, kid: &str) -> Result<Arc<Key>, Denied> {
        match self {
            Self::Local(keys) => keys.get(kid).cloned().ok_or_else(invalid),
            Self::Remote(endpoint, cache) => {
                // Single flight across workers. An unknown kid may prompt an
                // early refresh, at most once per backoff interval.
                let mut state = cache.lock().await;
                let fresh = state.updated.is_some_and(|time| time.elapsed() < TTL);
                if fresh && let Some(key) = state.keys.get(kid) {
                    return Ok(key.clone());
                }
                if state
                    .attempted
                    .is_some_and(|time| time.elapsed() < REFRESH_DELAY)
                {
                    return Err(if fresh {
                        invalid()
                    } else {
                        Denied::Unavailable
                    });
                }
                state.attempted = Some(Instant::now());
                state.keys = fetch(endpoint).await?;
                state.updated = Some(Instant::now());
                state.keys.get(kid).cloned().ok_or_else(invalid)
            }
        }
    }
}

pub(super) struct Verifier {
    keys: Source,
    issuer: String,
    audience: String,
}

impl Verifier {
    pub(super) fn new(
        source: &str,
        dir: &Path,
        issuer: &str,
        audience: &str,
    ) -> Result<Self, String> {
        let keys = if source.contains("://") {
            Source::Remote(Endpoint::new(source)?, Mutex::default())
        } else {
            let text = crate::expand::Reader::default()
                .read(&dir.join(source))
                .map_err(|_| "cannot read local JWKS file")?;
            Source::Local(parse_keys(text.as_bytes())?)
        };
        Ok(Self {
            keys,
            issuer: issuer.to_owned(),
            audience: audience.to_owned(),
        })
    }

    pub(super) async fn verify(&self, token: Option<&str>) -> Decision {
        let token = token.ok_or_else(invalid)?;
        let header = decode_header(token).map_err(|_| invalid())?;
        let kid = header
            .kid
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .ok_or_else(invalid)?;
        if header.crit.is_some()
            || !matches!(
                header.alg,
                Algorithm::RS256 | Algorithm::ES256 | Algorithm::EdDSA
            )
        {
            return Err(invalid());
        }
        let key = self.keys.lookup(&kid).await?;
        if header.alg != key.algorithm {
            return Err(invalid());
        }
        let mut policy = Validation::new(key.algorithm);
        policy.set_required_spec_claims(&["exp", "iss", "aud"]);
        policy.set_issuer(&[&self.issuer]);
        policy.set_audience(&[&self.audience]);
        policy.leeway = 0;
        policy.validate_nbf = true;
        let claims = decode::<Value>(token, &key.verifier, &policy)
            .map_err(|_| invalid())?
            .claims;
        if claims["iss"].as_str() != Some(self.issuer.as_str())
            || claims["exp"]
                .as_u64()
                .is_none_or(|exp| exp <= jsonwebtoken::get_current_timestamp())
            || claims.get("nbf").is_some_and(|v| v.as_u64().is_none())
        {
            return Err(invalid());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refuses_ambiguous_or_inappropriate_keys() {
        let pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let key = serde_json::json!({
            "alg":"EdDSA", "kty":"OKP", "crv":"Ed25519", "kid":"test",
            "x":URL_SAFE_NO_PAD.encode(pair.public_key_raw())
        });
        let set = |keys: Vec<Value>| serde_json::to_vec(&serde_json::json!({"keys":keys})).unwrap();
        assert!(parse_keys(&set(vec![key.clone()])).is_ok());
        assert!(parse_keys(&set(vec![key.clone(), key.clone()])).is_err());
        for (field, val) in [
            ("use", "enc"),
            ("crv", "P-256"),
            ("alg", "HS256"),
            ("d", "private"),
            ("kid", ""),
        ] {
            let mut k = key.clone();
            k[field] = Value::from(val);
            assert!(parse_keys(&set(vec![k])).is_err());
        }
    }
}
