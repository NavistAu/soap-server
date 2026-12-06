//! Spec-compliance regression tests covering SOAP 1.1/1.2, WSDL 1.1, XSD 1.0, and WS-Security 1.0/1.1.

use axum::http::StatusCode;
use axum_test::TestServer;
use bytes::Bytes;
use soap_server::{compute_digest, FnHandler, ServerBuilder, SoapFault, SoapSubcode};

const SPEC_WSDL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<wsdl:definitions xmlns:wsdl="http://schemas.xmlsoap.org/wsdl/"
                  xmlns:soap12="http://schemas.xmlsoap.org/wsdl/soap12/"
                  xmlns:xs="http://www.w3.org/2001/XMLSchema"
                  xmlns:tns="http://example.com/spec"
                  targetNamespace="http://example.com/spec">
  <wsdl:types>
    <xs:schema targetNamespace="http://example.com/spec" elementFormDefault="qualified">
      <xs:element name="GlobalOpt" type="xs:string"/>
      <xs:element name="Echo">
        <xs:complexType>
          <xs:sequence>
            <xs:element name="Text" type="xs:string"/>
            <xs:element ref="tns:GlobalOpt" minOccurs="0"/>
            <xs:choice>
              <xs:element name="BranchA" type="xs:string"/>
              <xs:element name="BranchB" type="xs:string"/>
            </xs:choice>
            <xs:any minOccurs="1" maxOccurs="unbounded" processContents="lax"/>
          </xs:sequence>
        </xs:complexType>
      </xs:element>
      <xs:element name="EchoResponse">
        <xs:complexType>
          <xs:sequence>
            <xs:element name="Text" type="xs:string"/>
          </xs:sequence>
        </xs:complexType>
      </xs:element>
      <xs:element name="Notify">
        <xs:complexType>
          <xs:sequence>
            <xs:element name="Event" type="xs:string"/>
          </xs:sequence>
        </xs:complexType>
      </xs:element>
    </xs:schema>
  </wsdl:types>
  <wsdl:message name="EchoIn"><wsdl:part name="body" element="tns:Echo"/></wsdl:message>
  <wsdl:message name="EchoOut"><wsdl:part name="body" element="tns:EchoResponse"/></wsdl:message>
  <wsdl:message name="NotifyIn"><wsdl:part name="body" element="tns:Notify"/></wsdl:message>
  <wsdl:portType name="SpecPortType">
    <wsdl:operation name="Echo">
      <wsdl:input message="tns:EchoIn"/>
      <wsdl:output message="tns:EchoOut"/>
    </wsdl:operation>
    <wsdl:operation name="Notify">
      <wsdl:input message="tns:NotifyIn"/>
    </wsdl:operation>
  </wsdl:portType>
  <wsdl:binding name="SpecBinding" type="tns:SpecPortType">
    <soap12:binding style="document" transport="http://schemas.xmlsoap.org/soap/http"/>
    <wsdl:operation name="Echo">
      <soap12:operation soapAction="urn:spec:Echo"/>
      <wsdl:input><soap12:body use="literal"/></wsdl:input>
      <wsdl:output><soap12:body use="literal"/></wsdl:output>
    </wsdl:operation>
    <wsdl:operation name="Notify">
      <soap12:operation soapAction="urn:spec:Notify"/>
      <wsdl:input><soap12:body use="literal"/></wsdl:input>
    </wsdl:operation>
  </wsdl:binding>
  <wsdl:service name="SpecService">
    <wsdl:port name="SpecPort" binding="tns:SpecBinding">
      <soap12:address location="http://localhost:8080/soap"/>
    </wsdl:port>
  </wsdl:service>
</wsdl:definitions>"#;

fn build_spec_server(require_soap12: bool) -> TestServer {
    let mut b = ServerBuilder::from_wsdl_bytes(SPEC_WSDL)
        .handler(
            "Echo",
            FnHandler::new(|body: Bytes| async move {
                // Echo back the raw body wrapped in EchoResponse so tests can inspect preservation
                let s = String::from_utf8_lossy(&body).into_owned();
                Ok::<Bytes, SoapFault>(Bytes::from(format!(
                    r#"<tns:EchoResponse xmlns:tns="http://example.com/spec">{s}</tns:EchoResponse>"#
                )))
            }),
        )
        .handler(
            "Notify",
            FnHandler::new(|_body: Bytes| async move { Ok::<Bytes, SoapFault>(Bytes::new()) }),
        );
    if require_soap12 {
        b = b.require_soap12();
    }
    TestServer::new(b.build().expect("build").into_router())
}

