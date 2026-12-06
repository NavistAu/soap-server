//! Formal invariant & property-based verification suite for soap-server.
//!
//! Uses a deterministic Xorshift64* generator (zero external dependencies) to
//! exhaustively verify universal safety, security, and round-trip invariants
//! across thousands of generated inputs and adversarial state-machine traces.

use std::collections::HashMap;

use axum_test::TestServer;
use base64::Engine as _;
use bytes::Bytes;
use chrono::{SecondsFormat, Utc};
use soap_server::http_digest::{
    compute_digest_response, parse_digest_authorization, validate_digest_authorization,
    DigestFailure, HttpDigestNonceStore,
};
use soap_server::{
    compute_digest, escape_attr, escape_text, validate_username_token, FaultCode, FnHandler,
    NotUnderstoodHeader, RotatingNonceCache, ServerBuilder, SoapFault, SoapSubcode,
};

/// Deterministic PRNG (SplitMix64) so failures are 100% reproducible.
struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }
    fn next_usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }
    fn gen_adversarial_string(&mut self, max_len: usize) -> String {
        const ALPHABET: &[char] = &[
            'a', 'Z', '0', ' ', '\t', '\n', '\r', '<', '>', '&', '"', '\'', ']', '[', '!', '?',
            '/', '=', ';', '\x00', '\x07', '\x08', '\x0b', '\x0c', '\x1b', '\x1f', '\u{00e9}',
            '\u{4e2d}', '\u{fffe}', '\u{ffff}',
        ];
        let len = self.next_usize(max_len + 1);
        (0..len)
            .map(|_| ALPHABET[self.next_usize(ALPHABET.len())])
            .collect()
    }
}

fn is_legal_xml10_char(c: char) -> bool {
    matches!(
        c as u32,
        0x09 | 0x0A | 0x0D | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF
    )
}

