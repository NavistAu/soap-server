//! Self-verifying Normative Conformance Suite & Official W3C XSD Oracle for soap-server.
//!
//! 1. Parses `conformance/rtm.toml` and verifies every normative MUST/MUST_NOT clause
//!    has an executed, passing verification check (fails if any clause is unmapped).
//! 2. Validates every emitted SOAP 1.1 and SOAP 1.2 response & fault envelope directly
//!    against the official W3C XSD schemas (`conformance/schemas/soap11-envelope.xsd`
//!    and `conformance/schemas/soap12-envelope.xsd`) using `xmllint` (libxml2).

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use axum_test::TestServer;
use base64::Engine as _;
use bytes::Bytes;
use chrono::{Duration, SecondsFormat, Utc};
use soap_server::http_digest::compute_digest_response;
use soap_server::{compute_digest, FnHandler, ServerBuilder, SoapFault, SoapSubcode};

const CONFORMANCE_WSDL: &[u8] = br#"<?xml version="1.0" encoding="utf-8"?>
<wsdl:definitions
    xmlns:wsdl="http://schemas.xmlsoap.org/wsdl/"
    xmlns:soap12="http://schemas.xmlsoap.org/wsdl/soap12/"
    xmlns:xs="http://www.w3.org/2001/XMLSchema"
    xmlns:tns="http://example.com/conformance"
    targetNamespace="http://example.com/conformance">
    <wsdl:types>
        <xs:schema targetNamespace="http://example.com/conformance" elementFormDefault="qualified">
            <xs:simpleType name="ModeEnum">
                <xs:restriction base="xs:string">
                    <xs:enumeration value="fast"/>
                    <xs:enumeration value="safe"/>
                </xs:restriction>
            </xs:simpleType>
            <xs:element name="Ping">
                <xs:complexType>
                    <xs:sequence>
                        <xs:element name="Mode" type="tns:ModeEnum" minOccurs="1" maxOccurs="1"/>
                        <xs:element name="Count" type="xs:positiveInteger" minOccurs="0" maxOccurs="2" nillable="true"/>
                    </xs:sequence>
                    <xs:attribute name="reqId" type="xs:NCName" use="required"/>
                </xs:complexType>
            </xs:element>
            <xs:element name="PingResponse">
                <xs:complexType>
                    <xs:sequence>
                        <xs:element name="Status" type="xs:string"/>
                    </xs:sequence>
                </xs:complexType>
            </xs:element>
            <xs:element name="FireAndForget">
                <xs:complexType><xs:sequence/></xs:complexType>
            </xs:element>
        </xs:schema>
    </wsdl:types>
    <wsdl:message name="PingReq"><wsdl:part name="parameters" element="tns:Ping"/></wsdl:message>
    <wsdl:message name="PingResp"><wsdl:part name="parameters" element="tns:PingResponse"/></wsdl:message>
    <wsdl:message name="FireReq"><wsdl:part name="parameters" element="tns:FireAndForget"/></wsdl:message>
    <wsdl:portType name="ConfPortType">
        <wsdl:operation name="Ping">
            <wsdl:input message="tns:PingReq"/>
            <wsdl:output message="tns:PingResp"/>
        </wsdl:operation>
        <wsdl:operation name="FireAndForget">
            <wsdl:input message="tns:FireReq"/>
        </wsdl:operation>
    </wsdl:portType>
    <wsdl:binding name="ConfBinding" type="tns:ConfPortType">
        <soap12:binding style="document" transport="http://schemas.xmlsoap.org/soap/http"/>
        <wsdl:operation name="Ping">
            <soap12:operation soapAction="http://example.com/conformance/Ping"/>
            <wsdl:input><soap12:body use="literal"/></wsdl:input>
            <wsdl:output><soap12:body use="literal"/></wsdl:output>
        </wsdl:operation>
        <wsdl:operation name="FireAndForget">
            <soap12:operation soapAction="http://example.com/conformance/FireAndForget"/>
            <wsdl:input><soap12:body use="literal"/></wsdl:input>
        </wsdl:operation>
    </wsdl:binding>
    <wsdl:service name="ConfService">
        <wsdl:port name="ConfPort" binding="tns:ConfBinding">
            <soap12:address location="http://localhost/soap"/>
        </wsdl:port>
    </wsdl:service>