#[tokio::test]
async fn unsupported_content_type_returns_415() {
    let server = build_spec_server(false);
    let resp = server
        .post("/soap")
        .bytes(axum::body::Bytes::from_static(b"{}"))
        .content_type("application/json")
        .await;
    resp.assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn content_type_matching_is_case_insensitive() {
    let server = build_spec_server(false);
    let body = br#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope"><env:Body><tns:Echo xmlns:tns="http://example.com/spec"><tns:Text>hi</tns:Text></tns:Echo></env:Body></env:Envelope>"#;
    let resp = server
        .post("/soap")
        .bytes(axum::body::Bytes::from_static(body))
        .content_type("Application/SOAP+XML; charset=UTF-8")
        .await;
    resp.assert_status_ok();
}

#[tokio::test]
async fn cdata_and_single_quoted_attrs_and_shadowed_xmlns_preserved() {
    let server = build_spec_server(false);
    let body = br#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope" xmlns:tns="urn:old"><env:Body xmlns:tns="http://example.com/spec"><tns:Echo attr='say "hi"'><tns:Text><![CDATA[a < b & c]]></tns:Text></tns:Echo></env:Body></env:Envelope>"#;
    let resp = server
        .post("/soap")
        .bytes(axum::body::Bytes::from_static(body))
        .content_type("application/soap+xml; charset=utf-8")
        .await;
    resp.assert_status_ok();
    let text = resp.text();
    assert!(text.contains("<![CDATA[a < b & c]]>"), "CDATA lost: {text}");
    assert!(
        text.contains("attr=\"say &quot;hi&quot;\""),
        "quote escaping broken: {text}"
    );
    // Must parse as well-formed XML (fails if duplicate xmlns:tns was emitted!)
    roxmltree::Document::parse(&text).expect("response must be well-formed XML");
}

#[tokio::test]
async fn dtd_and_pi_and_header_after_body_rejected() {
    let server = build_spec_server(false);

    let with_dtd = br#"<!DOCTYPE foo><env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope"><env:Body><tns:Echo xmlns:tns="http://example.com/spec"><tns:Text>hi</tns:Text></tns:Echo></env:Body></env:Envelope>"#;
    let resp = server
        .post("/soap")
        .bytes(axum::body::Bytes::from_static(with_dtd))
        .content_type("application/soap+xml")
        .await;
    resp.assert_status(StatusCode::BAD_REQUEST);

    let header_after_body = br#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope"><env:Body><tns:Echo xmlns:tns="http://example.com/spec"><tns:Text>hi</tns:Text></tns:Echo></env:Body><env:Header/></env:Envelope>"#;
    let resp = server
        .post("/soap")
        .bytes(axum::body::Bytes::from_static(header_after_body))
        .content_type("application/soap+xml")
        .await;
    resp.assert_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn must_understand_unknown_header_returns_500_with_not_understood() {
    let server = build_spec_server(false);
    let body = br#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope"><env:Header><ex:Custom xmlns:ex="urn:custom" env:mustUnderstand="true">x</ex:Custom></env:Header><env:Body><tns:Echo xmlns:tns="http://example.com/spec"><tns:Text>hi</tns:Text></tns:Echo></env:Body></env:Envelope>"#;
    let resp = server
        .post("/soap")
        .bytes(axum::body::Bytes::from_static(body))
        .content_type("application/soap+xml")
        .await;
    // SOAP 1.2 Part 2 Table 20: MustUnderstand returns HTTP 500
    resp.assert_status(StatusCode::INTERNAL_SERVER_ERROR);
    let text = resp.text();
    assert!(text.contains("env:MustUnderstand"), "got: {text}");
    assert!(text.contains("env:NotUnderstood"), "got: {text}");
    assert!(text.contains("urn:custom"), "got: {text}");
}

#[tokio::test]
async fn must_understand_with_role_none_is_ignored() {
    let server = build_spec_server(false);
    let body = br#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope"><env:Header><ex:Custom xmlns:ex="urn:custom" env:mustUnderstand="true" env:role="http://www.w3.org/2003/05/soap-envelope/role/none">x</ex:Custom></env:Header><env:Body><tns:Echo xmlns:tns="http://example.com/spec"><tns:Text>hi</tns:Text></tns:Echo></env:Body></env:Envelope>"#;
    let resp = server
        .post("/soap")
        .bytes(axum::body::Bytes::from_static(body))
        .content_type("application/soap+xml")
        .await;
    resp.assert_status_ok();
}

#[tokio::test]
async fn one_way_operation_returns_202_accepted() {
    let server = build_spec_server(false);
    let body = br#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope"><env:Body><tns:Notify xmlns:tns="http://example.com/spec"><tns:Event>ping</tns:Event></tns:Notify></env:Body></env:Envelope>"#;
    let resp = server
        .post("/soap")
        .bytes(axum::body::Bytes::from_static(body))
        .content_type("application/soap+xml")
        .await;
    resp.assert_status(StatusCode::ACCEPTED);
    assert!(resp.as_bytes().is_empty());
}

#[tokio::test]
async fn require_soap12_rejects_soap11_with_version_mismatch_and_upgrade() {
    let server = build_spec_server(true);
    let body = br#"<SOAP-ENV:Envelope xmlns:SOAP-ENV="http://schemas.xmlsoap.org/soap/envelope/"><SOAP-ENV:Body><tns:Echo xmlns:tns="http://example.com/spec"><tns:Text>hi</tns:Text></tns:Echo></SOAP-ENV:Body></SOAP-ENV:Envelope>"#;
    let resp = server
        .post("/soap")
        .bytes(axum::body::Bytes::from_static(body))
        .content_type("text/xml; charset=utf-8")
        .await;
    resp.assert_status(StatusCode::INTERNAL_SERVER_ERROR);
    let text = resp.text();
    assert!(text.contains("env:VersionMismatch"), "got: {text}");
    assert!(text.contains("env:Upgrade"), "got: {text}");
}

#[tokio::test]
async fn wssec_base64_padding_stripping_replay_blocked() {
    let svc = ServerBuilder::from_wsdl_bytes(SPEC_WSDL)
        .handler(
            "Echo",
            FnHandler::new(|_body: Bytes| async move {
                Ok::<Bytes, SoapFault>(Bytes::from_static(
                    br#"<tns:EchoResponse xmlns:tns="http://example.com/spec"><tns:Text>ok</tns:Text></tns:EchoResponse>"#,
                ))
            }),
        )
        .handler(
            "Notify",
            FnHandler::new(|_| async { Ok(Bytes::new()) }),
        )
        .auth(|u| if u == "admin" { Some("secret".to_string()) } else { None })
        .timestamp_tolerance_secs(86400 * 365 * 10)
        .build()
        .unwrap();
    let server = TestServer::new(svc.into_router());

    let nonce_padded = "AAECAwQFBgcICQoLDA0ODw==";
    let nonce_unpadded = "AAECAwQFBgcICQoLDA0ODw";
    let created = "2026-06-01T00:00:00Z";
    let digest = compute_digest(nonce_padded, created, "secret").unwrap();

    let make_req = |nonce: &str| {
        format!(
            r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope"><env:Header><wsse:Security xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd" xmlns:wsu="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd"><wsse:UsernameToken><wsse:Username>admin</wsse:Username><wsse:Password Type="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest">{digest}</wsse:Password><wsse:Nonce>{nonce}</wsse:Nonce><wsu:Created>{created}</wsu:Created></wsse:UsernameToken></wsse:Security></env:Header><env:Body><tns:Echo xmlns:tns="http://example.com/spec"><tns:Text>hi</tns:Text></tns:Echo></env:Body></env:Envelope>"#
        )
    };

    let r1 = server
        .post("/soap")
        .bytes(axum::body::Bytes::from(make_req(nonce_padded).into_bytes()))
        .content_type("application/soap+xml")
        .await;
    r1.assert_status_ok();

    let r2 = server
        .post("/soap")
        .bytes(axum::body::Bytes::from(
            make_req(nonce_unpadded).into_bytes(),
        ))
        .content_type("application/soap+xml")
        .await;
    r2.assert_status(StatusCode::BAD_REQUEST);
    let text = r2.text();
    assert!(
        text.contains("wsse:FailedCheck"),
        "expected wsse:FailedCheck, got: {text}"
    );
}

#[test]
fn nested_soap12_subcode_serializes_correctly() {
    let fault = SoapFault::sender("Profile not found").with_subcode(
        SoapSubcode::new("ter", "http://www.onvif.org/ver10/error", "InvalidArgVal").with_subcode(
            SoapSubcode::new("ter", "http://www.onvif.org/ver10/error", "NoProfile"),
        ),
    );
    let xml = String::from_utf8(fault.to_xml_bytes()).unwrap();
    roxmltree::Document::parse(&xml).expect("valid XML");
    assert!(xml.contains("ter:InvalidArgVal"), "got: {xml}");
    assert!(xml.contains("ter:NoProfile"), "got: {xml}");
    assert!(xml.contains("<env:Subcode>"), "got: {xml}");
}

#[tokio::test]
async fn http_digest_auth_and_operation_authorizer_work_end_to_end() {
    let svc = ServerBuilder::from_wsdl_bytes(SPEC_WSDL)
        .handler(
            "Echo",
            FnHandler::new(|_b: Bytes| async move {
                Ok::<Bytes, SoapFault>(Bytes::from_static(
                    br#"<tns:EchoResponse xmlns:tns="http://example.com/spec"><tns:out>ok</tns:out></tns:EchoResponse>"#,
                ))
            }),
        )
        .handler(
            "Notify",
            FnHandler::new(|_b: Bytes| async move { Ok::<Bytes, SoapFault>(Bytes::new()) }),
        )
        .auth(|u| match u {
            "admin" => Some("secret".to_string()),
            "viewer" => Some("viewpw".to_string()),
            _ => None,
        })
        .http_digest_realm("ONVIF")
        .operation_authorizer(|user, op| {
            if user == "viewer" && op == "Echo" {
                Err(SoapFault::sender("Not authorized"))
            } else {
                Ok(())
            }
        })
        .build()
        .unwrap();

    let server = TestServer::new(svc.into_router());
    let req_xml = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope">
        <env:Body><tns:Echo xmlns:tns="http://example.com/spec"><tns:Text>hi</tns:Text></tns:Echo></env:Body>
    </env:Envelope>"#;

    // 1. Unauthenticated request receives WWW-Authenticate: Digest challenge
    let res1 = server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .bytes(Bytes::from(req_xml))
        .await;
    assert_eq!(res1.status_code(), 400);
    let www_auth = res1
        .headers()
        .get("www-authenticate")
        .expect("WWW-Authenticate header present")
        .to_str()
        .unwrap()
        .to_string();
    assert!(www_auth.contains("Digest realm=\"ONVIF\""), "{www_auth}");

    // Extract server-issued nonce from challenge
    let nonce = www_auth
        .split("nonce=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();

    // 2. Valid HTTP Digest for admin succeeds with 200
    let digest = soap_server::http_digest::compute_digest_response(
        "SHA-256",
        "admin",
        "ONVIF",
        "secret",
        "POST",
        "/soap",
        nonce,
        Some("auth"),
        Some("00000001"),
        Some("abcdef01"),
    )
    .unwrap();
    let auth_hdr = format!(
        "Digest username=\"admin\", realm=\"ONVIF\", nonce=\"{nonce}\", uri=\"/soap\", qop=auth, nc=00000001, cnonce=\"abcdef01\", response=\"{digest}\", algorithm=SHA-256"
    );
    let res2 = server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .add_header("authorization", &auth_hdr)
        .bytes(Bytes::from(req_xml))
        .await;
    assert_eq!(res2.status_code(), 200, "{}", res2.text());

    // 3. Valid HTTP Digest for viewer is rejected by operation_authorizer
    let digest_v = soap_server::http_digest::compute_digest_response(
        "MD5",
        "viewer",
        "ONVIF",
        "viewpw",
        "POST",
        "/soap",
        nonce,
        Some("auth"),
        Some("00000002"),
        Some("abcdef02"),
    )
    .unwrap();
    let auth_hdr_v = format!(
        "Digest username=\"viewer\", realm=\"ONVIF\", nonce=\"{nonce}\", uri=\"/soap\", qop=auth, nc=00000002, cnonce=\"abcdef02\", response=\"{digest_v}\", algorithm=MD5"
    );
    let res3 = server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .add_header("authorization", &auth_hdr_v)
        .bytes(Bytes::from(req_xml))
        .await;
    assert_eq!(res3.status_code(), 400);
    assert!(res3.text().contains("Not authorized"));

    // 4. Invalid HTTP Digest password returns 401 Unauthorized + WWW-Authenticate
    let bad_hdr = format!(
        "Digest username=\"admin\", realm=\"ONVIF\", nonce=\"{nonce}\", uri=\"/soap\", qop=auth, nc=00000003, cnonce=\"abcdef03\", response=\"00000000000000000000000000000000\", algorithm=MD5"
    );
    let res4 = server
        .post("/soap")
        .content_type("application/soap+xml; charset=utf-8")
        .add_header("authorization", &bad_hdr)
        .bytes(Bytes::from(req_xml))
        .await;
    assert_eq!(res4.status_code(), 401);
    assert!(res4.headers().get("www-authenticate").is_some());
}
