// WS-Security UsernameToken parsing and verification
use crate::fault::SoapFault;
use crate::wssec::nonce_cache::RotatingNonceCache;
use crate::wssec::timestamp::{check_freshness, parse_created, validate_security_timestamp};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use chrono::{DateTime, Utc};
use quick_xml::events::Event;
use quick_xml::NsReader;
use sha1::{Digest, Sha1};
use subtle::ConstantTimeEq;

// WS-Security namespaces and URIs
const WSSE_NS: &[u8] =
    b"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd";
const WSU_NS: &[u8] =
    b"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd";
const PASSWORD_DIGEST_TYPE: &str = "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest";
const PASSWORD_TEXT_TYPE: &str = "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordText";
const BASE64_ENCODING_TYPE: &str = "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-soap-message-security-1.0#Base64Binary";

/// The type of password in a UsernameToken.
#[derive(Debug, Clone, PartialEq)]
pub enum PasswordType {
    Digest,
    Text,
}

/// A parsed WS-Security UsernameToken.
#[derive(Debug, Clone)]
pub struct UsernameToken {
    pub username: String,
    pub password: String,
    pub password_type: PasswordType,
    pub nonce: Option<String>,
    pub created: Option<String>,
}

/// Decode a Base64-encoded WS-Security Nonce to raw bytes.
fn decode_nonce_base64(nonce_b64: &str) -> Result<Vec<u8>, SoapFault> {
    let trimmed = nonce_b64.trim();
    if trimmed.is_empty() {
        return Err(SoapFault::wsse(
            "InvalidSecurityToken",
            "Empty WS-Security Nonce",
        ));
    }
    let padded = add_base64_padding(trimmed);
    BASE64
        .decode(padded.as_str())
        .map_err(|e| SoapFault::wsse("InvalidSecurityToken", format!("Invalid nonce encoding: {e}")))
}

/// Compute PasswordDigest per OASIS WS-Security UsernameToken Profile 1.1 spec:
/// `digest = Base64( SHA-1( Base64Decode(Nonce) ++ Created_UTF8 ++ Password_UTF8 ) )`
#[doc(hidden)]
pub fn compute_digest(nonce_b64: &str, created: &str, password: &str) -> Result<String, SoapFault> {
    let nonce_bytes = decode_nonce_base64(nonce_b64)?;
    Ok(compute_digest_from_bytes(&nonce_bytes, created, password))
}

fn compute_digest_from_bytes(nonce_bytes: &[u8], created: &str, password: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(nonce_bytes);
    hasher.update(created.as_bytes());
    hasher.update(password.as_bytes());
    BASE64.encode(hasher.finalize())
}

/// Add base64 padding `=` chars if missing.
fn add_base64_padding(s: &str) -> String {
    let remainder = s.len() % 4;
    if remainder == 0 {
        s.to_string()
    } else {
        let padding = 4 - remainder;
        format!("{}{}", s, "=".repeat(padding))
    }
}

