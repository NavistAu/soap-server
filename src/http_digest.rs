//! HTTP Digest Access Authentication (RFC 2617 / RFC 7616) for SOAP & ONVIF endpoints.
//!
//! Supports `MD5`, `MD5-sess`, `SHA-256`, and `SHA-256-sess` algorithms with `qop="auth"`
//! (and RFC 2069 legacy mode when `qop` is omitted), nonce TTL enforcement, and `nc`
//! replay protection. Uses zero external crypto crates (pure-Rust RFC 1321 MD5 and
//! FIPS 180-4 SHA-256) and constant-time digest comparison via `subtle`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use subtle::ConstantTimeEq;

/// Default server nonce lifetime (5 minutes).
const DEFAULT_NONCE_TTL: Duration = Duration::from_secs(300);
/// Maximum number of active nonces tracked in memory.
const MAX_ACTIVE_NONCES: usize = 4096;

/// Parsed fields from an HTTP `Authorization: Digest ...` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestCredentials {
    pub username: String,
    pub realm: String,
    pub nonce: String,
    pub uri: String,
    pub response: String,
    pub algorithm: String,
    pub qop: Option<String>,
    pub nc: Option<String>,
    pub cnonce: Option<String>,
    pub opaque: Option<String>,
}

/// Failure details from HTTP Digest validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DigestFailure {
    /// True when the client used an expired/unknown nonce and should retry silently.
    pub stale: bool,
}

#[derive(Debug)]
struct NonceEntry {
    issued_at: Instant,
    last_nc: u32,
}

/// Server-side nonce issuer and replay tracker for HTTP Digest authentication.
#[derive(Debug)]
pub struct HttpDigestNonceStore {
    secret: [u8; 32],
    counter: AtomicU64,
    ttl: Duration,
    entries: HashMap<String, NonceEntry>,
}

impl Default for HttpDigestNonceStore {
    fn default() -> Self {
        Self::new(DEFAULT_NONCE_TTL)
    }
}

impl HttpDigestNonceStore {
    pub fn new(ttl: Duration) -> Self {
        // Derive a process-unique secret from wall-clock nanos, monotonic instant, and stack address.
        let now_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut seed = Vec::with_capacity(48);
        seed.extend_from_slice(&now_nanos.to_le_bytes());
        seed.extend_from_slice(&(std::process::id()).to_le_bytes());
        let addr = (&seed as *const Vec<u8>) as usize;
        seed.extend_from_slice(&addr.to_le_bytes());
        let secret = sha256_bytes(&seed);

        Self {
            secret,
            counter: AtomicU64::new(1),
            ttl,
            entries: HashMap::new(),
        }
    }

    /// Issue a fresh, unpredictable hex-encoded nonce and record it in the store.
    pub fn issue_nonce(&mut self) -> String {
        let now = Instant::now();
        self.evict_expired(now);
        if self.entries.len() >= MAX_ACTIVE_NONCES {
            // Evict oldest entry if at capacity.
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.issued_at)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest);
            }
        }

        let seq = self.counter.fetch_add(1, Ordering::Relaxed);
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut buf = Vec::with_capacity(56);
        buf.extend_from_slice(&self.secret);
        buf.extend_from_slice(&seq.to_le_bytes());
        buf.extend_from_slice(&ts.to_le_bytes());
        let nonce = hex_encode(&sha256_bytes(&buf)[..16]);

        self.entries.insert(
            nonce.clone(),
            NonceEntry {
                issued_at: now,
                last_nc: 0,
            },
        );
        nonce
    }

    /// Check that `nonce` was issued by this server and is still fresh, and enforce
    /// strictly increasing `nc` when `qop` is used.
    fn check_and_update(&mut self, nonce: &str, nc_val: Option<u32>) -> Result<(), DigestFailure> {
        let now = Instant::now();
        self.evict_expired(now);

        let Some(entry) = self.entries.get_mut(nonce) else {
            return Err(DigestFailure { stale: true });
        };

        if now.duration_since(entry.issued_at) > self.ttl {
            self.entries.remove(nonce);
            return Err(DigestFailure { stale: true });
        }

        if let Some(nc) = nc_val {
            if nc == 0 || nc <= entry.last_nc {
                return Err(DigestFailure { stale: true });
            }
            entry.last_nc = nc;
        }
        Ok(())
    }

    fn evict_expired(&mut self, now: Instant) {
        let ttl = self.ttl;
        self.entries
            .retain(|_, entry| now.duration_since(entry.issued_at) <= ttl);
    }
}

