//! SOAP envelope parsing and serialization for SOAP 1.1 and 1.2.

use crate::fault::SoapFault;
use crate::wsdl::definitions::SoapVersion;
use bytes::Bytes;

const SOAP12_NS: &[u8] = b"http://www.w3.org/2003/05/soap-envelope";
const SOAP11_NS: &[u8] = b"http://schemas.xmlsoap.org/soap/envelope/";

/// Metadata and raw XML bytes for a single direct child of `<soap:Header>`.
#[derive(Debug, Clone)]
pub struct HeaderBlock {
    pub namespace: Option<String>,
    pub local_name: String,
    pub must_understand: bool,
    /// `SOAP-ENV:actor` (SOAP 1.1) or `env:role` (SOAP 1.2), if present.
    pub role_or_actor: Option<String>,
    /// Self-contained XML bytes for this header block (with inherited xmlns re-emitted).
    pub raw: Bytes,
}

impl HeaderBlock {
    /// Returns `true` if this header block is targeted at this SOAP node (ultimate receiver)
    /// according to SOAP 1.1 §4.2.2 (`actor`) or SOAP 1.2 Part 1 §2.2 (`role`).
    pub fn targets_ultimate_receiver(&self, version: &SoapVersion) -> bool {
        match (&self.role_or_actor, version) {
            (None, _) => true,
            (Some(actor), SoapVersion::Soap11) => {
                actor == "http://schemas.xmlsoap.org/soap/actor/next"
            }
            (Some(role), SoapVersion::Soap12) => {
                role == "http://www.w3.org/2003/05/soap-envelope/role/next"
                    || role == "http://www.w3.org/2003/05/soap-envelope/role/ultimateReceiver"
            }
        }
    }

    /// Returns `true` if this header explicitly targets the SOAP 1.2 `none` role
    /// (MUST NOT be processed per SOAP 1.2 Part 1 §2.2).
    pub fn is_role_none(&self) -> bool {
        self.role_or_actor.as_deref()
            == Some("http://www.w3.org/2003/05/soap-envelope/role/none")
    }
}

#[derive(Debug)]
pub struct ParsedEnvelope {
    pub soap_version: SoapVersion,
    /// Raw bytes for each child of soap:Header (may be empty if no Header)
    pub header_children: Vec<Bytes>,
    /// Structured metadata + raw bytes for each child of soap:Header
    pub header_blocks: Vec<HeaderBlock>,
    /// The Body first child element as self-contained XML bytes (empty if `<Body/>`).
    /// Ancestor namespace declarations are re-emitted on the fragment root.
    pub body_element: Bytes,
}

/// Parsed HTTP `Content-Type` header for SOAP 1.1 / 1.2 requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedContentType {
    pub soap_version: SoapVersion,
    /// The `action="..."` parameter on `application/soap+xml` (SOAP 1.2 Part 2 §6.5 / RFC 3902).
    pub action: Option<String>,
    /// The `charset` parameter, if present.
    pub charset: Option<String>,
}

/// Error returned when an HTTP `Content-Type` header is unsupported (HTTP 415).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentTypeError {
    UnsupportedMediaType(String),
    UnsupportedCharset(String),
}

/// Parse an HTTP `Content-Type` header per RFC 9110 §8.3.1, SOAP 1.1 §6.1, and SOAP 1.2 Part 2 §7.1.2.
///
/// Media type matching is case-insensitive on the media-type essence (before `;`).
/// Extracts `action` (SOAP 1.2) and validates `charset` (UTF-8 supported).
pub fn parse_content_type(content_type: &str) -> Result<ParsedContentType, ContentTypeError> {
    let mut parts = content_type.split(';');
    let essence = parts.next().unwrap_or("").trim();

    let soap_version = if essence.eq_ignore_ascii_case("application/soap+xml") {
        SoapVersion::Soap12
    } else if essence.eq_ignore_ascii_case("text/xml") {
        SoapVersion::Soap11
    } else {
        return Err(ContentTypeError::UnsupportedMediaType(essence.to_string()));
    };

    let mut action: Option<String> = None;
    let mut charset: Option<String> = None;

    for param in parts {
        let param = param.trim();
        if param.is_empty() {
            continue;
        }
        if let Some((k, v)) = param.split_once('=') {
            let key = k.trim();
            let val = unquote_param(v.trim());
            if key.eq_ignore_ascii_case("charset") {
                if !val.eq_ignore_ascii_case("utf-8") && !val.eq_ignore_ascii_case("utf8") {
                    return Err(ContentTypeError::UnsupportedCharset(val));
                }
                charset = Some(val);
            } else if key.eq_ignore_ascii_case("action") && soap_version == SoapVersion::Soap12 {
                action = Some(val);
            }
        }
    }

    Ok(ParsedContentType {
        soap_version,
        action,
        charset,
    })
}

fn unquote_param(v: &str) -> String {
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        let inner = &v[1..v.len() - 1];
        // Unescape RFC 9110 quoted-pair (`\"` / `\\`)
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        v.to_string()
    }
}

/// Detect SOAP version from Content-Type header value.
#[cfg(test)]
pub fn detect_soap_version(content_type: &str) -> Result<SoapVersion, SoapFault> {
    parse_content_type(content_type)
        .map(|p| p.soap_version)
        .map_err(|_| SoapFault::version_mismatch())
}

/// Append an attribute value inside double quotes, escaping any literal `"` as `&quot;`
/// so single-quoted input attributes containing `"` stay well-formed XML.
fn push_attr_value(buf: &mut Vec<u8>, val: &[u8]) {
    for &b in val {
        if b == b'"' {
            buf.extend_from_slice(b"&quot;");
        } else {
            buf.push(b);
        }
    }
}