/// Parse a WS-Security UsernameToken from XML bytes (the wsse:Security header content).
///
/// Uses a namespace-scoped [`NsReader`], properly unescapes XML entities/attributes,
/// preserves CDATA and multi-chunk text, defaults `Password/@Type` to `PasswordText`
/// per OASIS WS-Security UsernameToken Profile 1.0/1.1 §3.1, and validates
/// `Nonce/@EncodingType` (default `#Base64Binary`).
pub fn parse_username_token(xml_bytes: &[u8]) -> Result<UsernameToken, SoapFault> {
    let mut reader = NsReader::from_reader(xml_bytes);

    let mut username: Option<String> = None;
    let mut password: Option<String> = None;
    // Per OASIS WS-Security UsernameToken Profile 1.0/1.1 §3.1, default Type is #PasswordText.
    let mut password_type = PasswordType::Text;
    let mut nonce: Option<String> = None;
    let mut created: Option<String> = None;

    let mut in_username_token = false;
    let mut depth_in_token = 0usize;
    let mut active_field: Option<&'static str> = None;
    let mut active_buf = String::new();
    let mut found_token = false;

    loop {
        match reader
            .read_resolved_event()
            .map_err(|e| SoapFault::wsse("InvalidSecurity", format!("WS-Security XML parse error: {e}")))?
        {
            (_, Event::Eof) => break,
            (resolved_ns, Event::Start(e)) => {
                let ns = match resolved_ns {
                    quick_xml::name::ResolveResult::Bound(n) => Some(n.0),
                    _ => None,
                };
                let local = e.local_name();

                if !in_username_token && ns == Some(WSSE_NS) && local.as_ref() == b"UsernameToken" {
                    in_username_token = true;
                    depth_in_token = 1;
                    found_token = true;
                } else if in_username_token {
                    depth_in_token += 1;
                    if depth_in_token == 2 {
                        match (local.as_ref(), ns) {
                            (b"Username", Some(WSSE_NS)) => {
                                active_field = Some("Username");
                                active_buf.clear();
                            }
                            (b"Password", Some(WSSE_NS)) => {
                                active_field = Some("Password");
                                active_buf.clear();
                                for attr in e.attributes() {
                                    let attr = attr.map_err(|_| {
                                        SoapFault::wsse(
                                            "InvalidSecurityToken",
                                            "Invalid attribute on wsse:Password",
                                        )
                                    })?;
                                    if attr.key.as_ref() == b"Type" {
                                        let val = attr.unescape_value().map_err(|_| {
                                            SoapFault::wsse(
                                                "InvalidSecurityToken",
                                                "Invalid Type attribute on wsse:Password",
                                            )
                                        })?;
                                        password_type = if val.as_ref() == PASSWORD_DIGEST_TYPE {
                                            PasswordType::Digest
                                        } else if val.as_ref() == PASSWORD_TEXT_TYPE {
                                            PasswordType::Text
                                        } else {
                                            return Err(SoapFault::wsse(
                                                "UnsupportedSecurityToken",
                                                format!("Unsupported Password Type: '{val}'"),
                                            ));
                                        };
                                    }
                                }
                            }
                            (b"Nonce", Some(WSSE_NS)) => {
                                active_field = Some("Nonce");
                                active_buf.clear();
                                for attr in e.attributes() {
                                    let attr = attr.map_err(|_| {
                                        SoapFault::wsse(
                                            "InvalidSecurityToken",
                                            "Invalid attribute on wsse:Nonce",
                                        )
                                    })?;
                                    if attr.key.as_ref() == b"EncodingType" {
                                        let val = attr.unescape_value().map_err(|_| {
                                            SoapFault::wsse(
                                                "InvalidSecurityToken",
                                                "Invalid EncodingType attribute on wsse:Nonce",
                                            )
                                        })?;
                                        if val.as_ref() != BASE64_ENCODING_TYPE {
                                            return Err(SoapFault::wsse(
                                                "UnsupportedSecurityToken",
                                                format!(
                                                    "Unsupported Nonce EncodingType: '{val}'"
                                                ),
                                            ));
                                        }
                                    }
                                }
                            }
                            (b"Created", Some(WSU_NS)) => {
                                active_field = Some("Created");
                                active_buf.clear();
                            }
                            _ => {}
                        }
                    }
                }
            }
            (resolved_ns, Event::Empty(e)) => {
                let ns = match resolved_ns {
                    quick_xml::name::ResolveResult::Bound(n) => Some(n.0),
                    _ => None,
                };
                let local = e.local_name();
                if !in_username_token && ns == Some(WSSE_NS) && local.as_ref() == b"UsernameToken" {
                    found_token = true;
                } else if in_username_token && depth_in_token == 1 {
                    match (local.as_ref(), ns) {
                        (b"Username", Some(WSSE_NS)) => username = Some(String::new()),
                        (b"Password", Some(WSSE_NS)) => password = Some(String::new()),
                        (b"Nonce", Some(WSSE_NS)) => nonce = Some(String::new()),
                        (b"Created", Some(WSU_NS)) => created = Some(String::new()),
                        _ => {}
                    }
                }
            }
            (_, Event::Text(t)) if active_field.is_some() => {
                let text = std::str::from_utf8(t.as_ref()).map_err(|_| {
                    SoapFault::wsse("InvalidSecurity", "Invalid UTF-8 in WS-Security text")
                })?;
                active_buf.push_str(text);
            }
            (_, Event::GeneralRef(r)) if active_field.is_some() => {
                if let Some(ch) = r.resolve_char_ref().map_err(|e| {
                    SoapFault::wsse("InvalidSecurity", format!("Invalid char reference: {e}"))
                })? {
                    active_buf.push(ch);
                } else {
                    let name = std::str::from_utf8(r.as_ref()).map_err(|_| {
                        SoapFault::wsse("InvalidSecurity", "Invalid UTF-8 in entity reference")
                    })?;
                    let resolved = quick_xml::escape::resolve_xml_entity(name).ok_or_else(|| {
                        SoapFault::wsse(
                            "InvalidSecurity",
                            format!("Unknown XML entity reference: &{name};"),
                        )
                    })?;
                    active_buf.push_str(resolved);
                }
            }
            (_, Event::CData(c)) if active_field.is_some() => {
                let s = std::str::from_utf8(c.as_ref()).map_err(|_| {
                    SoapFault::wsse("InvalidSecurity", "Invalid UTF-8 in CDATA")
                })?;
                active_buf.push_str(s);
            }
            (_, Event::End(_)) if in_username_token => {
                if depth_in_token == 2 {
                    if let Some(field) = active_field.take() {
                        match field {
                            "Username" => username = Some(active_buf.trim().to_string()),
                            // Preserve password characters verbatim (don't strip leading/trailing spaces in passwords)
                            "Password" => password = Some(active_buf.clone()),
                            "Nonce" => nonce = Some(active_buf.trim().to_string()),
                            "Created" => created = Some(active_buf.trim().to_string()),
                            _ => {}
                        }
                    }
                }
                depth_in_token -= 1;
                if depth_in_token == 0 {
                    in_username_token = false;
                }
            }
            _ => {}
        }
    }

    if !found_token {
        return Err(SoapFault::wsse("InvalidSecurity", "Missing UsernameToken"));
    }

    let username = username.ok_or_else(|| {
        SoapFault::wsse("InvalidSecurityToken", "Missing Username in UsernameToken")
    })?;
    let password = password.ok_or_else(|| {
        SoapFault::wsse("InvalidSecurityToken", "Missing Password in UsernameToken")
    })?;

    Ok(UsernameToken {
        username,
        password,
        password_type,
        nonce,
        created,
    })
}

