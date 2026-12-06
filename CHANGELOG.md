# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.0] - 2026-12-06

Major specification compliance, security, XSD validation, and formal verification release.

### Added

- **Recursive XSD 1.0 validator** (`src/xsd/validator.rs`): validates `minOccurs`/`maxOccurs`, `<xs:sequence>` ordering, `xsi:nil`/`nillable`, required/prohibited/fixed attributes, nested complexType children, `<xs:simpleType>` facets (`enumeration`, `length`/`minLength`/`maxLength`, `minInclusive`/`maxInclusive`/`minExclusive`/`maxExclusive`, `totalDigits`/`fractionDigits`, `whiteSpace`, `list`, `union`), and built-in XSD 1.0 lexical types.
- **HTTP Digest Authentication (RFC 2617 / RFC 7616)** (`soap_server::http_digest`): zero-dependency `MD5`, `MD5-sess`, `SHA-256`, and `SHA-256-sess` with `qop="auth"`, server nonce TTL, strict `nc` monotonicity replay protection (`stale=true`), and `.http_digest_realm(...)` on `ServerBuilder`.
- **Per-operation authorization hook**: `.operation_authorizer(|user, op| ...)` on `ServerBuilder` (invoked after WS-Security or HTTP Digest authentication) and `DispatchEntry::operation_name`.
- **SOAP 1.2 strictness & fault extensions**: recursive `SoapSubcode`, `NotUnderstoodHeader` (`<env:NotUnderstood>` on `MustUnderstand`), `<env:Upgrade>` on `VersionMismatch`, `SoapFault::wsse(...)`, `SoapFault::with_http_status(...)`, `.require_soap12()`, and `.understood_header(ns, local)` on `ServerBuilder`.
- **Normative conformance & formal verification**: self-verifying Requirements Traceability Matrix (`conformance/rtm.toml`), official W3C SOAP 1.1 & 1.2 XSD oracle (`xmllint` enforced via `REQUIRE_XMLLINT=1` in CI), property-based/state-machine invariant proofs (`tests/formal_invariants.rs`), and scheduled Kani bounded model checking (`.github/workflows/formal.yml`).

### Fixed

- **SOAP 1.1/1.2 HTTP binding & envelope compliance**: return HTTP `415` on unsupported `Content-Type`/charset, `400` on SOAP 1.2 `Sender` faults, `500` on `Receiver`/`MustUnderstand`/`VersionMismatch` and all SOAP 1.1 faults, and `202 Accepted` on one-way operations; enforce `Content-Type` vs Envelope version match, SOAP 1.2 `action` parameter, `mustUnderstand` lexical/runtime rules, `role`/`actor` targeting, `CDATA` preservation, `DOCTYPE`/PI rejection, `env:encodingStyle` rejection in SOAP 1.2, empty `<Body/>`, namespace shadowing deduplication, and XML 1.0 illegal control-character stripping.
- **WS-Security hardening**: key `RotatingNonceCache` on decoded raw nonce bytes (closing Base64 padding-stripping replay bypasses), derive nonce cache half-window from `2 * timestamp_tolerance_secs`, enforce `<wsu:Timestamp>`/`<wsu:Expires>` (`wsse:MessageExpired`), rewrite `UsernameToken` parsing with `quick_xml::NsReader`, default `Password/@Type` to `PasswordText`, validate `Nonce/@EncodingType`, remove username-enumeration timing differences, and emit standard `wsse:*` fault codes.
- **WSDL & XSD resolution**: fix inline `<xs:schema>` serialization, multi-schema resolution, `<xs:choice>`, optional `<xs:sequence minOccurs="0">`, `<xs:element ref="..." minOccurs="0"/>`, `<xs:any>`, `<xs:group ref="..."/>`, `<xs:extension>` attributes, and `nillable="1"`.

## [0.1.1] - 2026-06-03

A documentation + release-tooling release; no runtime behavior changes.

### Documentation

- New **Capabilities & Limitations** page: SOAP 1.1/1.2, document + RPC dispatch,
  SOAPAction fallback, an honest account of what "XSD structural validation" checks
  (top-level required elements only — no datatype/facet/ordering/nesting), and the
  unsupported set (typed handlers, codegen, SOAP encoding, MTOM/XOP, WS-Addressing
  dispatch, response validation).
- New **Conformance** page surfacing the crossref differential + interop harness.
- **Quick Start** rewritten around a complete runnable example
  (`examples/simple_service.rs` + `examples/hello.wsdl`): WSDL operation → handler →
  curl request → enveloped response → `GET ?wsdl`.
- **WS-Security** page gained a concrete UsernameToken request, the real
  auth-failure fault, and a distributed-deployment note (the nonce cache is
  per-process/in-memory).
- Renamed the stale pre-implementation `docs/DESIGN.md` to
  `docs/historical-design.md` with a warning banner (it described APIs the crate
  never shipped).

### Fixed

- Docs: install/usage docs no longer hardcode versions — installation uses `cargo add`, and
  the crate version + MSRV are surfaced via auto-updating crates.io badges. (The MSRV docs
  had incorrectly stated Rust 1.88.0; the crate's actual `rust-version` is 1.85.1.) The
  "User guide" link points at the live mdBook (<https://navistau.github.io/soap-server/>).
- Resolved broken rustdoc intra-doc links in `RotatingNonceCache` so the API docs build
  cleanly under `-D warnings`.

### Internal

- CI now denies rustdoc warnings (broken intra-doc links) and lints with `--all-features`;
  CONTRIBUTING aligned to the actual CI gates.
- First release published via crates.io Trusted Publishing (OIDC) — validates the automated
  `release/* → main` publish pipeline (0.1.0 was a manual bootstrap publish).

## [0.1.0] - 2026-06-03

Initial release.

### Added

- **SOAP 1.1 and 1.2** support with automatic version detection from `Content-Type` header
  and envelope namespace; responses mirror the incoming request version.
- **WSDL-driven dispatch** via `ServerBuilder` — operations are discovered from the WSDL at
  server build time; registering an unknown operation name causes `.build()` to return `Err`.
- **WS-Security UsernameToken** authentication supporting both `PasswordDigest`
  (`Base64(SHA-1(nonce + created + password))`) and `PasswordText` credential modes.
  Includes nonce replay detection (rotating in-memory cache, 300 s window) and timestamp
  freshness enforcement (±300 s).
- **XSD structural validation** of required request body elements against the WSDL/XSD
  schema before the handler is invoked.
- `FnHandler` convenience wrapper for registering plain async closures as SOAP operation
  handlers without implementing `SoapHandler` directly.
- `SoapHandler` trait with `handle` and `handle_with_headers` methods for access to SOAP
  header fragments (e.g. WS-Addressing).
- Multi-WSDL / multi-service support by merging per-service `axum::Router` instances.
- `SoapFault` / `FaultCode` types covering all SOAP 1.1 and 1.2 fault codes.
- `RotatingNonceCache`, `compute_digest`, and `validate_username_token` exported at crate
  root for custom token validation logic.
- `escape_text` and `escape_attr` XML escaping helpers exported at crate root.

[Unreleased]: https://github.com/NavistAu/soap-server/compare/v0.1.1...HEAD
[0.1.1]: https://github.com/NavistAu/soap-server/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/NavistAu/soap-server/releases/tag/v0.1.0