/// Format an RFC 2617 / RFC 7616 `WWW-Authenticate` header value.
pub fn www_authenticate_header(realm: &str, nonce: &str, stale: bool) -> String {
    let escaped_realm = realm.replace('\\', "\\\\").replace('"', "\\\"");
    let stale_part = if stale { ", stale=true" } else { "" };
    format!(
        "Digest realm=\"{escaped_realm}\", qop=\"auth\", nonce=\"{nonce}\", algorithm=MD5{stale_part}"
    )
}

/// Parse an HTTP `Authorization: Digest ...` header value.
pub fn parse_digest_authorization(header: &str) -> Option<DigestCredentials> {
    let trimmed = header.trim();
    if trimmed.len() < 7 || !trimmed[..6].eq_ignore_ascii_case("digest") {
        return None;
    }
    let rest = trimmed[6..].trim_start();
    if rest.is_empty() {
        return None;
    }

    let mut params: HashMap<String, String> = HashMap::new();
    let bytes = rest.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t' || bytes[i] == b',') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            return None;
        }
        let key = rest[key_start..i].trim().to_ascii_lowercase();
        i += 1; // skip '='

        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
            i += 1;
        }

        let value = if i < bytes.len() && bytes[i] == b'"' {
            i += 1; // skip opening quote
            let mut val = String::new();
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    val.push(bytes[i + 1] as char);
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    closed = true;
                    break;
                } else {
                    // Advance by full UTF-8 char
                    let ch = rest[i..].chars().next()?;
                    val.push(ch);
                    i += ch.len_utf8();
                }
            }
            if !closed {
                return None;
            }
            val
        } else {
            let val_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            rest[val_start..i].trim().to_string()
        };

        params.insert(key, value);
    }

    Some(DigestCredentials {
        username: params.remove("username")?,
        realm: params.remove("realm")?,
        nonce: params.remove("nonce")?,
        uri: params.remove("uri")?,
        response: params.remove("response")?,
        algorithm: params
            .remove("algorithm")
            .unwrap_or_else(|| "MD5".to_string()),
        qop: params.remove("qop"),
        nc: params.remove("nc"),
        cnonce: params.remove("cnonce"),
        opaque: params.remove("opaque"),
    })
}

/// Validate an HTTP `Authorization: Digest ...` header against `get_password` and `nonce_store`.
///
/// Returns the authenticated username on success.
pub fn validate_digest_authorization(
    auth_header: &str,
    method: &str,
    expected_realm: &str,
    get_password: &dyn Fn(&str) -> Option<String>,
    nonce_store: &mut HttpDigestNonceStore,
) -> Result<String, DigestFailure> {
    let creds = parse_digest_authorization(auth_header).ok_or(DigestFailure { stale: false })?;

    if creds.realm != expected_realm {
        return Err(DigestFailure { stale: false });
    }

    let nc_val = if let Some(ref qop) = creds.qop {
        if !qop.eq_ignore_ascii_case("auth") {
            return Err(DigestFailure { stale: false });
        }
        let nc_str = creds.nc.as_deref().ok_or(DigestFailure { stale: false })?;
        if nc_str.len() != 8 {
            return Err(DigestFailure { stale: false });
        }
        let parsed = u32::from_str_radix(nc_str, 16).map_err(|_| DigestFailure { stale: false })?;
        if creds.cnonce.as_deref().is_none_or(str::is_empty) {
            return Err(DigestFailure { stale: false });
        }
        Some(parsed)
    } else {
        None
    };

    // Check nonce freshness and nc monotonicity before verifying digest.
    nonce_store.check_and_update(&creds.nonce, nc_val)?;

    // Look up password; use a dummy password on unknown user to reduce timing differences.
    let (user_exists, password) = match get_password(&creds.username) {
        Some(pw) => (true, pw),
        None => (false, "__soap_server_dummy_password__".to_string()),
    };

    let expected_response = compute_digest_response(
        &creds.algorithm,
        &creds.username,
        &creds.realm,
        &password,
        method,
        &creds.uri,
        &creds.nonce,
        creds.qop.as_deref(),
        creds.nc.as_deref(),
        creds.cnonce.as_deref(),
    )
    .ok_or(DigestFailure { stale: false })?;

    let provided_lower = creds.response.to_ascii_lowercase();
    let matches = expected_response.len() == provided_lower.len()
        && bool::from(
            expected_response
                .as_bytes()
                .ct_eq(provided_lower.as_bytes()),
        );

    if user_exists && matches {
        Ok(creds.username)
    } else {
        Err(DigestFailure { stale: false })
    }
}