/// Check if an element has an `env:encodingStyle` attribute (forbidden on SOAP 1.2
/// Envelope, Header, and Body per SOAP 1.2 Part 1 §5.1.1).
fn check_no_soap12_encoding_style(
    e: &quick_xml::events::BytesStart<'_>,
    ns_bindings: &[(String, String)],
) -> Result<(), SoapFault> {
    for attr in e.attributes() {
        let attr = attr.map_err(|_| SoapFault::sender("Invalid attribute"))?;
        let key = std::str::from_utf8(attr.key.as_ref()).unwrap_or("");
        if let Some((prefix, local)) = key.split_once(':') {
            if local == "encodingStyle" {
                let uri = ns_bindings
                    .iter()
                    .find(|(p, _)| p == prefix)
                    .map(|(_, u)| u.as_bytes());
                if uri == Some(SOAP12_NS) {
                    return Err(SoapFault::sender(
                        "SOAP 1.2 forbids encodingStyle on Envelope, Header, and Body",
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Parse a SOAP envelope from raw bytes.
pub fn parse_envelope(input: &[u8]) -> Result<ParsedEnvelope, SoapFault> {
    use quick_xml::events::Event;
    use quick_xml::NsReader;

    let mut reader = NsReader::from_reader(input);
    // Do NOT trim text — significant whitespace and entity-reference fragments
    // (emitted as separate Text events by quick-xml) must be preserved so that
    // text content like `&lt;hello&gt; &amp; world` round-trips faithfully.

    // Step 1: Find the Envelope document (root) element
    let soap_version;
    let expected_soap_ns: &[u8];
    let mut envelope_ns_bindings: Vec<(String, String)> = Vec::new();

    loop {
        match reader
            .read_resolved_event()
            .map_err(|e| SoapFault::sender(format!("XML parse error: {e}")))?
        {
            (_, Event::Eof) => return Err(SoapFault::sender("Missing SOAP Envelope element")),
            (_, Event::DocType(_)) => {
                return Err(SoapFault::sender(
                    "Document Type Declaration (DTD) is forbidden in SOAP messages",
                ));
            }
            (_, Event::PI(_)) => {
                return Err(SoapFault::sender(
                    "Processing Instructions are forbidden in SOAP messages",
                ));
            }
            (_, Event::Decl(_)) | (_, Event::Comment(_)) => {}
            (_, Event::Text(t)) if !t.as_ref().iter().all(|b| b.is_ascii_whitespace()) => {
                return Err(SoapFault::sender(
                    "Unexpected character data before SOAP Envelope",
                ));
            }
            (resolved_ns, Event::Start(e)) => {
                let local = e.local_name();
                if local.as_ref() != b"Envelope" {
                    return Err(SoapFault::sender(
                        "Root element must be SOAP Envelope",
                    ));
                }
                let ns_bytes = match resolved_ns {
                    quick_xml::name::ResolveResult::Bound(ns) => ns.0.to_vec(),
                    _ => Vec::new(),
                };
                if ns_bytes == SOAP12_NS {
                    soap_version = SoapVersion::Soap12;
                    expected_soap_ns = SOAP12_NS;
                } else if ns_bytes == SOAP11_NS {
                    soap_version = SoapVersion::Soap11;
                    expected_soap_ns = SOAP11_NS;
                } else {
                    return Err(SoapFault::version_mismatch());
                }
                collect_ns_from_attrs(&e, &mut envelope_ns_bindings)?;
                if soap_version == SoapVersion::Soap12 {
                    check_no_soap12_encoding_style(&e, &envelope_ns_bindings)?;
                }
                break;
            }
            (resolved_ns, Event::Empty(e)) => {
                let local = e.local_name();
                if local.as_ref() != b"Envelope" {
                    return Err(SoapFault::sender("Root element must be SOAP Envelope"));
                }
                let ns_bytes = match resolved_ns {
                    quick_xml::name::ResolveResult::Bound(ns) => ns.0.to_vec(),
                    _ => Vec::new(),
                };
                if ns_bytes != SOAP12_NS && ns_bytes != SOAP11_NS {
                    return Err(SoapFault::version_mismatch());
                }
                return Err(SoapFault::sender("Missing Body"));
            }
            _ => {}
        }
    }

    // Step 2: Scan Envelope children for optional Header (before Body) and mandatory Body
    let mut header_blocks: Vec<HeaderBlock> = Vec::new();
    let mut body_element: Option<Bytes> = None;
    let mut found_header = false;
    let mut found_body = false;

    loop {
        match reader
            .read_resolved_event()
            .map_err(|e| SoapFault::sender(format!("XML parse error: {e}")))?
        {
            (_, Event::Eof) => {
                return Err(SoapFault::sender("Unexpected EOF before closing Envelope"));
            }
            (_, Event::DocType(_)) => {
                return Err(SoapFault::sender(
                    "Document Type Declaration (DTD) is forbidden in SOAP messages",
                ));
            }
            (_, Event::PI(_)) => {
                return Err(SoapFault::sender(
                    "Processing Instructions are forbidden in SOAP messages",
                ));
            }
            (_, Event::Text(t)) if !t.as_ref().iter().all(|b| b.is_ascii_whitespace()) => {
                return Err(SoapFault::sender(
                    "Unexpected character data inside SOAP Envelope",
                ));
            }
            (resolved_ns, Event::Start(e)) => {
                let ns_bytes = match &resolved_ns {
                    quick_xml::name::ResolveResult::Bound(ns) => ns.0.to_vec(),
                    _ => Vec::new(),
                };
                let local = e.local_name();
                let is_soap_ns = ns_bytes == expected_soap_ns;

                if is_soap_ns && local.as_ref() == b"Header" {
                    if found_body {
                        return Err(SoapFault::sender("SOAP Header must precede Body"));
                    }
                    if found_header {
                        return Err(SoapFault::sender("Duplicate SOAP Header element"));
                    }
                    found_header = true;
                    let mut header_ns_bindings = envelope_ns_bindings.clone();
                    collect_ns_from_attrs(&e, &mut header_ns_bindings)?;
                    if soap_version == SoapVersion::Soap12 {
                        check_no_soap12_encoding_style(&e, &header_ns_bindings)?;
                    }
                    header_blocks = collect_header_children(
                        &mut reader,
                        &header_ns_bindings,
                        &soap_version,
                    )?;
                } else if is_soap_ns && local.as_ref() == b"Body" {
                    if found_body {
                        return Err(SoapFault::sender("Duplicate SOAP Body element"));
                    }
                    found_body = true;
                    let mut body_ns_bindings = envelope_ns_bindings.clone();
                    collect_ns_from_attrs(&e, &mut body_ns_bindings)?;
                    if soap_version == SoapVersion::Soap12 {
                        check_no_soap12_encoding_style(&e, &body_ns_bindings)?;
                    }
                    let (body_bytes, consumed_body_end) = extract_body_first_child(
                        &mut reader,
                        &body_ns_bindings,
                        &soap_version,
                    )?;
                    body_element = Some(body_bytes);
                    if !consumed_body_end {
                        skip_to_end(&mut reader, b"Body")?;
                    }
                } else if soap_version == SoapVersion::Soap11 && found_body && !ns_bytes.is_empty()
                {
                    // SOAP 1.1 §4.1 permits namespace-qualified trailing elements after Body
                    skip_element(&mut reader)?;
                } else {
                    return Err(SoapFault::sender(
                        "Unexpected child element in SOAP Envelope",
                    ));
                }
            }
            (resolved_ns, Event::Empty(e)) => {
                let ns_bytes = match &resolved_ns {
                    quick_xml::name::ResolveResult::Bound(ns) => ns.0.to_vec(),
                    _ => Vec::new(),
                };
                let local = e.local_name();
                let is_soap_ns = ns_bytes == expected_soap_ns;

                if is_soap_ns && local.as_ref() == b"Header" {
                    if found_body {
                        return Err(SoapFault::sender("SOAP Header must precede Body"));
                    }
                    if found_header {
                        return Err(SoapFault::sender("Duplicate SOAP Header element"));
                    }
                    let mut header_ns_bindings = envelope_ns_bindings.clone();
                    collect_ns_from_attrs(&e, &mut header_ns_bindings)?;
                    if soap_version == SoapVersion::Soap12 {
                        check_no_soap12_encoding_style(&e, &header_ns_bindings)?;
                    }
                    found_header = true;
                } else if is_soap_ns && local.as_ref() == b"Body" {
                    if found_body {
                        return Err(SoapFault::sender("Duplicate SOAP Body element"));
                    }
                    let mut body_ns_bindings = envelope_ns_bindings.clone();
                    collect_ns_from_attrs(&e, &mut body_ns_bindings)?;
                    if soap_version == SoapVersion::Soap12 {
                        check_no_soap12_encoding_style(&e, &body_ns_bindings)?;
                    }
                    found_body = true;
                    body_element = Some(Bytes::new());
                } else if soap_version == SoapVersion::Soap11 && found_body && !ns_bytes.is_empty()
                {
                    // SOAP 1.1 §4.1 permits namespace-qualified trailing elements after Body
                } else {
                    return Err(SoapFault::sender(
                        "Unexpected child element in SOAP Envelope",
                    ));
                }
            }
            (_, Event::End(_)) => break, // End of Envelope
            _ => {}
        }
    }

    // Step 3: Verify no trailing content after </Envelope> (XML 1.0 §2.1)
    loop {
        match reader
            .read_resolved_event()
            .map_err(|e| SoapFault::sender(format!("XML parse error: {e}")))?
        {
            (_, Event::Eof) => break,
            (_, Event::Comment(_)) => {}
            (_, Event::Text(t)) if t.as_ref().iter().all(|b| b.is_ascii_whitespace()) => {}
            (_, Event::DocType(_)) | (_, Event::PI(_)) => {
                return Err(SoapFault::sender(
                    "DTD/Processing Instructions are forbidden in SOAP messages",
                ));
            }
            _ => {
                return Err(SoapFault::sender(
                    "Unexpected content after closing SOAP Envelope",
                ));
            }
        }
    }

    if !found_body {
        return Err(SoapFault::sender("Missing Body"));
    }

    let body_element = body_element.unwrap_or_default();
    let header_children = header_blocks.iter().map(|b| b.raw.clone()).collect();

    Ok(ParsedEnvelope {
        soap_version,
        header_children,
        header_blocks,
        body_element,
    })
}

/// Collect namespace declarations (`xmlns:prefix="uri"` or `xmlns="uri"`) from a start element's
/// attributes and prepend them to `bindings`, removing any shadowed bindings with the same prefix.
fn collect_ns_from_attrs(
    e: &quick_xml::events::BytesStart<'_>,
    bindings: &mut Vec<(String, String)>,
) -> Result<(), SoapFault> {
    let mut new_bindings: Vec<(String, String)> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    for attr in e.attributes() {
        let attr = attr.map_err(|_| SoapFault::sender("Invalid attribute"))?;
        let key = std::str::from_utf8(attr.key.as_ref()).unwrap_or("");
        if let Some(prefix) = key.strip_prefix("xmlns:") {
            let value = std::str::from_utf8(attr.value.as_ref())
                .unwrap_or("")
                .to_string();
            let prefix_s = prefix.to_string();
            if seen.insert(prefix_s.clone()) {
                new_bindings.push((prefix_s, value));
            }
        } else if key == "xmlns" {
            let value = std::str::from_utf8(attr.value.as_ref())
                .unwrap_or("")
                .to_string();
            if seen.insert(String::new()) {
                new_bindings.push((String::new(), value));
            }
        }
    }

    for (prefix, uri) in bindings.drain(..) {
        if seen.insert(prefix.clone()) {
            new_bindings.push((prefix, uri));
        }
    }
    *bindings = new_bindings;
    Ok(())
}

/// Parse `mustUnderstand` and `actor`/`role` attributes on a direct child of `<soap:Header>`.
fn parse_header_block_attrs(
    e: &quick_xml::events::BytesStart<'_>,
    resolved_ns: &quick_xml::name::ResolveResult<'_>,
    inherited_ns: &[(String, String)],
    soap_version: &SoapVersion,
) -> Result<(Option<String>, String, bool, Option<String>), SoapFault> {
    let local_name = std::str::from_utf8(e.local_name().as_ref())
        .unwrap_or("")
        .to_string();
    let namespace = match resolved_ns {
        quick_xml::name::ResolveResult::Bound(ns) => {
            Some(std::str::from_utf8(ns.0).unwrap_or("").to_string())
        }
        _ => None,
    };

    // Build effective namespace map for resolving prefixed attributes on this header block
    let mut effective_ns = inherited_ns.to_vec();
    collect_ns_from_attrs(e, &mut effective_ns)?;

    let expected_soap_ns = match soap_version {
        SoapVersion::Soap12 => SOAP12_NS,
        SoapVersion::Soap11 => SOAP11_NS,
    };

    let mut must_understand = false;
    let mut role_or_actor: Option<String> = None;

    for attr in e.attributes() {
        let attr = attr.map_err(|_| SoapFault::sender("Invalid attribute in Header"))?;
        let key = std::str::from_utf8(attr.key.as_ref()).unwrap_or("");
        if let Some((prefix, local)) = key.split_once(':') {
            let attr_ns = effective_ns
                .iter()
                .find(|(p, _)| p == prefix)
                .map(|(_, u)| u.as_bytes());
            if attr_ns == Some(expected_soap_ns) {
                let val = attr
                    .unescape_value()
                    .map_err(|_| SoapFault::sender("Invalid attribute value in Header"))?;
                if local == "mustUnderstand" {
                    must_understand = match soap_version {
                        SoapVersion::Soap11 => match val.as_ref() {
                            "1" => true,
                            "0" => false,
                            other => {
                                return Err(SoapFault::sender(format!(
                                    "Invalid SOAP 1.1 mustUnderstand value: '{other}'"
                                )));
                            }
                        },
                        SoapVersion::Soap12 => match val.as_ref() {
                            "1" | "true" => true,
                            "0" | "false" => false,
                            other => {
                                return Err(SoapFault::sender(format!(
                                    "Invalid SOAP 1.2 mustUnderstand value: '{other}'"
                                )));
                            }
                        },
                    };
                } else if (*soap_version == SoapVersion::Soap12 && local == "role")
                    || (*soap_version == SoapVersion::Soap11 && local == "actor")
                {
                    role_or_actor = Some(val.into_owned());
                }
            }
        }
    }

    Ok((namespace, local_name, must_understand, role_or_actor))
}

fn collect_header_children(
    reader: &mut quick_xml::NsReader<&[u8]>,
    ns_bindings: &[(String, String)],
    soap_version: &SoapVersion,
) -> Result<Vec<HeaderBlock>, SoapFault> {
    use quick_xml::events::Event;
    let mut children = Vec::new();
    let mut depth = 0i32;
    let mut current_buf = Vec::new();
    let mut current_meta: Option<(Option<String>, String, bool, Option<String>)> = None;

    loop {
        match reader
            .read_resolved_event()
            .map_err(|e| SoapFault::sender(format!("XML parse error: {e}")))?
        {
            (_, Event::Eof) => return Err(SoapFault::sender("Unexpected EOF in Header")),
            (_, Event::DocType(_)) => {
                return Err(SoapFault::sender(
                    "Document Type Declaration (DTD) is forbidden in SOAP messages",
                ));
            }
            (_, Event::PI(_)) => {
                return Err(SoapFault::sender(
                    "Processing Instructions are forbidden in SOAP messages",
                ));
            }
            (resolved_ns, Event::Start(e)) => {
                if depth == 0 {
                    current_meta = Some(parse_header_block_attrs(
                        &e,
                        &resolved_ns,
                        ns_bindings,
                        soap_version,
                    )?);
                    current_buf.clear();
                    current_buf.extend_from_slice(b"<");
                    current_buf.extend_from_slice(e.name().as_ref());

                    let mut own_attr_keys: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    let mut own_attrs = Vec::new();
                    for attr in e.attributes() {
                        let attr = attr.map_err(|_| SoapFault::sender("Invalid attribute"))?;
                        own_attr_keys.insert(
                            std::str::from_utf8(attr.key.as_ref())
                                .unwrap_or("")
                                .to_string(),
                        );
                        own_attrs.push(attr);
                    }

                    for (prefix, uri) in ns_bindings {
                        let key = if prefix.is_empty() {
                            "xmlns".to_string()
                        } else {
                            format!("xmlns:{prefix}")
                        };
                        if own_attr_keys.insert(key.clone()) {
                            current_buf.extend_from_slice(b" ");
                            current_buf.extend_from_slice(key.as_bytes());
                            current_buf.extend_from_slice(b"=\"");
                            push_attr_value(&mut current_buf, uri.as_bytes());
                            current_buf.extend_from_slice(b"\"");
                        }
                    }

                    for attr in &own_attrs {
                        current_buf.extend_from_slice(b" ");
                        current_buf.extend_from_slice(attr.key.as_ref());
                        current_buf.extend_from_slice(b"=\"");
                        push_attr_value(&mut current_buf, attr.value.as_ref());
                        current_buf.extend_from_slice(b"\"");
                    }
                    current_buf.extend_from_slice(b">");
                } else {
                    current_buf.extend_from_slice(b"<");
                    current_buf.extend_from_slice(e.name().as_ref());
                    for attr in e.attributes() {
                        let attr = attr.map_err(|_| SoapFault::sender("Invalid attribute"))?;
                        current_buf.extend_from_slice(b" ");
                        current_buf.extend_from_slice(attr.key.as_ref());
                        current_buf.extend_from_slice(b"=\"");
                        push_attr_value(&mut current_buf, attr.value.as_ref());
                        current_buf.extend_from_slice(b"\"");
                    }
                    current_buf.extend_from_slice(b">");
                }
                depth += 1;
            }
            (resolved_ns, Event::Empty(e)) => {
                if depth == 0 {
                    let (namespace, local_name, must_understand, role_or_actor) =
                        parse_header_block_attrs(&e, &resolved_ns, ns_bindings, soap_version)?;
                    current_buf.clear();
                    current_buf.extend_from_slice(b"<");
                    current_buf.extend_from_slice(e.name().as_ref());

                    let mut own_attr_keys: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    let mut own_attrs = Vec::new();
                    for attr in e.attributes() {
                        let attr = attr.map_err(|_| SoapFault::sender("Invalid attribute"))?;
                        own_attr_keys.insert(
                            std::str::from_utf8(attr.key.as_ref())
                                .unwrap_or("")
                                .to_string(),
                        );
                        own_attrs.push(attr);
                    }

                    for (prefix, uri) in ns_bindings {
                        let key = if prefix.is_empty() {
                            "xmlns".to_string()
                        } else {
                            format!("xmlns:{prefix}")
                        };
                        if own_attr_keys.insert(key.clone()) {
                            current_buf.extend_from_slice(b" ");
                            current_buf.extend_from_slice(key.as_bytes());
                            current_buf.extend_from_slice(b"=\"");
                            push_attr_value(&mut current_buf, uri.as_bytes());
                            current_buf.extend_from_slice(b"\"");
                        }
                    }

                    for attr in &own_attrs {
                        current_buf.extend_from_slice(b" ");
                        current_buf.extend_from_slice(attr.key.as_ref());
                        current_buf.extend_from_slice(b"=\"");
                        push_attr_value(&mut current_buf, attr.value.as_ref());
                        current_buf.extend_from_slice(b"\"");
                    }
                    current_buf.extend_from_slice(b"/>");
                    children.push(HeaderBlock {
                        namespace,
                        local_name,
                        must_understand,
                        role_or_actor,
                        raw: Bytes::copy_from_slice(&current_buf),
                    });
                    current_buf.clear();
                } else {
                    current_buf.extend_from_slice(b"<");
                    current_buf.extend_from_slice(e.name().as_ref());
                    for attr in e.attributes() {
                        let attr = attr.map_err(|_| SoapFault::sender("Invalid attribute"))?;
                        current_buf.extend_from_slice(b" ");
                        current_buf.extend_from_slice(attr.key.as_ref());
                        current_buf.extend_from_slice(b"=\"");
                        push_attr_value(&mut current_buf, attr.value.as_ref());
                        current_buf.extend_from_slice(b"\"");
                    }
                    current_buf.extend_from_slice(b"/>");
                }
            }
            (_, Event::End(e)) => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
                current_buf.extend_from_slice(b"</");
                current_buf.extend_from_slice(e.name().as_ref());
                current_buf.extend_from_slice(b">");
                if depth == 0 {
                    let (namespace, local_name, must_understand, role_or_actor) = current_meta
                        .take()
                        .unwrap_or((None, String::new(), false, None));
                    children.push(HeaderBlock {
                        namespace,
                        local_name,
                        must_understand,
                        role_or_actor,
                        raw: Bytes::copy_from_slice(&current_buf),
                    });
                    current_buf.clear();
                }
            }
            (_, Event::Text(t)) if depth > 0 => {
                current_buf.extend_from_slice(t.as_ref());
            }
            (_, Event::CData(c)) if depth > 0 => {
                current_buf.extend_from_slice(b"<![CDATA[");
                current_buf.extend_from_slice(c.as_ref());
                current_buf.extend_from_slice(b"]]>");
            }
            (_, Event::GeneralRef(r)) if depth > 0 => {
                current_buf.extend_from_slice(b"&");
                current_buf.extend_from_slice(r.as_ref());
                current_buf.extend_from_slice(b";");
            }
            _ => {}
        }
    }

    Ok(children)
}

/// Extract the first child of Body with all in-scope namespace declarations re-emitted.
/// Returns `(body_bytes, consumed_body_end)` — `body_bytes` is empty if `<Body></Body>` has no children.
fn extract_body_first_child(
    reader: &mut quick_xml::NsReader<&[u8]>,
    envelope_ns_bindings: &[(String, String)],
    _soap_version: &SoapVersion,
) -> Result<(Bytes, bool), SoapFault> {
    use quick_xml::events::Event;

    loop {
        match reader
            .read_resolved_event()
            .map_err(|e| SoapFault::sender(format!("XML parse error: {e}")))?
        {
            (_, Event::Eof) => return Err(SoapFault::sender("Unexpected EOF in Body")),
            (_, Event::DocType(_)) => {
                return Err(SoapFault::sender(
                    "Document Type Declaration (DTD) is forbidden in SOAP messages",
                ));
            }
            (_, Event::PI(_)) => {
                return Err(SoapFault::sender(
                    "Processing Instructions are forbidden in SOAP messages",
                ));
            }
            (_, Event::Start(e)) => {
                let mut buf = Vec::new();
                buf.extend_from_slice(b"<");
                buf.extend_from_slice(e.name().as_ref());

                let mut own_prefixes = std::collections::HashSet::new();
                let mut attr_buf = Vec::new();
                for attr in e.attributes() {
                    let attr = attr.map_err(|_| SoapFault::sender("Invalid attribute"))?;
                    let key = std::str::from_utf8(attr.key.as_ref()).unwrap_or("");
                    if let Some(prefix) = key.strip_prefix("xmlns:") {
                        own_prefixes.insert(prefix.to_string());
                    } else if key == "xmlns" {
                        own_prefixes.insert(String::new());
                    }
                    attr_buf.extend_from_slice(b" ");
                    attr_buf.extend_from_slice(attr.key.as_ref());
                    attr_buf.extend_from_slice(b"=\"");
                    push_attr_value(&mut attr_buf, attr.value.as_ref());
                    attr_buf.extend_from_slice(b"\"");
                }

                for (prefix, uri) in envelope_ns_bindings {
                    if own_prefixes.insert(prefix.clone()) {
                        if prefix.is_empty() {
                            buf.extend_from_slice(b" xmlns=\"");
                        } else {
                            buf.extend_from_slice(b" xmlns:");
                            buf.extend_from_slice(prefix.as_bytes());
                            buf.extend_from_slice(b"=\"");
                        }
                        push_attr_value(&mut buf, uri.as_bytes());
                        buf.extend_from_slice(b"\"");
                    }
                }

                buf.extend_from_slice(&attr_buf);
                buf.extend_from_slice(b">");

                let mut depth = 1i32;
                loop {
                    match reader
                        .read_resolved_event()
                        .map_err(|e| SoapFault::sender(format!("XML parse error: {e}")))?
                    {
                        (_, Event::Eof) => {
                            return Err(SoapFault::sender("Unexpected EOF in Body child"));
                        }
                        (_, Event::DocType(_)) => {
                            return Err(SoapFault::sender(
                                "Document Type Declaration (DTD) is forbidden in SOAP messages",
                            ));
                        }
                        (_, Event::PI(_)) => {
                            return Err(SoapFault::sender(
                                "Processing Instructions are forbidden in SOAP messages",
                            ));
                        }
                        (_, Event::Start(e2)) => {
                            depth += 1;
                            buf.extend_from_slice(b"<");
                            buf.extend_from_slice(e2.name().as_ref());
                            for attr in e2.attributes() {
                                let attr =
                                    attr.map_err(|_| SoapFault::sender("Invalid attribute"))?;
                                buf.extend_from_slice(b" ");
                                buf.extend_from_slice(attr.key.as_ref());
                                buf.extend_from_slice(b"=\"");
                                push_attr_value(&mut buf, attr.value.as_ref());
                                buf.extend_from_slice(b"\"");
                            }
                            buf.extend_from_slice(b">");
                        }
                        (_, Event::Empty(e2)) => {
                            buf.extend_from_slice(b"<");
                            buf.extend_from_slice(e2.name().as_ref());
                            for attr in e2.attributes() {
                                let attr =
                                    attr.map_err(|_| SoapFault::sender("Invalid attribute"))?;
                                buf.extend_from_slice(b" ");
                                buf.extend_from_slice(attr.key.as_ref());
                                buf.extend_from_slice(b"=\"");
                                push_attr_value(&mut buf, attr.value.as_ref());
                                buf.extend_from_slice(b"\"");
                            }
                            buf.extend_from_slice(b"/>");
                        }
                        (_, Event::End(e2)) => {
                            depth -= 1;
                            buf.extend_from_slice(b"</");
                            buf.extend_from_slice(e2.name().as_ref());
                            buf.extend_from_slice(b">");
                            if depth == 0 {
                                break;
                            }
                        }
                        (_, Event::Text(t)) => {
                            buf.extend_from_slice(t.as_ref());
                        }
                        (_, Event::CData(c)) => {
                            buf.extend_from_slice(b"<![CDATA[");
                            buf.extend_from_slice(c.as_ref());
                            buf.extend_from_slice(b"]]>");
                        }
                        (_, Event::GeneralRef(r)) => {
                            buf.extend_from_slice(b"&");
                            buf.extend_from_slice(r.as_ref());
                            buf.extend_from_slice(b";");
                        }
                        _ => {}
                    }
                }

                return Ok((Bytes::from(buf), false));
            }
            (_, Event::Empty(e)) => {
                let mut buf = Vec::new();
                buf.extend_from_slice(b"<");
                buf.extend_from_slice(e.name().as_ref());

                let mut own_prefixes = std::collections::HashSet::new();
                let mut attr_buf = Vec::new();
                for attr in e.attributes() {
                    let attr = attr.map_err(|_| SoapFault::sender("Invalid attribute"))?;
                    let key = std::str::from_utf8(attr.key.as_ref()).unwrap_or("");
                    if let Some(prefix) = key.strip_prefix("xmlns:") {
                        own_prefixes.insert(prefix.to_string());
                    } else if key == "xmlns" {
                        own_prefixes.insert(String::new());
                    }
                    attr_buf.extend_from_slice(b" ");
                    attr_buf.extend_from_slice(attr.key.as_ref());
                    attr_buf.extend_from_slice(b"=\"");
                    push_attr_value(&mut attr_buf, attr.value.as_ref());
                    attr_buf.extend_from_slice(b"\"");
                }

                for (prefix, uri) in envelope_ns_bindings {
                    if own_prefixes.insert(prefix.clone()) {
                        if prefix.is_empty() {
                            buf.extend_from_slice(b" xmlns=\"");
                        } else {
                            buf.extend_from_slice(b" xmlns:");
                            buf.extend_from_slice(prefix.as_bytes());
                            buf.extend_from_slice(b"=\"");
                        }
                        push_attr_value(&mut buf, uri.as_bytes());
                        buf.extend_from_slice(b"\"");
                    }
                }
                buf.extend_from_slice(&attr_buf);
                buf.extend_from_slice(b"/>");
                return Ok((Bytes::from(buf), false));
            }
            (_, Event::End(_)) => {
                // Empty <Body></Body> — valid per SOAP 1.1 §4.3 & SOAP 1.2 Part 1 §5.3
                return Ok((Bytes::new(), true));
            }
            _ => {}
        }
    }
}

fn skip_to_end(reader: &mut quick_xml::NsReader<&[u8]>, _tag: &[u8]) -> Result<(), SoapFault> {
    use quick_xml::events::Event;
    let mut depth = 1i32;
    loop {
        match reader
            .read_resolved_event()
            .map_err(|e| SoapFault::sender(format!("XML parse error: {e}")))?
        {
            (_, Event::Eof) => return Err(SoapFault::sender("Unexpected EOF")),
            (_, Event::DocType(_)) | (_, Event::PI(_)) => {
                return Err(SoapFault::sender(
                    "DTD/Processing Instructions are forbidden in SOAP messages",
                ));
            }
            (_, Event::Start(_)) => depth += 1,
            (_, Event::End(_)) => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn skip_element(reader: &mut quick_xml::NsReader<&[u8]>) -> Result<(), SoapFault> {
    skip_to_end(reader, b"")
}

/// Serialize body bytes into a SOAP envelope.
pub fn serialize_envelope(body: Bytes, version: SoapVersion) -> Bytes {
    let (ns, prefix) = match version {
        SoapVersion::Soap12 => ("http://www.w3.org/2003/05/soap-envelope", "env"),
        SoapVersion::Soap11 => ("http://schemas.xmlsoap.org/soap/envelope/", "env"),
    };

    let mut buf = Vec::new();
    buf.extend_from_slice(
        format!("<{prefix}:Envelope xmlns:{prefix}=\"{ns}\"><{prefix}:Body>").as_bytes(),
    );
    buf.extend_from_slice(&body);
    buf.extend_from_slice(format!("</{prefix}:Body></{prefix}:Envelope>").as_bytes());

    Bytes::from(buf)
}

/// Returns the appropriate Content-Type for SOAP responses.
pub fn response_content_type(version: &SoapVersion) -> &'static str {
    match version {
        SoapVersion::Soap12 => "application/soap+xml; charset=utf-8",
        SoapVersion::Soap11 => "text/xml; charset=utf-8",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // detect_soap_version tests
    #[test]
    fn detect_soap12_from_application_soap_xml() {
        assert_eq!(
            detect_soap_version("application/soap+xml").unwrap(),
            SoapVersion::Soap12
        );
    }

    #[test]
    fn detect_soap12_from_content_type_with_action() {
        assert_eq!(
            detect_soap_version("application/soap+xml; action=\"urn:op\"").unwrap(),
            SoapVersion::Soap12
        );
    }

    #[test]
    fn detect_soap11_from_text_xml() {
        assert_eq!(
            detect_soap_version("text/xml").unwrap(),
            SoapVersion::Soap11
        );
    }

    #[test]
    fn detect_version_mismatch_for_unknown() {
        let result = detect_soap_version("application/json");
        assert!(result.is_err());
        let fault = result.unwrap_err();
        assert_eq!(fault.code, crate::fault::FaultCode::VersionMismatch);
    }

    // parse_envelope tests
    #[test]
    fn parse_envelope_minimal_soap12_empty_body_child() {
        let xml = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope">
  <env:Body>
    <op:DoSomething xmlns:op="urn:test"/>
  </env:Body>
</env:Envelope>"#;
        let parsed = parse_envelope(xml.as_bytes()).unwrap();
        assert_eq!(parsed.soap_version, SoapVersion::Soap12);
        assert!(parsed.header_children.is_empty());
        let body_str = std::str::from_utf8(&parsed.body_element).unwrap();
        assert!(body_str.contains("DoSomething"), "body: {body_str}");
    }

    #[test]
    fn parse_envelope_with_header_child() {
        let xml = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope">
  <env:Header>
    <wsse:Security xmlns:wsse="urn:wssec"/>
  </env:Header>
  <env:Body>
    <op:GetCapabilities xmlns:op="urn:onvif"/>
  </env:Body>
</env:Envelope>"#;
        let parsed = parse_envelope(xml.as_bytes()).unwrap();
        assert_eq!(parsed.header_children.len(), 1);
        let header_str = std::str::from_utf8(&parsed.header_children[0]).unwrap();
        assert!(header_str.contains("Security"), "header: {header_str}");
    }

    #[test]
    fn parse_envelope_body_bytes_contain_ancestor_ns_declarations() {
        let xml = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope" xmlns:tds="http://www.onvif.org/ver10/device/wsdl">
  <env:Body>
    <tds:GetCapabilities/>
  </env:Body>
</env:Envelope>"#;
        let parsed = parse_envelope(xml.as_bytes()).unwrap();
        let body_str = std::str::from_utf8(&parsed.body_element).unwrap();
        // Should have tds namespace re-emitted since it was on Envelope
        assert!(
            body_str.contains("xmlns:tds")
                && body_str.contains("http://www.onvif.org/ver10/device/wsdl"),
            "body_element should contain tds namespace declaration, got: {body_str}"
        );
    }

    #[test]
    fn parse_envelope_body_preserves_entity_refs_and_whitespace() {
        // Regression: parse_envelope previously set trim_text(true) and had no
        // GeneralRef arm, so quick-xml's entity-reference events (&lt; &amp; etc.)
        // were dropped and significant whitespace between fragments was eaten —
        // silently corrupting body text content. The extracted body bytes must
        // preserve entity references and whitespace verbatim.
        let xml = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope"><env:Body><op:Echo xmlns:op="urn:test"><op:Text>&lt;hello&gt; &amp; &apos;world&apos;</op:Text></op:Echo></env:Body></env:Envelope>"#;
        let parsed = parse_envelope(xml.as_bytes()).unwrap();
        let body = std::str::from_utf8(&parsed.body_element).unwrap();
        assert!(body.contains("&lt;hello&gt;"), "entity refs lost: {body}");
        assert!(body.contains("&amp;"), "ampersand entity lost: {body}");
        assert!(
            body.contains("&gt; &amp; &apos;"),
            "significant whitespace around entities lost: {body}"
        );
    }

    #[test]
    fn parse_envelope_header_child_preserves_entity_refs() {
        // Regression: collect_header_children dropped GeneralRef entity events.
        let xml = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope"><env:Header><h:Tok xmlns:h="urn:h">a &amp; b</h:Tok></env:Header><env:Body><op:Echo xmlns:op="urn:test"/></env:Body></env:Envelope>"#;
        let parsed = parse_envelope(xml.as_bytes()).unwrap();
        assert_eq!(parsed.header_children.len(), 1);
        let header = std::str::from_utf8(&parsed.header_children[0]).unwrap();
        assert!(
            header.contains("a &amp; b"),
            "header entity/whitespace lost: {header}"
        );
    }

    #[test]
    fn serialize_envelope_wraps_body_in_soap12() {
        let body = Bytes::from_static(b"<op:Foo/>");
        let envelope = serialize_envelope(body, SoapVersion::Soap12);
        let s = std::str::from_utf8(&envelope).unwrap();
        assert!(
            s.contains(r#"xmlns:env="http://www.w3.org/2003/05/soap-envelope""#),
            "got: {s}"
        );
        assert!(s.contains("<env:Body>"), "got: {s}");
        assert!(s.contains("<op:Foo/>"), "got: {s}");
        assert!(s.starts_with("<env:Envelope"), "got: {s}");
    }

    #[test]
    fn parse_envelope_missing_envelope_element_returns_err() {
        let xml = r#"<notsoap:Root xmlns:notsoap="urn:x"><notsoap:Body/></notsoap:Root>"#;
        let result = parse_envelope(xml.as_bytes());
        assert!(result.is_err(), "Expected error for non-SOAP envelope");
    }

    #[test]
    fn parse_envelope_missing_body_returns_err() {
        let xml = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope">
  <env:Header/>
</env:Envelope>"#;
        let result = parse_envelope(xml.as_bytes());
        assert!(result.is_err());
        let fault = result.unwrap_err();
        assert!(
            fault.reason.contains("Missing Body"),
            "got: {}",
            fault.reason
        );
    }

    // SOAP 1.1 tests

    #[test]
    fn parse_envelope_soap11() {
        let xml = r#"<SOAP-ENV:Envelope xmlns:SOAP-ENV="http://schemas.xmlsoap.org/soap/envelope/">
  <SOAP-ENV:Body>
    <op:DoSomething xmlns:op="urn:test"/>
  </SOAP-ENV:Body>
</SOAP-ENV:Envelope>"#;
        let parsed = parse_envelope(xml.as_bytes()).unwrap();
        assert_eq!(parsed.soap_version, SoapVersion::Soap11);
        assert!(parsed.header_children.is_empty());
    }

    #[test]
    fn parse_envelope_soap11_with_header() {
        let xml = r#"<SOAP-ENV:Envelope xmlns:SOAP-ENV="http://schemas.xmlsoap.org/soap/envelope/">
  <SOAP-ENV:Header>
    <wsse:Security xmlns:wsse="urn:wssec"/>
  </SOAP-ENV:Header>
  <SOAP-ENV:Body>
    <op:DoSomething xmlns:op="urn:test"/>
  </SOAP-ENV:Body>
</SOAP-ENV:Envelope>"#;
        let parsed = parse_envelope(xml.as_bytes()).unwrap();
        assert_eq!(parsed.soap_version, SoapVersion::Soap11);
        assert_eq!(parsed.header_children.len(), 1);
    }

    #[test]
    fn parse_envelope_soap11_body_first_child() {
        let xml = r#"<SOAP-ENV:Envelope xmlns:SOAP-ENV="http://schemas.xmlsoap.org/soap/envelope/">
  <SOAP-ENV:Body>
    <op:DoSomething xmlns:op="urn:test"/>
  </SOAP-ENV:Body>
</SOAP-ENV:Envelope>"#;
        let parsed = parse_envelope(xml.as_bytes()).unwrap();
        let body_str = std::str::from_utf8(&parsed.body_element).unwrap();
        assert!(body_str.contains("DoSomething"), "body: {body_str}");
    }

    #[test]
    fn serialize_envelope_soap11() {
        let body = Bytes::from_static(b"<op:Foo/>");
        let envelope = serialize_envelope(body, SoapVersion::Soap11);
        let s = std::str::from_utf8(&envelope).unwrap();
        assert!(
            s.contains("http://schemas.xmlsoap.org/soap/envelope/"),
            "envelope should contain SOAP 1.1 namespace, got: {s}"
        );
        assert!(s.contains("<env:Body>"), "got: {s}");
        assert!(s.contains("<op:Foo/>"), "got: {s}");
        assert!(s.starts_with("<env:Envelope"), "got: {s}");
    }

    #[test]
    fn response_content_type_soap11() {
        assert_eq!(
            response_content_type(&SoapVersion::Soap11),
            "text/xml; charset=utf-8"
        );
    }

    #[test]
    fn response_content_type_soap12() {
        assert_eq!(
            response_content_type(&SoapVersion::Soap12),
            "application/soap+xml; charset=utf-8"
        );
    }

    // ── Finding #2 regression tests: namespace declared on Body/Header/operation element ──

    /// xmlns:tds declared on env:Body (not Envelope) must be re-emitted on the extracted fragment.
    #[test]
    fn namespace_declared_on_body_is_preserved_in_body_element() {
        let xml = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope">
  <env:Body xmlns:tds="http://www.onvif.org/ver10/device/wsdl">
    <tds:GetSystemDateAndTime/>
  </env:Body>
</env:Envelope>"#;
        let parsed = parse_envelope(xml.as_bytes()).unwrap();
        let body_str = std::str::from_utf8(&parsed.body_element).unwrap();
        assert!(
            body_str.contains("xmlns:tds")
                && body_str.contains("http://www.onvif.org/ver10/device/wsdl"),
            "body_element should contain tds namespace declared on Body, got: {body_str}"
        );
        assert!(
            body_str.contains("GetSystemDateAndTime"),
            "body_element should contain operation element, got: {body_str}"
        );
    }

    /// xmlns:wsse declared on the Header child itself (not Envelope) must be preserved.
    #[test]
    fn namespace_declared_on_header_child_is_preserved() {
        let xml = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope">
  <env:Header>
    <wsse:Security xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd">
      <wsse:UsernameToken><wsse:Username>user</wsse:Username></wsse:UsernameToken>
    </wsse:Security>
  </env:Header>
  <env:Body>
    <op:Ping xmlns:op="urn:test"/>
  </env:Body>
</env:Envelope>"#;
        let parsed = parse_envelope(xml.as_bytes()).unwrap();
        assert_eq!(parsed.header_children.len(), 1);
        let header_str = std::str::from_utf8(&parsed.header_children[0]).unwrap();
        // The extracted Security fragment must carry wsse namespace
        assert!(
            header_str.contains("xmlns:wsse")
                && header_str.contains("oasis-200401-wss-wssecurity-secext"),
            "header child must carry wsse namespace declared on it, got: {header_str}"
        );
        assert!(
            header_str.contains("UsernameToken"),
            "header child must retain content, got: {header_str}"
        );
    }

    /// xmlns:tds declared on the operation element itself (not Envelope or Body) must survive.
    #[test]
    fn namespace_declared_on_operation_element_is_preserved() {
        let xml = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope">
  <env:Body>
    <tds:GetCapabilities xmlns:tds="http://www.onvif.org/ver10/device/wsdl">
      <tds:Category>All</tds:Category>
    </tds:GetCapabilities>
  </env:Body>
</env:Envelope>"#;
        let parsed = parse_envelope(xml.as_bytes()).unwrap();
        let body_str = std::str::from_utf8(&parsed.body_element).unwrap();
        // xmlns:tds was declared on the operation element itself — must be in the fragment
        assert!(
            body_str.contains("xmlns:tds")
                && body_str.contains("http://www.onvif.org/ver10/device/wsdl"),
            "operation-element xmlns:tds must be present in extracted body fragment, got: {body_str}"
        );
        assert!(
            body_str.contains("GetCapabilities"),
            "body fragment must contain operation element name, got: {body_str}"
        );
    }

    /// Namespace declared on Header element (not Envelope, not child) must be in-scope for children.
    #[test]
    fn namespace_declared_on_header_element_propagates_to_children() {
        // xmlns:wsse on env:Header; child uses wsse: prefix — child fragment must carry it
        let xml = r#"<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope">
  <env:Header xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd">
    <wsse:Security/>
  </env:Header>
  <env:Body>
    <op:Op xmlns:op="urn:test"/>
  </env:Body>
</env:Envelope>"#;
        let parsed = parse_envelope(xml.as_bytes()).unwrap();
        assert_eq!(parsed.header_children.len(), 1);
        let header_str = std::str::from_utf8(&parsed.header_children[0]).unwrap();
        assert!(
            header_str.contains("xmlns:wsse"),
            "header child fragment must carry wsse namespace declared on Header element, got: {header_str}"
        );
    }
}
