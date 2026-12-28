use std::io::{self, Write};

use bytes::Bytes;
use http::{HeaderMap, Version};
use pingora::http::ResponseHeader;
use pingora::prelude::*;

use super::cache::directive;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Coding {
    Gzip,
    Brotli,
}

impl Coding {
    pub(super) fn parse(text: &str) -> Option<Self> {
        match text {
            "gzip" => Some(Self::Gzip),
            "brotli" => Some(Self::Brotli),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Gzip => "gzip",
            Self::Brotli => "br",
        }
    }
}

// Order in the config breaks ties. Explicit codings override a wildcard,
// including a q=0 exclusion. Parse qvalues as integer thousandths.
fn quality(raw: &str) -> Option<u16> {
    let (whole, digits) = raw.trim().split_once('.').unwrap_or((raw.trim(), ""));
    if digits.len() > 3 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let fraction = digits.bytes().fold(0, |n, b| n * 10 + u16::from(b - b'0'));
    match whole {
        "0" => Some(fraction * 10_u16.pow(3 - digits.len() as u32)),
        "1" if fraction == 0 => Some(1000),
        _ => None,
    }
}

fn negotiate(headers: &HeaderMap, choices: &[Coding]) -> Option<Coding> {
    let mut wildcard = None;
    let mut identity = 0;
    let mut offers = [None; 2];
    for line in headers.get_all("accept-encoding") {
        for token in line.to_str().ok()?.split(',') {
            let (name, weight) = match token.split_once(';') {
                Some((name, params)) => {
                    let weight = params
                        .split_once('=')
                        .filter(|(k, _)| k.trim().eq_ignore_ascii_case("q"))
                        .and_then(|(_, v)| quality(v))
                        .unwrap_or(0);
                    (name.trim(), weight)
                }
                None => (token.trim(), 1000),
            };
            if name == "*" {
                wildcard = Some(weight);
            } else if name.eq_ignore_ascii_case("identity") {
                identity = weight;
            } else if let Some(idx) = choices
                .iter()
                .position(|c| name.eq_ignore_ascii_case(c.name()))
            {
                offers[idx] = Some(weight);
            }
        }
    }
    let mut best = None;
    let mut score = 0;
    for (&coding, offered) in choices.iter().zip(offers) {
        let q = offered.or(wildcard).unwrap_or(0);
        if q > score && q >= identity {
            best = Some(coding);
            score = q;
        }
    }
    best
}

#[derive(Default)]
pub(super) struct Negotiation {
    enabled: bool,
    choice: Option<Coding>,
    version: Option<Version>,
    head: bool,
}

impl Negotiation {
    pub(super) fn new(
        headers: &HeaderMap,
        version: Version,
        head: bool,
        choices: &[Coding],
    ) -> Self {
        Self {
            enabled: !choices.is_empty()
                && version != Version::HTTP_10
                && !directive(headers, "no-transform"),
            choice: negotiate(headers, choices),
            version: Some(version),
            head,
        }
    }

    pub(super) fn apply(&self, resp: &mut ResponseHeader, length: u64) -> Result<Option<Encoder>> {
        let headers = &resp.headers;
        if !self.enabled
            || length < 256
            || !compressible(headers)
            || headers.contains_key("content-encoding")
            || headers.contains_key("content-digest")
            || headers.contains_key("repr-digest")
            || headers.contains_key("digest")
            || directive(headers, "no-transform")
        {
            return Ok(None);
        }

        if !headers
            .get_all("vary")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .any(|v| v.trim().eq_ignore_ascii_case("accept-encoding") || v.trim() == "*")
        {
            resp.append_header("Vary", "Accept-Encoding")?;
        }
        let Some(coding) = self.choice else {
            return Ok(None);
        };
        resp.insert_header("Content-Encoding", coding.name())?;
        for key in ["content-length", "content-md5", "accept-ranges", "etag"] {
            resp.remove_header(key);
        }
        if self.head {
            return Ok(None);
        }
        if self.version == Some(Version::HTTP_11) {
            resp.insert_header("Transfer-Encoding", "chunked")?;
        }
        Ok(Some(Encoder::new(coding)))
    }
}

fn compressible(headers: &HeaderMap) -> bool {
    let Some(value) = headers.get("content-type").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let mime = value
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    mime.starts_with("text/") && mime != "text/event-stream"
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
        || matches!(
            mime.as_str(),
            "application/json" | "application/xml" | "application/javascript" | "application/wasm"
        )
}

// Keep only the compressor and the current output chunk. Finishing Brotli
// (into_inner) writes the final stream marker; a flush alone does not.
pub(super) enum Encoder {
    Gzip(flate2::write::GzEncoder<Vec<u8>>),
    Brotli(Box<brotli::CompressorWriter<Vec<u8>>>),
}

impl Encoder {
    fn new(coding: Coding) -> Self {
        match coding {
            Coding::Gzip => Self::Gzip(flate2::write::GzEncoder::new(
                Vec::new(),
                flate2::Compression::fast(),
            )),
            Coding::Brotli => Self::Brotli(Box::new(brotli::CompressorWriter::new(
                Vec::new(),
                4096,
                4,
                19,
            ))),
        }
    }

    pub(super) fn chunk(self, data: &[u8], end: bool) -> io::Result<(Option<Self>, Bytes)> {
        match self {
            Self::Gzip(mut gzip) => {
                gzip.write_all(data)?;
                if end {
                    return Ok((None, gzip.finish()?.into()));
                }
                let result = std::mem::take(gzip.get_mut());
                Ok((Some(Self::Gzip(gzip)), result.into()))
            }
            Self::Brotli(mut br) => {
                br.write_all(data)?;
                if end {
                    return Ok((None, br.into_inner().into()));
                }
                let result = std::mem::take(br.get_mut());
                Ok((Some(Self::Brotli(br)), result.into()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coding_selection_honors_weights_aliases_and_exclusions() {
        let choices = [Coding::Gzip, Coding::Brotli];
        for (offers, expected) in [
            ("gzip;q=1.000, br;q=0.5", Some(Coding::Gzip)),
            ("*;q=1, GZIP;q=0", Some(Coding::Brotli)),
            ("br;q=1, gzip;q=1", Some(Coding::Gzip)),
            ("gzip;q=0.1, identity;q=0.5", None),
            ("br;q=0, gzip;q=1.5", None),
            ("*", Some(Coding::Gzip)),
            ("", None),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("accept-encoding", offers.parse().unwrap());
            assert_eq!(negotiate(&headers, &choices), expected, "{offers}");
        }
    }
}
