# soap-server

A WSDL-driven SOAP 1.1/1.2 server library for Rust, built on top of [axum](https://docs.rs/axum).

Provide a WSDL file, register async handler closures for each operation, and get a
SOAP 1.1/1.2 endpoint with no boilerplate envelope handling. `soap-server` is a
transport + dispatch layer (not a code generator or full XSD validator) — see
[Capabilities & Limitations](https://navistau.github.io/soap-server/capabilities.html)
for exactly what it does and does not do.

[![crates.io](https://img.shields.io/crates/v/soap-server.svg)](https://crates.io/crates/soap-server)
[![docs.rs](https://img.shields.io/docsrs/soap-server)](https://docs.rs/soap-server)
[![MSRV](https://img.shields.io/crates/msrv/soap-server.svg)](https://crates.io/crates/soap-server)
[![license](https://img.shields.io/crates/l/soap-server.svg)](https://github.com/NavistAu/soap-server#license)

---

## Features

- **SOAP 1.1 and 1.2** — full HTTP binding compliance (`415` unsupported media type, `400` SOAP 1.2 `Sender` faults, `500` `Receiver`/`MustUnderstand`/`VersionMismatch` & SOAP 1.1 faults, `202 Accepted` one-way ops), `mustUnderstand`/`NotUnderstood`, `VersionMismatch`/`Upgrade`, recursive `<env:Subcode>`, and optional `.require_soap12()`.
- **WSDL-driven dispatch** — operations are discovered from the WSDL at server build time.
  Registering a handler for an operation name that does not exist in the WSDL causes
  `.build()` to return `Err` — no runtime panics on misnamed operations.
- **WS-Security & HTTP Digest** — supports WS-Security `UsernameToken` (`PasswordDigest` and
  `PasswordText`) with raw-byte nonce replay protection and `<wsu:Timestamp>` validation,
  RFC 2617/7616 HTTP Digest (`MD5`/`SHA-256`, `qop="auth"`, `nc` monotonicity), and
  per-operation `.operation_authorizer(...)` RBAC hooks.
- **Recursive XSD 1.0 validation** — validates `minOccurs`/`maxOccurs`, `<xs:sequence>`
  ordering, `xsi:nil`/`nillable`, required/prohibited/fixed attributes, nested types,
  `<xs:simpleType>` facets, and built-in XSD 1.0 lexical types before the handler is called.

---

## Installation

```sh
cargo add soap-server
cargo add tokio --features full
```

`soap-server` runs on a [Tokio](https://tokio.rs) runtime; adding `tokio` with the
`full` feature is the simplest way to provide one.

---

## Quick Start

```rust,no_run
use soap_server::{FnHandler, ServerBuilder, SoapFault};
use bytes::Bytes;

#[tokio::main]
async fn main() {
    let svc = ServerBuilder::from_wsdl_file("path/to/service.wsdl")
        .handler(
            "MyOperation",
            FnHandler::new(|_body: Bytes| async move {
                // Parse body, call business logic, return response XML bytes.
                Ok::<Bytes, SoapFault>(Bytes::from(
                    r#"<MyOperationResponse xmlns="urn:example"/>"#,
                ))
            }),
        )
        .build()
        .expect("WSDL build failed");

    let router = svc.into_router();
    let listener = tokio::net::TcpListener::bind("0.0.0.0:8080").await.unwrap();
    axum::serve(listener, router).await.unwrap();
}
```

- `ServerBuilder::from_wsdl_file` loads and parses the WSDL. The builder also accepts raw
  bytes or a custom `WsdlLoader` implementation.
- `.handler("MyOperation", ...)` registers an async handler. The `Bytes` your closure
  receives is the SOAP Body's first child element as self-contained XML (ancestor namespace
  declarations are re-emitted on the fragment root). Return `Ok(Bytes)` with the response
  body element (no enclosing envelope needed) or `Err(SoapFault)`.
- `.build()` validates all registered operation names against the WSDL and returns
  `Result<SoapService, BuildError>`.
- `svc.into_router()` returns an `axum::Router` mounted at the URL from the WSDL
  `<service><port address>` element.

---

## WS-Security

Call `.auth(...)` on the builder to require `UsernameToken` authentication on all
operations:

```rust,no_run
use soap_server::{FnHandler, ServerBuilder, SoapFault};
use bytes::Bytes;

#[tokio::main]
async fn main() {
    let svc = ServerBuilder::from_wsdl_file("path/to/service.wsdl")
        .auth(|username: &str| -> Option<String> {
            match username {
                "admin" => Some("s3cr3t".to_string()),
                _ => None,
            }
        })
        .auth_bypass(["GetSystemDateAndTime"])
        .handler(
            "MyOperation",
            FnHandler::new(|_body: Bytes| async move {
                Ok::<Bytes, SoapFault>(Bytes::from(
                    r#"<MyOperationResponse xmlns="urn:example"/>"#,
                ))
            }),
        )
        .build()
        .expect("WSDL build failed");

    let router = svc.into_router();
    let listener = tokio::net::TcpListener::bind("0.0.0.0:8080").await.unwrap();
    axum::serve(listener, router).await.unwrap();
}
```

- The `.auth` closure receives the username from `<wsse:UsernameToken>` and returns the
  expected plaintext password (`None` to deny). Digest comparison is performed internally
  with constant-time equality.
- Both `PasswordText` and `PasswordDigest` (`Base64(SHA-1(nonce + created + password))`)
  are accepted.
- Nonce replay detection uses a rotating in-memory cache with a default window of 300 s.
  Timestamp freshness is enforced to ±300 s.
- `.auth_bypass(["..."])` exempts named operations from the security header requirement
  (useful for clock-sync or discovery operations).
- Operations with a missing or invalid `<wsse:Security>` header receive a `wsse:*` `Sender` fault.
- Call `.http_digest_realm("MyRealm")` to also accept RFC 2617/7616 HTTP Digest (`MD5` and `SHA-256`)
  using the same `.auth(...)` credential lookup, and `.operation_authorizer(|user, op| ...)` to
  enforce per-operation access control.

---

## Specification Conformance & Verification

- **Normative W3C XSD Oracle** (`tests/conformance_suite.rs` + `conformance/rtm.toml`): maps
  normative SOAP 1.1/1.2, WS-Security, HTTP Digest, and XSD 1.0 clauses 1:1 to tests and
  validates emitted SOAP 1.1 & 1.2 envelopes and faults directly against the official W3C
  envelope XSDs via `xmllint` (hard-gated in CI with `REQUIRE_XMLLINT=1`).
- **Formal Invariant & State-Machine Proofs** (`tests/formal_invariants.rs` + Kani harnesses):
  property-based and state-machine proofs for XML 1.0 escaping safety, WS-Security nonce replay
  resistance across Base64 padding variants, HTTP Digest `nc` monotonicity, and parser
  panic-freedom, plus scheduled Kani bounded model checking.

---

## Multi-WSDL / Multi-Service

Build each service separately and merge the resulting `axum::Router` instances. Each router
mounts at its own path derived from the respective WSDL:

```rust,no_run
use soap_server::ServerBuilder;

async fn example() -> Result<(), Box<dyn std::error::Error>> {
    let svc_a = ServerBuilder::from_wsdl_file("a.wsdl").build()?.into_router();
    let svc_b = ServerBuilder::from_wsdl_file("b.wsdl").build()?.into_router();

    let app = svc_a.merge(svc_b);
    let listener = tokio::net::TcpListener::bind("0.0.0.0:8080").await?;
    axum::serve(listener, app).await?;
    Ok(())
}
```

---

## Documentation

- **API reference:** <https://docs.rs/soap-server>
- **User guide (mdBook):** <https://navistau.github.io/soap-server/>

---

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

---

## License

Licensed under either of:

- [MIT License](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for
inclusion in this crate by you shall be dual-licensed as above, without any additional
terms or conditions.

Copyright Joshua Hogendorn / NavistAu.