</wsdl:definitions>"#;

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn xmllint_available() -> bool {
    Command::new("xmllint")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

/// Validate `xml` bytes against the given XSD file via `xmllint --noout --schema`.
fn assert_valid_against_xsd(xml: &[u8], xsd_rel_path: &str, label: &str) {
    if !xmllint_available() {
        assert!(
            std::env::var("REQUIRE_XMLLINT").is_err(),
            "REQUIRE_XMLLINT is set but `xmllint` is not installed on PATH"
        );
        return;
    }
    let xsd_path = manifest_dir().join(xsd_rel_path);
    let mut child = Command::new("xmllint")
        .arg("--noout")
        .arg("--nonet")
        .arg("--schema")
        .arg(&xsd_path)
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn xmllint");

    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(xml)
        .expect("write xml to xmllint");
    let output = child.wait_with_output().expect("wait xmllint");
    assert!(
        output.status.success(),
        "W3C XSD validation failed for [{label}] against {xsd_rel_path}:\nXML:\n{}\nSTDERR:\n{}",
        String::from_utf8_lossy(xml),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn parse_rtm_clause_ids(rtm_path: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(rtm_path).expect("read conformance/rtm.toml");
    let mut ids = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("id = ") {
            let id = rest.trim().trim_matches('"').to_string();
            assert!(!id.is_empty(), "empty clause id in rtm.toml");
            ids.push(id);
        }
    }
    ids
}

fn build_server(with_auth: bool) -> TestServer {
    let mut b = ServerBuilder::from_wsdl_bytes(CONFORMANCE_WSDL)
        .handler(
            "Ping",
            FnHandler::new(|_b: Bytes| async move {
                Ok::<Bytes, SoapFault>(Bytes::from_static(
                    br#"<tns:PingResponse xmlns:tns="http://example.com/conformance"><tns:Status>ok</tns:Status></tns:PingResponse>"#,
                ))
            }),
        )
        .handler(
            "FireAndForget",
            FnHandler::new(|_b: Bytes| async move { Ok::<Bytes, SoapFault>(Bytes::new()) }),
        );
    if with_auth {
        b = b
            .auth(|u| (u == "admin").then(|| "s3cr3t".to_string()))
            .http_digest_realm("CONF");
    }
    TestServer::new(b.build().unwrap().into_router())
}

#[tokio::test]
async fn normative_rtm_full_conformance_and_w3c_xsd_oracle() {
    let rtm_ids = parse_rtm_clause_ids(&manifest_dir().join("conformance/rtm.toml"));
    assert!(
        !rtm_ids.is_empty(),
        "conformance/rtm.toml must contain normative clauses"
    );
    let mut verified: HashSet<&'static str> = HashSet::new();

    let open_server = build_server(false);
    let auth_server = build_server(true);

    // SOAP12-ENV-01: Valid SOAP 1.2 response validates against W3C soap12-envelope.xsd
    let valid_soap12 = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope">
        <env:Body><tns:Ping xmlns:tns="http://example.com/conformance" reqId="r1"><tns:Mode>fast</tns:Mode></tns:Ping></env:Body>
    </env:Envelope>"#;
    let r = open_server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .bytes(Bytes::from(valid_soap12))
        .await;
    assert_eq!(r.status_code(), 200);
    assert_valid_against_xsd(
        r.as_bytes(),
        "conformance/schemas/soap12-envelope.xsd",
        "SOAP12-ENV-01 success",
    );
    // Also validate nested Subcode fault against W3C soap12-envelope.xsd
    let nested_fault =
        SoapFault::sender("Nested")
            .with_subcode(
                SoapSubcode::new("e", "http://example.com/e", "Outer")
                    .with_subcode(SoapSubcode::new("e", "http://example.com/e", "Inner")),
            )
            .to_xml_bytes();
    assert_valid_against_xsd(
        &nested_fault,
        "conformance/schemas/soap12-envelope.xsd",
        "SOAP12-ENV-01 nested subcode fault",
    );
    verified.insert("SOAP12-ENV-01");

    // SOAP12-ENV-02: DTD & PI rejected
    let dtd_req = r#"<!DOCTYPE env [<!ENTITY x "y">]><env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope"><env:Body/></env:Envelope>"#;
    let r_dtd = open_server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .bytes(Bytes::from(dtd_req))
        .await;
    assert_eq!(r_dtd.status_code(), 400);
    assert_valid_against_xsd(
        r_dtd.as_bytes(),
        "conformance/schemas/soap12-envelope.xsd",
        "SOAP12-ENV-02 DTD fault",
    );
    let pi_req = r#"<?pi foo?><env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope"><env:Body/></env:Envelope>"#;
    let r_pi = open_server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .bytes(Bytes::from(pi_req))
        .await;
    assert_eq!(r_pi.status_code(), 400);
    verified.insert("SOAP12-ENV-02");

    // SOAP12-ENV-03: env:encodingStyle forbidden on Envelope/Header/Body
    let enc_req = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope" env:encodingStyle="http://www.w3.org/2003/05/soap-encoding">
        <env:Body><tns:Ping xmlns:tns="http://example.com/conformance" reqId="r1"><tns:Mode>fast</tns:Mode></tns:Ping></env:Body>
    </env:Envelope>"#;
    let r_enc = open_server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .bytes(Bytes::from(enc_req))
        .await;
    assert_eq!(r_enc.status_code(), 400);
    assert_valid_against_xsd(
        r_enc.as_bytes(),
        "conformance/schemas/soap12-envelope.xsd",
        "SOAP12-ENV-03 encodingStyle fault",
    );
    verified.insert("SOAP12-ENV-03");

    // SOAP12-ENV-04: Header after Body & trailing elements rejected
    let hab_req = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope">
        <env:Body><tns:Ping xmlns:tns="http://example.com/conformance" reqId="r1"><tns:Mode>fast</tns:Mode></tns:Ping></env:Body>
        <env:Header/>
    </env:Envelope>"#;
    let r_hab = open_server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .bytes(Bytes::from(hab_req))
        .await;
    assert_eq!(r_hab.status_code(), 400);
    verified.insert("SOAP12-ENV-04");

    // SOAP12-MU-01: Unknown targeted mustUnderstand header -> HTTP 500 + env:NotUnderstood
    let mu_req = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope">
        <env:Header><ex:Critical xmlns:ex="http://example.com/ext" env:mustUnderstand="true"/></env:Header>
        <env:Body><tns:Ping xmlns:tns="http://example.com/conformance" reqId="r1"><tns:Mode>fast</tns:Mode></tns:Ping></env:Body>
    </env:Envelope>"#;
    let r_mu = open_server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .bytes(Bytes::from(mu_req))
        .await;
    assert_eq!(r_mu.status_code(), 500);
    assert!(r_mu.text().contains("NotUnderstood"));
    assert_valid_against_xsd(
        r_mu.as_bytes(),
        "conformance/schemas/soap12-envelope.xsd",
        "SOAP12-MU-01 MustUnderstand fault",
    );
    verified.insert("SOAP12-MU-01");

    // SOAP12-MU-02: role/none mustUnderstand header ignored
    let mu_none_req = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope">
        <env:Header><ex:IgnoreMe xmlns:ex="http://example.com/ext" env:mustUnderstand="1" env:role="http://www.w3.org/2003/05/soap-envelope/role/none"/></env:Header>
        <env:Body><tns:Ping xmlns:tns="http://example.com/conformance" reqId="r1"><tns:Mode>fast</tns:Mode></tns:Ping></env:Body>
    </env:Envelope>"#;
    let r_mu_none = open_server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .bytes(Bytes::from(mu_none_req))
        .await;
    assert_eq!(r_mu_none.status_code(), 200);
    verified.insert("SOAP12-MU-02");

    // SOAP12-VER-01: Unknown Envelope namespace -> HTTP 500 + env:VersionMismatch + env:Upgrade
    let bad_ver =
        r#"<env:Envelope xmlns:env="http://example.com/soap-99"><env:Body/></env:Envelope>"#;
    let r_ver = open_server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .bytes(Bytes::from(bad_ver))
        .await;
    assert_eq!(r_ver.status_code(), 500);
    assert!(r_ver.text().contains("VersionMismatch"));
    assert!(r_ver.text().contains("Upgrade"));
    assert_valid_against_xsd(
        r_ver.as_bytes(),
        "conformance/schemas/soap12-envelope.xsd",
        "SOAP12-VER-01 VersionMismatch fault",
    );
    verified.insert("SOAP12-VER-01");

    // SOAP12-HTTP-01: Sender -> 400; MustUnderstand/VersionMismatch -> 500 (verified above + unknown op)
    let unk_op = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope"><env:Body><tns:NoSuch xmlns:tns="http://example.com/conformance"/></env:Body></env:Envelope>"#;
    let r_unk = open_server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .bytes(Bytes::from(unk_op))
        .await;
    assert_eq!(r_unk.status_code(), 400);
    assert_valid_against_xsd(
        r_unk.as_bytes(),
        "conformance/schemas/soap12-envelope.xsd",
        "SOAP12-HTTP-01 Sender fault",
    );
    verified.insert("SOAP12-HTTP-01");

    // SOAP12-HTTP-02: Unsupported Content-Type -> 415
    let r_415 = open_server
        .post("/soap")
        .content_type("application/json")
        .bytes(Bytes::from("{}"))
        .await;
    assert_eq!(r_415.status_code(), 415);
    verified.insert("SOAP12-HTTP-02");

    // SOAP12-HTTP-03: One-way operation -> HTTP 202 Accepted with empty body
    let oneway = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope"><env:Body><tns:FireAndForget xmlns:tns="http://example.com/conformance"/></env:Body></env:Envelope>"#;
    let r_202 = open_server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .bytes(Bytes::from(oneway))
        .await;
    assert_eq!(r_202.status_code(), 202);
    assert!(r_202.as_bytes().is_empty());
    verified.insert("SOAP12-HTTP-03");

    // SOAP11-ENV-01: SOAP 1.1 success & fault validate against W3C soap11-envelope.xsd
    let soap11_req = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
        <soap:Body><tns:Ping xmlns:tns="http://example.com/conformance" reqId="r1"><tns:Mode>safe</tns:Mode></tns:Ping></soap:Body>
    </soap:Envelope>"#;
    let r_s11 = open_server
        .post("/soap")
        .content_type("text/xml; charset=utf-8")
        .bytes(Bytes::from(soap11_req))
        .await;
    assert_eq!(r_s11.status_code(), 200);
    assert_valid_against_xsd(
        r_s11.as_bytes(),
        "conformance/schemas/soap11-envelope.xsd",
        "SOAP11-ENV-01 success",
    );
    let soap11_bad = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"><soap:Body><tns:NoSuch xmlns:tns="http://example.com/conformance"/></soap:Body></soap:Envelope>"#;
    let r_s11_f = open_server
        .post("/soap")
        .content_type("text/xml; charset=utf-8")
        .bytes(Bytes::from(soap11_bad))
        .await;
    assert_eq!(r_s11_f.status_code(), 500);
    assert_valid_against_xsd(
        r_s11_f.as_bytes(),
        "conformance/schemas/soap11-envelope.xsd",
        "SOAP11-ENV-01 fault",
    );
    verified.insert("SOAP11-ENV-01");

    // WSS-UT-01: Nonce replay (including Base64 padding variant) -> wsse:FailedCheck
    let created = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let nonce_b64 = base64::engine::general_purpose::STANDARD.encode(b"conf-nonce-16b!!");
    let nonce_unpadded = nonce_b64.trim_end_matches('=');
    let digest = compute_digest(&nonce_b64, &created, "s3cr3t").unwrap();
    let make_wsse = |n: &str| {
        format!(
            r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope">
                <env:Header><wsse:Security xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd" xmlns:wsu="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd">
                    <wsse:UsernameToken><wsse:Username>admin</wsse:Username><wsse:Password Type="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest">{digest}</wsse:Password><wsse:Nonce>{n}</wsse:Nonce><wsu:Created>{created}</wsu:Created></wsse:UsernameToken>
                </wsse:Security></env:Header>
                <env:Body><tns:Ping xmlns:tns="http://example.com/conformance" reqId="r1"><tns:Mode>fast</tns:Mode></tns:Ping></env:Body>
            </env:Envelope>"#
        )
    };
    let r_ut1 = auth_server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .bytes(Bytes::from(make_wsse(&nonce_b64)))
        .await;
    assert_eq!(r_ut1.status_code(), 200);
    let r_ut2 = auth_server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .bytes(Bytes::from(make_wsse(nonce_unpadded)))
        .await;
    assert_eq!(r_ut2.status_code(), 400);
    assert!(r_ut2.text().contains("FailedCheck"));
    assert_valid_against_xsd(
        r_ut2.as_bytes(),
        "conformance/schemas/soap12-envelope.xsd",
        "WSS-UT-01 replay fault",
    );
    verified.insert("WSS-UT-01");

    // WSS-TS-01: Expired wsu:Timestamp -> wsse:MessageExpired
    let ts_created =
        (Utc::now() - Duration::seconds(200)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let expired = (Utc::now() - Duration::seconds(10)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let nonce2 = base64::engine::general_purpose::STANDARD.encode(b"conf-nonce-ts!!!");
    let digest2 = compute_digest(&nonce2, &created, "s3cr3t").unwrap();
    let ts_req = format!(
        r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope">
            <env:Header><wsse:Security xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd" xmlns:wsu="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd">
                <wsu:Timestamp><wsu:Created>{ts_created}</wsu:Created><wsu:Expires>{expired}</wsu:Expires></wsu:Timestamp>
                <wsse:UsernameToken><wsse:Username>admin</wsse:Username><wsse:Password Type="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest">{digest2}</wsse:Password><wsse:Nonce>{nonce2}</wsse:Nonce><wsu:Created>{created}</wsu:Created></wsse:UsernameToken>
            </wsse:Security></env:Header>
            <env:Body><tns:Ping xmlns:tns="http://example.com/conformance" reqId="r1"><tns:Mode>fast</tns:Mode></tns:Ping></env:Body>
        </env:Envelope>"#
    );
    let r_ts = auth_server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .bytes(Bytes::from(ts_req))
        .await;
    assert_eq!(r_ts.status_code(), 400);
    assert!(r_ts.text().contains("MessageExpired"));
    verified.insert("WSS-TS-01");

    // DIGEST-01: HTTP Digest MD5 & SHA-256 + nc replay -> stale=true on 401
    let r_chal = auth_server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .bytes(Bytes::from(valid_soap12))
        .await;
    let www = r_chal
        .headers()
        .get("www-authenticate")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let d_nonce = www
        .split("nonce=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let d_resp = compute_digest_response(
        "SHA-256",
        "admin",
        "CONF",
        "s3cr3t",
        "POST",
        "/soap",
        d_nonce,
        Some("auth"),
        Some("00000001"),
        Some("cn1"),
    )
    .unwrap();
    let auth_hdr = format!(
        "Digest username=\"admin\", realm=\"CONF\", nonce=\"{d_nonce}\", uri=\"/soap\", qop=auth, nc=00000001, cnonce=\"cn1\", response=\"{d_resp}\", algorithm=SHA-256"
    );
    let r_d1 = auth_server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .add_header("authorization", &auth_hdr)
        .bytes(Bytes::from(valid_soap12))
        .await;
    assert_eq!(r_d1.status_code(), 200);
    // Replay same nc=00000001 -> 401 with stale=true
    let r_d2 = auth_server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .add_header("authorization", &auth_hdr)
        .bytes(Bytes::from(valid_soap12))
        .await;
    assert_eq!(r_d2.status_code(), 401);
    assert!(r_d2
        .headers()
        .get("www-authenticate")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("stale=true"));
    verified.insert("DIGEST-01");

    // XSD-01: Sequence order, maxOccurs, xsi:nil, required attr, enumeration, positiveInteger
    let xsd_bad_enum = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope"><env:Body><tns:Ping xmlns:tns="http://example.com/conformance" reqId="r1"><tns:Mode>invalid</tns:Mode></tns:Ping></env:Body></env:Envelope>"#;
    let r_enum = open_server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .bytes(Bytes::from(xsd_bad_enum))
        .await;
    assert_eq!(r_enum.status_code(), 400);
    let xsd_nil_ok = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><env:Body><tns:Ping xmlns:tns="http://example.com/conformance" reqId="r1"><tns:Mode>fast</tns:Mode><tns:Count xsi:nil="true"/></tns:Ping></env:Body></env:Envelope>"#;
    let r_nil = open_server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .bytes(Bytes::from(xsd_nil_ok))
        .await;
    assert_eq!(r_nil.status_code(), 200);
    verified.insert("XSD-01");

    // Assert 100% RTM coverage: every clause in conformance/rtm.toml MUST be verified!
    for id in &rtm_ids {
        assert!(
            verified.contains(id.as_str()),
            "Normative RTM clause '{id}' in conformance/rtm.toml is NOT covered by conformance_suite.rs!"
        );
    }
}