/// Compute the expected RFC 2617 / RFC 7616 `response` hex digest.
#[allow(clippy::too_many_arguments)]
pub fn compute_digest_response(
    algorithm: &str,
    username: &str,
    realm: &str,
    password: &str,
    method: &str,
    uri: &str,
    nonce: &str,
    qop: Option<&str>,
    nc: Option<&str>,
    cnonce: Option<&str>,
) -> Option<String> {
    let alg_upper = algorithm.to_ascii_uppercase();
    let (hash_fn, is_sess): (fn(&[u8]) -> String, bool) = match alg_upper.as_str() {
        "MD5" => (md5_hex, false),
        "MD5-SESS" => (md5_hex, true),
        "SHA-256" => (sha256_hex, false),
        "SHA-256-SESS" => (sha256_hex, true),
        _ => return None,
    };

    let mut ha1 = hash_fn(format!("{username}:{realm}:{password}").as_bytes());
    if is_sess {
        let cn = cnonce?;
        ha1 = hash_fn(format!("{ha1}:{nonce}:{cn}").as_bytes());
    }

    let ha2 = hash_fn(format!("{method}:{uri}").as_bytes());

    let response = if let Some(qop_val) = qop {
        let nc_val = nc?;
        let cn_val = cnonce?;
        hash_fn(format!("{ha1}:{nonce}:{nc_val}:{cn_val}:{qop_val}:{ha2}").as_bytes())
    } else {
        hash_fn(format!("{ha1}:{nonce}:{ha2}").as_bytes())
    };

    Some(response)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Pure-Rust RFC 1321 MD5 returning lowercase hex.
pub fn md5_hex(data: &[u8]) -> String {
    hex_encode(&md5_bytes(data))
}

fn md5_bytes(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            m[i] = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
        }

        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

/// Pure-Rust FIPS 180-4 SHA-256 returning lowercase hex.
pub fn sha256_hex(data: &[u8]) -> String {
    hex_encode(&sha256_bytes(data))
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        let vals = [a, b, c, d, e, f, g, hh];
        for (slot, delta) in h.iter_mut().zip(vals.iter()) {
            *slot = slot.wrapping_add(*delta);
        }
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_rfc1321_test_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"a"), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
    }

    #[test]
    fn sha256_fips180_test_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn digest_auth_round_trip_md5_and_sha256_and_replay_protection() {
        let mut store = HttpDigestNonceStore::default();
        let nonce = store.issue_nonce();
        let realm = "ONVIF";
        let uri = "/onvif/device_service";
        let cnonce = "0a4f113b";
        let nc = "00000001";
        let auth_fn = |u: &str| (u == "admin").then(|| "secret".to_string());

        // MD5 valid
        let resp_md5 = compute_digest_response(
            "MD5",
            "admin",
            realm,
            "secret",
            "POST",
            uri,
            &nonce,
            Some("auth"),
            Some(nc),
            Some(cnonce),
        )
        .unwrap();
        let hdr = format!(
            "Digest username=\"admin\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", qop=auth, nc={nc}, cnonce=\"{cnonce}\", response=\"{resp_md5}\", algorithm=MD5"
        );
        assert_eq!(
            validate_digest_authorization(&hdr, "POST", realm, &auth_fn, &mut store),
            Ok("admin".to_string())
        );

        // Replaying the same nc=00000001 must fail with stale=true
        assert_eq!(
            validate_digest_authorization(&hdr, "POST", realm, &auth_fn, &mut store),
            Err(DigestFailure { stale: true })
        );

        // Next nc=00000002 with SHA-256 succeeds
        let nc2 = "00000002";
        let resp_sha = compute_digest_response(
            "SHA-256",
            "admin",
            realm,
            "secret",
            "POST",
            uri,
            &nonce,
            Some("auth"),
            Some(nc2),
            Some(cnonce),
        )
        .unwrap();
        let hdr2 = format!(
            "Digest username=\"admin\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", qop=auth, nc={nc2}, cnonce=\"{cnonce}\", response=\"{resp_sha}\", algorithm=SHA-256"
        );
        assert_eq!(
            validate_digest_authorization(&hdr2, "POST", realm, &auth_fn, &mut store),
            Ok("admin".to_string())
        );

        // Wrong password fails with stale=false
        let nc3 = "00000003";
        let bad_resp = compute_digest_response(
            "MD5",
            "admin",
            realm,
            "wrong",
            "POST",
            uri,
            &nonce,
            Some("auth"),
            Some(nc3),
            Some(cnonce),
        )
        .unwrap();
        let hdr_bad = format!(
            "Digest username=\"admin\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", qop=auth, nc={nc3}, cnonce=\"{cnonce}\", response=\"{bad_resp}\""
        );
        assert_eq!(
            validate_digest_authorization(&hdr_bad, "POST", realm, &auth_fn, &mut store),
            Err(DigestFailure { stale: false })
        );
    }
}