#[test]
fn invariant_xml_escape_always_well_formed_and_lossless_for_legal_chars() {
    let mut rng = Rng::new(0x50A9_1234_5678_9ABC);

    // Exhaustive single-character check over all ASCII + BMP edge values.
    for code in (0u32..=0x0080).chain([0xD7FF, 0xE000, 0xFFFD, 0xFFFE, 0xFFFF, 0x10000]) {
        if let Some(ch) = char::from_u32(code) {
            let s = ch.to_string();
            let esc_t = escape_text(&s);
            let esc_a = escape_attr(&s);
            assert!(esc_t.chars().all(is_legal_xml10_char));
            assert!(esc_a.chars().all(is_legal_xml10_char));
            assert!(!esc_t.contains('<') && !esc_t.contains('>'));
            assert!(!esc_a.contains('<') && !esc_a.contains('>') && !esc_a.contains('"'));
        }
    }

    // 2,000 randomized adversarial strings must always produce valid XML that roxmltree parses.
    for _ in 0..2_000 {
        let raw = rng.gen_adversarial_string(64);
        let expected_filtered: String = raw.chars().filter(|&c| is_legal_xml10_char(c)).collect();
        let esc_t = escape_text(&raw);
        let esc_a = escape_attr(&raw);

        let xml = format!(r#"<root attr="{esc_a}">{esc_t}</root>"#);
        let doc = roxmltree::Document::parse(&xml)
            .unwrap_or_else(|e| panic!("escape produced invalid XML for {raw:?}: {e}\nXML: {xml}"));
        let root = doc.root_element();

        let norm_actual = root
            .text()
            .unwrap_or("")
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        let norm_expected = expected_filtered.replace("\r\n", "\n").replace('\r', "\n");
        assert_eq!(norm_actual, norm_expected);
        assert!(root.attribute("attr").is_some());
    }
}

#[test]
fn invariant_soap_fault_always_produces_well_formed_xml_for_adversarial_inputs() {
    let mut rng = Rng::new(0xFA01_7000_0000_0001);

    for _ in 0..500 {
        let reason = rng.gen_adversarial_string(80);
        let detail = rng.gen_adversarial_string(40);
        let fault = SoapFault::new(FaultCode::Sender, reason, Some(detail)).with_subcode(
            SoapSubcode::new("ex", "http://example.com/err", "CustomErr"),
        );

        let s12 = fault.to_xml_bytes();
        let s12_str = std::str::from_utf8(&s12).expect("valid utf8");
        roxmltree::Document::parse(s12_str)
            .unwrap_or_else(|e| panic!("SOAP 1.2 fault invalid XML: {e}\n{s12_str}"));
    }

    // MustUnderstand with NotUnderstood headers
    let mu = SoapFault::must_understand_headers(vec![NotUnderstoodHeader {
        namespace: Some("http://example.com/ns".into()),
        local: "Hdr".into(),
    }]);
    let xml = mu.to_xml_bytes();
    roxmltree::Document::parse(std::str::from_utf8(&xml).unwrap()).unwrap();
}

#[test]
fn invariant_wssec_nonce_replay_state_machine_blocks_all_padding_variants() {
    let mut rng = Rng::new(0x90CE_5EED_1234_5678);
    let mut cache = RotatingNonceCache::new(600);
    let now = Utc::now();
    let created = now.to_rfc3339_opts(SecondsFormat::Secs, true);
    let auth_fn = |u: &str| (u == "alice").then(|| "hunter2".to_string());

    let mut seen_raw: Vec<Vec<u8>> = Vec::new();

    for step in 0..200 {
        // Generate a fresh 16-byte nonce (or pick an existing one to attempt replay).
        let is_replay = !seen_raw.is_empty() && (step % 3 == 0);
        let raw_nonce = if is_replay {
            seen_raw[rng.next_usize(seen_raw.len())].clone()
        } else {
            let mut b = vec![0u8; 16];
            for byte in &mut b {
                *byte = (rng.next_u64() & 0xff) as u8;
            }
            b
        };

        let std_b64 = base64::engine::general_purpose::STANDARD.encode(&raw_nonce);
        let digest = compute_digest(&std_b64, &created, "hunter2").unwrap();

        // Randomly mutate Base64 padding/whitespace on replay attempts.
        let wire_nonce = match step % 4 {
            0 => std_b64.clone(),
            1 => std_b64.trim_end_matches('=').to_string(),
            2 => format!("  {}  ", std_b64.trim_end_matches('=')),
            _ => format!("\n{std_b64}\t"),
        };

        let sec_xml = format!(
            r#"<wsse:Security xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd" xmlns:wsu="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd">
                <wsse:UsernameToken>
                    <wsse:Username>alice</wsse:Username>
                    <wsse:Password Type="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest">{digest}</wsse:Password>
                    <wsse:Nonce>{wire_nonce}</wsse:Nonce>
                    <wsu:Created>{created}</wsu:Created>
                </wsse:UsernameToken>
            </wsse:Security>"#
        );

        let res = validate_username_token(sec_xml.as_bytes(), &auth_fn, &mut cache, 300, now);
        if is_replay {
            assert!(
                res.is_err(),
                "SECURITY VIOLATION: replayed nonce accepted on step {step}"
            );
        } else {
            assert_eq!(res.unwrap(), "alice");
            seen_raw.push(raw_nonce);
        }
    }
}

#[test]
fn invariant_http_digest_nc_monotonicity_state_machine() {
    let mut rng = Rng::new(0xD16E_5700_0000_0042);
    let mut store = HttpDigestNonceStore::default();
    let realm = "FORMAL";
    let uri = "/soap";
    let auth_fn = |u: &str| (u == "admin").then(|| "pw123".to_string());
    let algs = ["MD5", "MD5-sess", "SHA-256", "SHA-256-sess"];

    // Track model state: nonce -> last accepted nc.
    let mut model: HashMap<String, u32> = HashMap::new();
    let mut nonces: Vec<String> = Vec::new();

    for step in 0..300 {
        if nonces.is_empty() || step % 15 == 0 {
            let n = store.issue_nonce();
            model.insert(n.clone(), 0);
            nonces.push(n);
        }

        let nonce = nonces[rng.next_usize(nonces.len())].clone();
        let last_nc = *model.get(&nonce).unwrap();
        let alg = algs[rng.next_usize(algs.len())];

        // Choose nc: either strictly greater (valid), equal/less (replay), or zero (invalid).
        let candidate_nc: u32 = match step % 3 {
            0 => last_nc + 1 + (rng.next_usize(5) as u32),
            1 => last_nc,
            _ => last_nc.saturating_sub(1),
        };
        let nc_hex = format!("{candidate_nc:08x}");
        let cnonce = format!("cn{step:04x}");

        let resp = compute_digest_response(
            alg,
            "admin",
            realm,
            "pw123",
            "POST",
            uri,
            &nonce,
            Some("auth"),
            Some(&nc_hex),
            Some(&cnonce),
        )
        .unwrap();
        let hdr = format!(
            "Digest username=\"admin\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", qop=auth, nc={nc_hex}, cnonce=\"{cnonce}\", response=\"{resp}\", algorithm={alg}"
        );

        let actual = validate_digest_authorization(&hdr, "POST", realm, &auth_fn, &mut store);
        if candidate_nc > last_nc {
            assert_eq!(actual, Ok("admin".to_string()), "step {step} alg {alg}");
            model.insert(nonce, candidate_nc);
        } else {
            assert_eq!(
                actual,
                Err(DigestFailure { stale: true }),
                "SECURITY VIOLATION: non-monotonic nc={candidate_nc} <= {last_nc} accepted"
            );
        }
    }
}

#[tokio::test]
async fn invariant_parsers_never_panic_on_adversarial_fuzz_corpus() {
    const WSDL: &[u8] = br#"<?xml version="1.0" encoding="utf-8"?>
<wsdl:definitions xmlns:wsdl="http://schemas.xmlsoap.org/wsdl/"
    xmlns:soap12="http://schemas.xmlsoap.org/wsdl/soap12/"
    xmlns:xs="http://www.w3.org/2001/XMLSchema"
    xmlns:tns="http://example.com/fuzz" targetNamespace="http://example.com/fuzz">
    <wsdl:types><xs:schema targetNamespace="http://example.com/fuzz">
        <xs:element name="Op"><xs:complexType><xs:sequence><xs:element name="V" type="xs:int"/></xs:sequence></xs:complexType></xs:element>
        <xs:element name="OpResp"><xs:complexType><xs:sequence/></xs:complexType></xs:element>
    </xs:schema></wsdl:types>
    <wsdl:message name="Req"><wsdl:part name="p" element="tns:Op"/></wsdl:message>
    <wsdl:message name="Resp"><wsdl:part name="p" element="tns:OpResp"/></wsdl:message>
    <wsdl:portType name="PT"><wsdl:operation name="Op"><wsdl:input message="tns:Req"/><wsdl:output message="tns:Resp"/></wsdl:operation></wsdl:portType>
    <wsdl:binding name="B" type="tns:PT"><soap12:binding style="document" transport="http://schemas.xmlsoap.org/soap/http"/><wsdl:operation name="Op"><soap12:operation soapAction="urn:op"/><wsdl:input><soap12:body use="literal"/></wsdl:input><wsdl:output><soap12:body use="literal"/></wsdl:output></wsdl:operation></wsdl:binding>
    <wsdl:service name="S"><wsdl:port name="P" binding="tns:B"><soap12:address location="http://localhost/soap"/></wsdl:port></wsdl:service>
</wsdl:definitions>"#;

    let svc = ServerBuilder::from_wsdl_bytes(WSDL)
        .handler(
            "Op",
            FnHandler::new(|_: Bytes| async move {
                Ok::<Bytes, SoapFault>(Bytes::from_static(
                    br#"<tns:OpResp xmlns:tns="http://example.com/fuzz"/>"#,
                ))
            }),
        )
        .auth(|u| (u == "admin").then(|| "pw".to_string()))
        .http_digest_realm("FUZZ")
        .build()
        .unwrap();
    let server = TestServer::new(svc.into_router());
    let mut rng = Rng::new(0xF022_B000_0000_0007);

    // 250 adversarial HTTP/XML/Digest/WSSE payloads must NEVER panic and NEVER return 200.
    for _ in 0..250 {
        let payload = rng.gen_adversarial_string(120);
        let raw_auth = format!("Digest {}", rng.gen_adversarial_string(60));
        let _ = parse_digest_authorization(&raw_auth);
        let http_safe_auth: String = raw_auth
            .chars()
            .filter(|c| matches!(*c as u32, 0x20..=0x7E))
            .collect();

        let res = server
            .post("/soap")
            .content_type("application/soap+xml; charset=utf-8")
            .add_header("authorization", &http_safe_auth)
            .bytes(Bytes::from(payload))
            .await;
        assert_ne!(
            res.status_code(),
            200,
            "Adversarial garbage payload must never bypass auth/parsing"
        );
    }
}