/// Validate a WS-Security `<wsse:Security>` header (`<wsu:Timestamp>` + `<wsse:UsernameToken>`).
///
/// Returns the authenticated username on success, or a WS-Security [`SoapFault`] on failure.
pub fn validate_username_token(
    security_bytes: &[u8],
    get_password: &dyn Fn(&str) -> Option<String>,
    nonce_cache: &mut RotatingNonceCache,
    tolerance_secs: i64,
    now: DateTime<Utc>,
) -> Result<String, SoapFault> {
    // Step 1: Validate any <wsu:Timestamp> element present in <wsse:Security> (WS-Security Core §10).
    let wsu_timestamp = validate_security_timestamp(security_bytes, now, tolerance_secs)?;

    // Step 2: Parse <wsse:UsernameToken>.
    let token = parse_username_token(security_bytes)?;

    // Step 3: Look up stored password. To mitigate username-enumeration timing side-channels,
    // perform the same digest/comparison work with a dummy password when the user does not exist.
    let lookup = get_password(&token.username);
    let user_exists = lookup.is_some();
    let stored_password = lookup.unwrap_or_else(|| "__soap_server_dummy_password__".to_string());

    // Decode nonce once if present so replay detection operates on canonical raw bytes.
    let decoded_nonce = match token.nonce.as_deref() {
        Some(n) => Some(decode_nonce_base64(n)?),
        None => None,
    };

    // Step 4: Verify password and timestamp freshness.
    match token.password_type {
        PasswordType::Digest => {
            let nonce_bytes = decoded_nonce.as_deref().ok_or_else(|| {
                SoapFault::wsse("InvalidSecurityToken", "Missing Nonce for PasswordDigest")
            })?;
            let created = token.created.as_deref().ok_or_else(|| {
                SoapFault::wsse("InvalidSecurityToken", "Missing Created for PasswordDigest")
            })?;
            let expected = compute_digest_from_bytes(nonce_bytes, created, &stored_password);
            let pw_match = expected
                .as_bytes()
                .ct_eq(token.password.as_bytes())
                .unwrap_u8()
                == 1;
            if !user_exists || !pw_match {
                return Err(SoapFault::wsse(
                    "FailedAuthentication",
                    "Authentication failed",
                ));
            }
            let created_dt = parse_created(created)?;
            check_freshness(now, created_dt, tolerance_secs)?;
        }
        PasswordType::Text => {
            // Accept either <wsu:Created> on UsernameToken or a validated <wsu:Timestamp> header.
            if let Some(created_str) = token.created.as_deref() {
                let created_dt = parse_created(created_str)?;
                check_freshness(now, created_dt, tolerance_secs)?;
            } else if wsu_timestamp.is_none() {
                return Err(SoapFault::wsse(
                    "InvalidSecurityToken",
                    "Missing Created for PasswordText",
                ));
            }

            let pw_match = token
                .password
                .as_bytes()
                .ct_eq(stored_password.as_bytes())
                .unwrap_u8()
                == 1;
            if !user_exists || !pw_match {
                return Err(SoapFault::wsse(
                    "FailedAuthentication",
                    "Authentication failed",
                ));
            }
        }
    }

    // Step 5: Check canonical decoded nonce bytes for replay.
    if let Some(nonce_bytes) = decoded_nonce.as_deref() {
        nonce_cache.check_and_insert_bytes(nonce_bytes)?;
    }

    Ok(token.username)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wssec::nonce_cache::RotatingNonceCache;
    use chrono::TimeZone;

    // Known test vector — self-consistent, independently verified with Python hashlib/base64.
    // Nonce raw bytes: [0x00, 0x01, ..., 0x0f] (16 bytes), base64-encoded.
    // Verified: base64.b64encode(sha1(base64.b64decode(NONCE) + CREATED + PASSWORD)) == DIGEST
    const TEST_NONCE: &str = "AAECAwQFBgcICQoLDA0ODw==";
    const TEST_CREATED: &str = "2010-09-09T14:18:30.000Z";
    const TEST_PASSWORD: &str = "userpassword";
    const TEST_EXPECTED_DIGEST: &str = "QPgtSBfcw764Vty2h0+LsasXgxo=";

    fn test_now() -> DateTime<Utc> {
        // 1 second after the created timestamp — within tolerance
        Utc.with_ymd_and_hms(2010, 9, 9, 14, 18, 31).unwrap()
    }

    fn make_nonce_cache() -> RotatingNonceCache {
        RotatingNonceCache::new(150)
    }

    fn security_xml_digest(nonce: &str, created: &str, digest: &str) -> Vec<u8> {
        format!(r#"<wsse:Security xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd" xmlns:wsu="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd">
  <wsse:UsernameToken>
    <wsse:Username>admin</wsse:Username>
    <wsse:Password Type="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest">{digest}</wsse:Password>
    <wsse:Nonce>{nonce}</wsse:Nonce>
    <wsu:Created>{created}</wsu:Created>
  </wsse:UsernameToken>
</wsse:Security>"#).into_bytes()
    }

    fn security_xml_text(password: &str) -> Vec<u8> {
        // Includes a Created timestamp so freshness checks pass.
        format!(r#"<wsse:Security xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd" xmlns:wsu="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd">
  <wsse:UsernameToken>
    <wsse:Username>admin</wsse:Username>
    <wsse:Password Type="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordText">{password}</wsse:Password>
    <wsu:Created>{TEST_CREATED}</wsu:Created>
  </wsse:UsernameToken>
</wsse:Security>"#).into_bytes()
    }

    fn security_xml_text_no_created(password: &str) -> Vec<u8> {
        format!(r#"<wsse:Security xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd">
  <wsse:UsernameToken>
    <wsse:Username>admin</wsse:Username>
    <wsse:Password Type="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordText">{password}</wsse:Password>
  </wsse:UsernameToken>
</wsse:Security>"#).into_bytes()
    }

    fn security_xml_no_token() -> Vec<u8> {
        br#"<wsse:Security xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd">
</wsse:Security>"#.to_vec()
    }

    fn security_xml_no_password() -> Vec<u8> {
        br#"<wsse:Security xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd">
  <wsse:UsernameToken>
    <wsse:Username>admin</wsse:Username>
  </wsse:UsernameToken>
</wsse:Security>"#.to_vec()
    }

    // ---- compute_digest tests ----

    #[test]
    fn known_vector_digest_matches_expected() {
        let result = compute_digest(TEST_NONCE, TEST_CREATED, TEST_PASSWORD).unwrap();
        assert_eq!(
            result, TEST_EXPECTED_DIGEST,
            "PasswordDigest known vector failed: got {result}, expected {TEST_EXPECTED_DIGEST}"
        );
    }

    #[test]
    fn compute_digest_invalid_base64_nonce_returns_err() {
        let result = compute_digest("not!!!valid_base64!!!", TEST_CREATED, TEST_PASSWORD);
        assert!(result.is_err());
    }

    // ---- parse_username_token tests ----

    #[test]
    fn parse_digest_token_extracts_all_fields() {
        let xml = security_xml_digest(TEST_NONCE, TEST_CREATED, TEST_EXPECTED_DIGEST);
        let token = parse_username_token(&xml).unwrap();
        assert_eq!(token.username, "admin");
        assert_eq!(token.password, TEST_EXPECTED_DIGEST);
        assert_eq!(token.password_type, PasswordType::Digest);
        assert_eq!(token.nonce.as_deref(), Some(TEST_NONCE));
        assert_eq!(token.created.as_deref(), Some(TEST_CREATED));
    }

    #[test]
    fn parse_text_token_extracts_fields() {
        let xml = security_xml_text("secret");
        let token = parse_username_token(&xml).unwrap();
        assert_eq!(token.username, "admin");
        assert_eq!(token.password, "secret");
        assert_eq!(token.password_type, PasswordType::Text);
        assert!(token.nonce.is_none());
    }

    #[test]
    fn parse_missing_username_token_returns_err() {
        let xml = security_xml_no_token();
        let result = parse_username_token(&xml);
        assert!(result.is_err());
        let fault = result.unwrap_err();
        assert!(
            fault.reason.contains("Missing UsernameToken"),
            "got: {}",
            fault.reason
        );
    }

    #[test]
    fn parse_missing_password_returns_err() {
        let xml = security_xml_no_password();
        let result = parse_username_token(&xml);
        assert!(result.is_err());
    }

    // ---- validate_username_token tests ----

    fn get_password(username: &str) -> Option<String> {
        if username == "admin" {
            Some(TEST_PASSWORD.to_string())
        } else {
            None
        }
    }

    #[test]
    fn validate_correct_digest_returns_username() {
        let xml = security_xml_digest(TEST_NONCE, TEST_CREATED, TEST_EXPECTED_DIGEST);
        let mut cache = make_nonce_cache();
        let result = validate_username_token(&xml, &get_password, &mut cache, 300, test_now());
        assert_eq!(result.unwrap(), "admin");
    }

    #[test]
    fn validate_wrong_password_returns_auth_failed() {
        // Compute digest with wrong password
        let bad_digest = compute_digest(TEST_NONCE, TEST_CREATED, "wrongpassword").unwrap();
        let xml = security_xml_digest(TEST_NONCE, TEST_CREATED, &bad_digest);
        let mut cache = make_nonce_cache();
        let result = validate_username_token(&xml, &get_password, &mut cache, 300, test_now());
        assert!(result.is_err());
        let fault = result.unwrap_err();
        assert!(
            fault.reason.contains("Authentication failed"),
            "got: {}",
            fault.reason
        );
    }

    #[test]
    fn validate_unknown_user_returns_err() {
        let xml = format!(
            r#"<wsse:Security xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd" xmlns:wsu="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd">
  <wsse:UsernameToken>
    <wsse:Username>unknownuser</wsse:Username>
    <wsse:Password Type="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest">{TEST_EXPECTED_DIGEST}</wsse:Password>
    <wsse:Nonce>{TEST_NONCE}</wsse:Nonce>
    <wsu:Created>{TEST_CREATED}</wsu:Created>
  </wsse:UsernameToken>
</wsse:Security>"#
        );
        let mut cache = make_nonce_cache();
        let result =
            validate_username_token(xml.as_bytes(), &get_password, &mut cache, 300, test_now());
        assert!(result.is_err());
        let fault = result.unwrap_err();
        // Unknown user is normalized to the same generic message (Finding #12).
        assert!(
            fault.reason.contains("Authentication failed"),
            "got: {}",
            fault.reason
        );
    }

    #[test]
    fn validate_expired_timestamp_returns_err() {
        // Use a 'now' that is 400 seconds after the created timestamp
        let expired_now = Utc.with_ymd_and_hms(2010, 9, 9, 14, 25, 30).unwrap();
        let xml = security_xml_digest(TEST_NONCE, TEST_CREATED, TEST_EXPECTED_DIGEST);
        let mut cache = make_nonce_cache();
        let result = validate_username_token(&xml, &get_password, &mut cache, 300, expired_now);
        assert!(result.is_err());
        let fault = result.unwrap_err();
        assert!(fault.reason.contains("expired"), "got: {}", fault.reason);
    }

    #[test]
    fn validate_replayed_nonce_returns_err() {
        let xml = security_xml_digest(TEST_NONCE, TEST_CREATED, TEST_EXPECTED_DIGEST);
        let mut cache = make_nonce_cache();
        // First call succeeds
        validate_username_token(&xml, &get_password, &mut cache, 300, test_now()).unwrap();
        // Second call with same nonce should fail (replay)
        let result = validate_username_token(&xml, &get_password, &mut cache, 300, test_now());
        assert!(result.is_err());
        let fault = result.unwrap_err();
        assert!(fault.reason.contains("replay"), "got: {}", fault.reason);
    }

    #[test]
    fn validate_text_password_correct() {
        let xml = security_xml_text(TEST_PASSWORD);
        let mut cache = make_nonce_cache();
        let result = validate_username_token(&xml, &get_password, &mut cache, 300, test_now());
        assert_eq!(result.unwrap(), "admin");
    }

    #[test]
    fn validate_text_password_wrong_returns_err() {
        let xml = security_xml_text("wrongpassword");
        let mut cache = make_nonce_cache();
        let result = validate_username_token(&xml, &get_password, &mut cache, 300, test_now());
        assert!(result.is_err());
        let fault = result.unwrap_err();
        assert!(
            fault.reason.contains("Authentication failed"),
            "got: {}",
            fault.reason
        );
    }

    #[test]
    fn validate_missing_username_token_returns_err() {
        let xml = security_xml_no_token();
        let mut cache = make_nonce_cache();
        let result = validate_username_token(&xml, &get_password, &mut cache, 300, test_now());
        assert!(result.is_err());
        let fault = result.unwrap_err();
        assert!(
            fault.reason.contains("Missing UsernameToken"),
            "got: {}",
            fault.reason
        );
    }

    // ── Finding #9: PasswordText without Created is rejected ─────────────────

    #[test]
    fn validate_text_password_without_created_is_rejected() {
        let xml = security_xml_text_no_created(TEST_PASSWORD);
        let mut cache = make_nonce_cache();
        let result = validate_username_token(&xml, &get_password, &mut cache, 300, test_now());
        assert!(
            result.is_err(),
            "PasswordText without Created must be rejected"
        );
        let fault = result.unwrap_err();
        assert!(
            fault.reason.contains("Missing Created"),
            "Expected 'Missing Created' fault, got: {}",
            fault.reason
        );
    }

    // ── Finding #9: Digest compare still validates a correct token ────────────
    // (constant-time path)

    #[test]
    fn validate_correct_digest_constant_time_path_returns_username() {
        // Re-run the known-vector test to confirm the constant-time path is correct.
        let xml = security_xml_digest(TEST_NONCE, TEST_CREATED, TEST_EXPECTED_DIGEST);
        let mut cache = make_nonce_cache();
        let result = validate_username_token(&xml, &get_password, &mut cache, 300, test_now());
        assert_eq!(
            result.unwrap(),
            "admin",
            "Constant-time digest path must succeed"
        );
    }

    // ── Finding #12: Unknown user and bad digest produce identical fault reason ─

    #[test]
    fn unknown_user_and_bad_digest_produce_same_fault_reason() {
        // Auth failure due to unknown user.
        let xml_unknown = format!(
            r#"<wsse:Security xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd" xmlns:wsu="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd">
  <wsse:UsernameToken>
    <wsse:Username>no_such_user</wsse:Username>
    <wsse:Password Type="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest">{TEST_EXPECTED_DIGEST}</wsse:Password>
    <wsse:Nonce>{TEST_NONCE}</wsse:Nonce>
    <wsu:Created>{TEST_CREATED}</wsu:Created>
  </wsse:UsernameToken>
</wsse:Security>"#
        );
        // Auth failure due to wrong digest (correct user).
        let bad_digest = compute_digest(TEST_NONCE, TEST_CREATED, "wrongpassword").unwrap();
        let xml_bad_digest = security_xml_digest(TEST_NONCE, TEST_CREATED, &bad_digest);

        let mut cache1 = make_nonce_cache();
        let fault_unknown = validate_username_token(
            xml_unknown.as_bytes(),
            &get_password,
            &mut cache1,
            300,
            test_now(),
        )
        .unwrap_err();

        let mut cache2 = make_nonce_cache();
        let fault_bad =
            validate_username_token(&xml_bad_digest, &get_password, &mut cache2, 300, test_now())
                .unwrap_err();

        assert_eq!(
            fault_unknown.reason, fault_bad.reason,
            "Unknown user and bad digest must produce the same public fault reason (Finding #12). \
             Got unknown={:?} bad_digest={:?}",
            fault_unknown.reason, fault_bad.reason
        );
    }
}
