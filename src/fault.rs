//! SOAP fault types and serialization for SOAP 1.1 and 1.2.
use crate::xml_escape::{escape_attr, escape_text};
use thiserror::Error;

const SOAP11_ENV_NS: &str = "http://schemas.xmlsoap.org/soap/envelope/";
const SOAP12_ENV_NS: &str = "http://www.w3.org/2003/05/soap-envelope";
const WSSE_NS: &str =
    "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd";

#[derive(Debug, Clone, PartialEq)]
pub enum FaultCode {
    VersionMismatch,
    MustUnderstand,
    DataEncodingUnknown,
    Sender,
    Receiver,
}

impl FaultCode {
    /// Returns the SOAP 1.2 fault code string (e.g. `"env:Sender"`, `"env:Receiver"`).
    /// Use this when serializing SOAP 1.2 responses.
    pub fn as_soap12_str(&self) -> &'static str {
        match self {
            FaultCode::VersionMismatch => "env:VersionMismatch",
            FaultCode::MustUnderstand => "env:MustUnderstand",
            FaultCode::DataEncodingUnknown => "env:DataEncodingUnknown",
            FaultCode::Sender => "env:Sender",
            FaultCode::Receiver => "env:Receiver",
        }
    }

    /// Returns the SOAP 1.1 fault code string (e.g. `"SOAP-ENV:Client"`, `"SOAP-ENV:Server"`).
    /// Matches the `xmlns:SOAP-ENV` prefix declared on SOAP 1.1 fault envelopes.
    pub fn as_soap11_str(&self) -> &'static str {
        match self {
            FaultCode::VersionMismatch => "SOAP-ENV:VersionMismatch",
            FaultCode::MustUnderstand => "SOAP-ENV:MustUnderstand",
            // DataEncodingUnknown has no SOAP 1.1 equivalent — map to Server per Apache CXF
            FaultCode::DataEncodingUnknown => "SOAP-ENV:Server",
            FaultCode::Sender => "SOAP-ENV:Client",
            FaultCode::Receiver => "SOAP-ENV:Server",
        }
    }
}

/// A hierarchical SOAP 1.2 `<env:Subcode>` entry (W3C SOAP 1.2 Part 1 §5.4.1.2).
///
/// Each subcode carries a namespace-qualified QName (`prefix:local` with `xmlns:prefix="namespace"`)
/// and an optional nested child subcode (used e.g. by ONVIF `ter:InvalidArgVal` → `ter:NoProfile`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoapSubcode {
    pub prefix: String,
    pub namespace: String,
    pub local: String,
    pub subcode: Option<Box<SoapSubcode>>,
}

impl SoapSubcode {
    pub fn new(
        prefix: impl Into<String>,
        namespace: impl Into<String>,
        local: impl Into<String>,
    ) -> Self {
        Self {
            prefix: prefix.into(),
            namespace: namespace.into(),
            local: local.into(),
            subcode: None,
        }
    }

    pub fn with_subcode(mut self, child: SoapSubcode) -> Self {
        self.subcode = Some(Box::new(child));
        self
    }

    fn to_soap12_xml(&self) -> String {
        let prefix = escape_attr(&self.prefix);
        let ns = escape_attr(&self.namespace);
        let local = escape_text(&self.local);
        let nested = match &self.subcode {
            Some(child) => child.to_soap12_xml(),
            None => String::new(),
        };
        if ns.is_empty() {
            format!("<env:Subcode><env:Value>{local}</env:Value>{nested}</env:Subcode>")
        } else {
            format!(
                r#"<env:Subcode><env:Value xmlns:{prefix}="{ns}">{prefix}:{local}</env:Value>{nested}</env:Subcode>"#
            )
        }
    }
}

/// A QName identifying a header block not understood by the SOAP node, serialized as
/// `<env:NotUnderstood qname="p:Local" xmlns:p="..."/>` in SOAP 1.2 `MustUnderstand` faults
/// (W3C SOAP 1.2 Part 1 §5.4.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotUnderstoodHeader {
    pub namespace: Option<String>,
    pub local: String,
}

#[derive(Debug, Clone, Error)]
#[error("SOAP Fault: {code:?} — {reason}")]
pub struct SoapFault {
    pub code: FaultCode,
    pub reason: String,
    pub detail: Option<String>,
    /// Raw, verbatim XML to emit as the fault detail child element (not escaped).
    /// Takes precedence over `detail` when both are set.
    pub detail_xml: Option<String>,
    /// Optional hierarchical SOAP 1.2 `<env:Subcode>` (boxed to keep `SoapFault` compact).
    pub subcode: Option<Box<SoapSubcode>>,
    /// Optional SOAP 1.2 metadata (`Node`, `Role`, `NotUnderstood`, `Upgrade`), boxed to keep
    /// `Result<_, SoapFault>` small.
    extra: Option<Box<SoapFaultExtra>>,
    /// Optional HTTP status code override (e.g. 401 Unauthorized). When `None`, the status code
    /// is derived from SOAP version and `FaultCode` per SOAP 1.1 §6.2 / SOAP 1.2 Part 2 Table 20.
    pub http_status: Option<u16>,
}

#[derive(Debug, Clone, Default)]
struct SoapFaultExtra {
    node: Option<String>,
    role: Option<String>,
    not_understood: Vec<NotUnderstoodHeader>,
    upgrade_envelopes: Vec<String>,
}

impl SoapFault {
    pub fn new(code: FaultCode, reason: impl Into<String>, detail: Option<String>) -> Self {
        Self {
            code,
            reason: reason.into(),
            detail,
            detail_xml: None,
            subcode: None,
            extra: None,
            http_status: None,
        }
    }

    fn extra_mut(&mut self) -> &mut SoapFaultExtra {
        self.extra
            .get_or_insert_with(|| Box::new(SoapFaultExtra::default()))
    }

    /// Attach a raw XML child element as the fault detail. The provided XML is emitted
    /// VERBATIM inside `<env:Detail>` (SOAP 1.2) / `<detail>` (SOAP 1.1) — it is NOT escaped,
    /// so the caller MUST supply well-formed XML. Takes precedence over the text `detail`.
    pub fn with_detail_xml(mut self, xml: impl Into<String>) -> Self {
        self.detail_xml = Some(xml.into());
        self
    }

    /// Attach a SOAP 1.2 `<env:Subcode>` (with optional nested subcodes).
    pub fn with_subcode(mut self, subcode: SoapSubcode) -> Self {
        self.subcode = Some(Box::new(subcode));
        self
    }

    /// Attach a SOAP 1.2 `<env:Node>` URI.
    pub fn with_node(mut self, node: impl Into<String>) -> Self {
        self.extra_mut().node = Some(node.into());
        self
    }

    /// Attach a SOAP 1.2 `<env:Role>` (or SOAP 1.1 `<faultactor>`) URI.
    pub fn with_role(mut self, role: impl Into<String>) -> Self {
        self.extra_mut().role = Some(role.into());
        self
    }

    /// Attach a `<env:NotUnderstood>` header block for a `MustUnderstand` fault.
    pub fn with_not_understood(
        mut self,
        namespace: Option<String>,
        local: impl Into<String>,
    ) -> Self {
        self.extra_mut().not_understood.push(NotUnderstoodHeader {
            namespace,
            local: local.into(),
        });
        self
    }

    /// Attach `<env:Upgrade>` supported envelope namespaces for a `VersionMismatch` fault.
    pub fn with_upgrade_envelopes(mut self, namespaces: Vec<String>) -> Self {
        self.extra_mut().upgrade_envelopes = namespaces;
        self
    }

    /// Override the HTTP status code used when sending this fault.
    pub fn with_http_status(mut self, status: u16) -> Self {
        self.http_status = Some(status);
        self
    }

    /// Compute the spec-compliant HTTP status code for this fault and SOAP version.
    ///
    /// - SOAP 1.1 §6.2: all faults return `500 Internal Server Error`.
    /// - SOAP 1.2 Part 2 §7.5.1.2 Table 20: `env:Sender` returns `400 Bad Request`;
    ///   `env:Receiver`, `env:VersionMismatch`, `env:MustUnderstand`, and
    ///   `env:DataEncodingUnknown` return `500 Internal Server Error`.
    pub fn http_status_code(&self, version: &crate::wsdl::definitions::SoapVersion) -> u16 {
        if let Some(status) = self.http_status {
            return status;
        }
        match version {
            crate::wsdl::definitions::SoapVersion::Soap11 => 500,
            crate::wsdl::definitions::SoapVersion::Soap12 => match self.code {
                FaultCode::Sender => 400,
                FaultCode::Receiver
                | FaultCode::VersionMismatch
                | FaultCode::MustUnderstand
                | FaultCode::DataEncodingUnknown => 500,
            },
        }
    }

    pub fn sender(reason: impl Into<String>) -> Self {
        Self::new(FaultCode::Sender, reason, None)
    }

    pub fn receiver(reason: impl Into<String>) -> Self {
        Self::new(FaultCode::Receiver, reason, None)
    }

    pub fn version_mismatch() -> Self {
        Self::new(FaultCode::VersionMismatch, "SOAP version mismatch", None)
            .with_upgrade_envelopes(vec![SOAP12_ENV_NS.to_string(), SOAP11_ENV_NS.to_string()])
    }

    pub fn must_understand(header: &str) -> Self {
        Self::new(
            FaultCode::MustUnderstand,
            format!("Header not understood: {header}"),
            None,
        )
    }

    pub fn must_understand_headers(headers: Vec<NotUnderstoodHeader>) -> Self {
        let names: Vec<String> = headers
            .iter()
            .map(|h| match &h.namespace {
                Some(ns) => format!("{{{ns}}}{}", h.local),
                None => h.local.clone(),
            })
            .collect();
        let mut fault = Self::new(
            FaultCode::MustUnderstand,
            format!("Header not understood: {}", names.join(", ")),
            None,
        );
        fault.extra_mut().not_understood = headers;
        fault
    }

    /// Construct a WS-Security fault with the OASIS WS-Security Core §12 fault code
    /// (e.g. `"FailedAuthentication"`, `"InvalidSecurity"`, `"InvalidSecurityToken"`,
    /// `"UnsupportedSecurityToken"`, `"FailedCheck"`, `"MessageExpired"`).
    pub fn wsse(local_code: &str, reason: impl Into<String>) -> Self {
        Self::sender(reason).with_subcode(SoapSubcode::new("wsse", WSSE_NS, local_code))
    }

    pub fn action_not_supported(action: &str) -> Self {
        Self::new(
            FaultCode::Sender,
            format!("Action not supported: {action}"),
            None,
        )
    }

    /// Serialize to a complete SOAP envelope. Version determines fault structure and code names.
    /// SOAP 1.2 uses nested Code/Reason (existing to_xml_bytes). SOAP 1.1 uses flat
    /// faultcode/faultstring per W3C SOAP 1.1 spec Section 4.4.
    pub fn to_xml_bytes_versioned(
        &self,
        version: &crate::wsdl::definitions::SoapVersion,
    ) -> Vec<u8> {
        match version {
            crate::wsdl::definitions::SoapVersion::Soap12 => self.to_xml_bytes(),
            crate::wsdl::definitions::SoapVersion::Soap11 => self.to_xml_bytes_v11(),
        }
    }

    fn to_xml_bytes_v11(&self) -> Vec<u8> {
        let faultcode_el = if let Some(sub) = &self.subcode {
            if sub.namespace == WSSE_NS {
                let prefix = escape_attr(&sub.prefix);
                let ns = escape_attr(&sub.namespace);
                let local = escape_text(&sub.local);
                format!(r#"<faultcode xmlns:{prefix}="{ns}">{prefix}:{local}</faultcode>"#)
            } else {
                format!("<faultcode>{}</faultcode>", self.code.as_soap11_str())
            }
        } else {
            format!("<faultcode>{}</faultcode>", self.code.as_soap11_str())
        };
        let reason = escape_text(&self.reason);
        let actor_xml = match self.extra.as_ref().and_then(|e| e.role.as_deref()) {
            Some(r) => format!("<faultactor>{}</faultactor>", escape_text(r)),
            None => String::new(),
        };
        let detail_xml = if let Some(raw) = &self.detail_xml {
            format!("<detail>{raw}</detail>")
        } else {
            match &self.detail {
                Some(detail) => format!("<detail>{}</detail>", escape_text(detail)),
                None => String::new(),
            }
        };
        format!(
            r#"<SOAP-ENV:Envelope xmlns:SOAP-ENV="{SOAP11_ENV_NS}"><SOAP-ENV:Body><SOAP-ENV:Fault>{faultcode_el}<faultstring>{reason}</faultstring>{actor_xml}{detail_xml}</SOAP-ENV:Fault></SOAP-ENV:Body></SOAP-ENV:Envelope>"#
        )
        .into_bytes()
    }

    /// Serialize to a complete SOAP 1.2 envelope XML string.
    ///
    /// HTTP status codes follow W3C SOAP 1.2 Part 2 §7.5.1.2 Table 20 (`400` for `Sender`,
    /// `500` for `Receiver`/`VersionMismatch`/`MustUnderstand`/`DataEncodingUnknown`); see
    /// [`SoapFault::http_status_code`].
    pub fn to_xml_bytes(&self) -> Vec<u8> {
        let code = self.code.as_soap12_str();
        let reason = escape_text(&self.reason);

        let subcode_xml = match &self.subcode {
            Some(sub) => sub.to_soap12_xml(),
            None => String::new(),
        };

        let node_xml = match self.extra.as_ref().and_then(|e| e.node.as_deref()) {
            Some(n) => format!("<env:Node>{}</env:Node>", escape_text(n)),
            None => String::new(),
        };

        let role_xml = match self.extra.as_ref().and_then(|e| e.role.as_deref()) {
            Some(r) => format!("<env:Role>{}</env:Role>", escape_text(r)),
            None => String::new(),
        };

        // SOAP 1.2 env:Detail is element-only (xs:any children; no character data).
        // The human-readable message is already in Reason/Text, so when only a
        // plain-text `detail` is set we emit nothing rather than invalid chardata (F-3).
        let detail_xml = if let Some(raw) = &self.detail_xml {
            format!("<env:Detail>{raw}</env:Detail>")
        } else {
            String::new()
        };

        // Build optional <env:Header> for NotUnderstood (§5.4.8) and Upgrade (§5.4.7).
        let mut header_blocks = String::new();
        if let Some(extra) = &self.extra {
            for (idx, h) in extra.not_understood.iter().enumerate() {
                let local = escape_attr(&h.local);
                if let Some(ns) = &h.namespace {
                    let p = format!("nu{idx}");
                    let ns_esc = escape_attr(ns);
                    header_blocks.push_str(&format!(
                        r#"<env:NotUnderstood qname="{p}:{local}" xmlns:{p}="{ns_esc}"/>"#
                    ));
                } else {
                    header_blocks.push_str(&format!(r#"<env:NotUnderstood qname="{local}"/>"#));
                }
            }
            if self.code == FaultCode::VersionMismatch && !extra.upgrade_envelopes.is_empty() {
                header_blocks.push_str("<env:Upgrade>");
                for (idx, ns) in extra.upgrade_envelopes.iter().enumerate() {
                    let p = format!("ns{idx}");
                    let ns_esc = escape_attr(ns);
                    header_blocks.push_str(&format!(
                        r#"<env:SupportedEnvelope qname="{p}:Envelope" xmlns:{p}="{ns_esc}"/>"#
                    ));
                }
                header_blocks.push_str("</env:Upgrade>");
            }
        }
        let header_xml = if header_blocks.is_empty() {
            String::new()
        } else {
            format!("<env:Header>{header_blocks}</env:Header>")
        };

        let xml = format!(
            r#"<env:Envelope xmlns:env="{SOAP12_ENV_NS}">{header_xml}<env:Body><env:Fault><env:Code><env:Value>{code}</env:Value>{subcode_xml}</env:Code><env:Reason><env:Text xml:lang="en">{reason}</env:Text></env:Reason>{node_xml}{role_xml}{detail_xml}</env:Fault></env:Body></env:Envelope>"#
        );

        xml.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fault_code_sender_as_soap12_str() {
        assert_eq!(FaultCode::Sender.as_soap12_str(), "env:Sender");
    }

    #[test]
    fn fault_code_receiver_as_soap12_str() {
        assert_eq!(FaultCode::Receiver.as_soap12_str(), "env:Receiver");
    }

    #[test]
    fn fault_code_version_mismatch_as_soap12_str() {
        assert_eq!(
            FaultCode::VersionMismatch.as_soap12_str(),
            "env:VersionMismatch"
        );
    }

    #[test]
    fn fault_code_must_understand_as_soap12_str() {
        assert_eq!(
            FaultCode::MustUnderstand.as_soap12_str(),
            "env:MustUnderstand"
        );
    }

    #[test]
    fn fault_code_data_encoding_unknown_as_soap12_str() {
        assert_eq!(
            FaultCode::DataEncodingUnknown.as_soap12_str(),
            "env:DataEncodingUnknown"
        );
    }

    #[test]
    fn fault_code_sender_as_soap11_str() {
        assert_eq!(FaultCode::Sender.as_soap11_str(), "SOAP-ENV:Client");
    }

    #[test]
    fn fault_code_receiver_as_soap11_str() {
        assert_eq!(FaultCode::Receiver.as_soap11_str(), "SOAP-ENV:Server");
    }

    #[test]
    fn fault_code_version_mismatch_as_soap11_str() {
        assert_eq!(
            FaultCode::VersionMismatch.as_soap11_str(),
            "SOAP-ENV:VersionMismatch"
        );
    }

    #[test]
    fn fault_code_must_understand_as_soap11_str() {
        assert_eq!(
            FaultCode::MustUnderstand.as_soap11_str(),
            "SOAP-ENV:MustUnderstand"
        );
    }

    #[test]
    fn fault_code_data_encoding_unknown_as_soap11_str() {
        // DataEncodingUnknown has no SOAP 1.1 equivalent — maps to SOAP-ENV:Server
        assert_eq!(
            FaultCode::DataEncodingUnknown.as_soap11_str(),
            "SOAP-ENV:Server"
        );
    }

    #[test]
    fn serialize_sender_fault_contains_env_sender() {
        let fault = SoapFault::sender("Bad request");
        let xml = String::from_utf8(fault.to_xml_bytes()).unwrap();
        assert!(
            xml.contains("<env:Value>env:Sender</env:Value>"),
            "Expected env:Sender in XML, got: {xml}"
        );
    }

    #[test]
    fn serialize_receiver_fault_contains_env_receiver() {
        let fault = SoapFault::receiver("Internal error");
        let xml = String::from_utf8(fault.to_xml_bytes()).unwrap();
        assert!(
            xml.contains("<env:Value>env:Receiver</env:Value>"),
            "Expected env:Receiver in XML, got: {xml}"
        );
    }

    #[test]
    fn serialize_fault_wraps_in_soap12_envelope() {
        let fault = SoapFault::sender("test");
        let xml = String::from_utf8(fault.to_xml_bytes()).unwrap();
        assert!(
            xml.contains(r#"xmlns:env="http://www.w3.org/2003/05/soap-envelope""#),
            "Expected SOAP 1.2 namespace in XML, got: {xml}"
        );
        assert!(xml.starts_with("<env:Envelope"), "Expected envelope root");
        assert!(xml.contains("<env:Body>"), "Expected Body element");
        assert!(xml.contains("<env:Fault>"), "Expected Fault element");
    }

    #[test]
    fn serialize_fault_reason_included() {
        let fault = SoapFault::sender("Custom reason text");
        let xml = String::from_utf8(fault.to_xml_bytes()).unwrap();
        assert!(
            xml.contains("Custom reason text"),
            "Expected reason in XML, got: {xml}"
        );
        assert!(
            xml.contains(r#"<env:Text xml:lang="en">"#),
            "Expected Text element with lang"
        );
    }

    #[test]
    fn serialize_fault_no_detail_when_none() {
        let fault = SoapFault::sender("test");
        let xml = String::from_utf8(fault.to_xml_bytes()).unwrap();
        assert!(
            !xml.contains("<env:Detail>"),
            "Expected no Detail element when detail is None, got: {xml}"
        );
    }

    #[test]
    fn serialize_fault_with_detail() {
        // SOAP 1.2 env:Detail is element-only — a plain-text `detail` has no valid
        // place there (F-3). The reason is already in Reason/Text, so no env:Detail
        // is emitted. The reason string must still appear in the envelope.
        let fault = SoapFault::new(
            FaultCode::Receiver,
            "Internal error",
            Some("extra info".to_string()),
        );
        let xml = String::from_utf8(fault.to_xml_bytes()).unwrap();
        assert!(
            !xml.contains("<env:Detail>extra info</env:Detail>"),
            "SOAP 1.2 must not emit char-data in env:Detail (F-3): {xml}"
        );
        assert!(
            !xml.contains("<env:Detail>"),
            "No env:Detail at all for plain-text detail (F-3): {xml}"
        );
        assert!(
            xml.contains("Internal error"),
            "Reason must still be in Reason/Text: {xml}"
        );
    }

    #[test]
    fn version_mismatch_convenience() {
        let fault = SoapFault::version_mismatch();
        assert_eq!(fault.code, FaultCode::VersionMismatch);
        let xml = String::from_utf8(fault.to_xml_bytes()).unwrap();
        assert!(xml.contains("<env:Value>env:VersionMismatch</env:Value>"));
    }

    #[test]
    fn must_understand_convenience() {
        let fault = SoapFault::must_understand("MyHeader");
        assert_eq!(fault.code, FaultCode::MustUnderstand);
        let xml = String::from_utf8(fault.to_xml_bytes()).unwrap();
        assert!(xml.contains("<env:Value>env:MustUnderstand</env:Value>"));
        assert!(xml.contains("MyHeader"));
    }

    #[test]
    fn action_not_supported_is_sender_fault() {
        let fault = SoapFault::action_not_supported("urn:SomeAction");
        assert_eq!(fault.code, FaultCode::Sender);
        let xml = String::from_utf8(fault.to_xml_bytes()).unwrap();
        assert!(xml.contains("<env:Value>env:Sender</env:Value>"));
        assert!(xml.contains("urn:SomeAction"));
    }

    // ── SOAP 1.1 fault tests (TDD RED) ───────────────────────────────────────

    #[test]
    fn fault_soap11_structure() {
        let fault = SoapFault::sender("bad");
        let xml = String::from_utf8(fault.to_xml_bytes_v11()).unwrap();
        assert!(
            xml.contains("<faultcode>"),
            "Expected <faultcode>, got: {xml}"
        );
        assert!(
            xml.contains("<faultstring>"),
            "Expected <faultstring>, got: {xml}"
        );
        assert!(
            xml.contains("SOAP-ENV:Fault"),
            "Expected SOAP-ENV:Fault, got: {xml}"
        );
        assert!(
            !xml.contains("<env:Code>"),
            "Should NOT contain <env:Code>, got: {xml}"
        );
        assert!(
            !xml.contains("<env:Reason>"),
            "Should NOT contain <env:Reason>, got: {xml}"
        );
    }

    #[test]
    fn fault_soap11_namespace() {
        let fault = SoapFault::sender("bad");
        let xml = String::from_utf8(fault.to_xml_bytes_v11()).unwrap();
        assert!(
            xml.contains(r#"xmlns:SOAP-ENV="http://schemas.xmlsoap.org/soap/envelope/""#),
            "Expected SOAP 1.1 namespace on Envelope, got: {xml}"
        );
    }

    #[test]
    fn fault_soap11_wraps_in_envelope() {
        let fault = SoapFault::sender("bad");
        let xml = String::from_utf8(fault.to_xml_bytes_v11()).unwrap();
        assert!(
            xml.starts_with("<SOAP-ENV:Envelope"),
            "Expected SOAP-ENV:Envelope root, got: {xml}"
        );
        assert!(
            xml.contains("<SOAP-ENV:Body>"),
            "Expected <SOAP-ENV:Body>, got: {xml}"
        );
    }

    #[test]
    fn fault_code_sender_maps_to_client() {
        let fault = SoapFault::sender("bad");
        let xml = String::from_utf8(fault.to_xml_bytes_v11()).unwrap();
        assert!(
            xml.contains("<faultcode>SOAP-ENV:Client</faultcode>"),
            "Expected SOAP-ENV:Client, got: {xml}"
        );
    }

    #[test]
    fn fault_code_receiver_maps_to_server() {
        let fault = SoapFault::receiver("internal");
        let xml = String::from_utf8(fault.to_xml_bytes_v11()).unwrap();
        assert!(
            xml.contains("<faultcode>SOAP-ENV:Server</faultcode>"),
            "Expected SOAP-ENV:Server, got: {xml}"
        );
    }

    #[test]
    fn fault_code_version_mismatch_soap11() {
        let fault = SoapFault::version_mismatch();
        let xml = String::from_utf8(fault.to_xml_bytes_v11()).unwrap();
        assert!(
            xml.contains("<faultcode>SOAP-ENV:VersionMismatch</faultcode>"),
            "Expected SOAP-ENV:VersionMismatch, got: {xml}"
        );
    }

    #[test]
    fn fault_code_must_understand_soap11() {
        let fault = SoapFault::must_understand("MyHeader");
        let xml = String::from_utf8(fault.to_xml_bytes_v11()).unwrap();
        assert!(
            xml.contains("<faultcode>SOAP-ENV:MustUnderstand</faultcode>"),
            "Expected SOAP-ENV:MustUnderstand, got: {xml}"
        );
    }

    #[test]
    fn fault_code_data_encoding_unknown_soap11() {
        let fault = SoapFault::new(FaultCode::DataEncodingUnknown, "enc error", None);
        let xml = String::from_utf8(fault.to_xml_bytes_v11()).unwrap();
        assert!(
            xml.contains("<faultcode>SOAP-ENV:Server</faultcode>"),
            "Expected SOAP-ENV:Server (no 1.1 equivalent for DataEncodingUnknown), got: {xml}"
        );
    }

    #[test]
    fn fault_soap11_with_detail() {
        let fault = SoapFault::new(
            FaultCode::Receiver,
            "Internal error",
            Some("extra info".to_string()),
        );
        let xml = String::from_utf8(fault.to_xml_bytes_v11()).unwrap();
        assert!(
            xml.contains("<detail>extra info</detail>"),
            "Expected <detail> element with content, got: {xml}"
        );
    }

    #[test]
    fn fault_soap11_no_detail_when_none() {
        let fault = SoapFault::sender("test");
        let xml = String::from_utf8(fault.to_xml_bytes_v11()).unwrap();
        assert!(
            !xml.contains("<detail>"),
            "Expected no <detail> when detail is None, got: {xml}"
        );
    }

    #[test]
    fn to_xml_bytes_versioned_soap12_calls_existing() {
        use crate::wsdl::definitions::SoapVersion;
        let fault = SoapFault::sender("test");
        let v12 = fault.to_xml_bytes_versioned(&SoapVersion::Soap12);
        let existing = fault.to_xml_bytes();
        assert_eq!(
            v12, existing,
            "Soap12 path should produce identical output to to_xml_bytes()"
        );
    }

    #[test]
    fn to_xml_bytes_versioned_soap11_calls_v11() {
        use crate::wsdl::definitions::SoapVersion;
        let fault = SoapFault::sender("test");
        let v11_versioned = fault.to_xml_bytes_versioned(&SoapVersion::Soap11);
        let v11_direct = fault.to_xml_bytes_v11();
        assert_eq!(
            v11_versioned, v11_direct,
            "Soap11 path should produce identical output to to_xml_bytes_v11()"
        );
    }

    // ── XML escaping tests (Finding #1) ──────────────────────────────────────

    /// Verify that reason and detail containing all five XML special characters
    /// (`& < > " '`) are properly escaped and the resulting document parses as
    /// well-formed XML.  Uses quick_xml to parse the envelope so any unescaped
    /// entity or unbound prefix would surface as a parse error.
    #[test]
    fn soap12_fault_special_chars_in_reason_and_detail_are_escaped() {
        use quick_xml::events::Event;
        use quick_xml::Reader;

        let special = r#"& < > " '"#;
        let fault = SoapFault::new(FaultCode::Sender, special, Some(special.to_string()));
        let xml_bytes = fault.to_xml_bytes();
        let xml_str = String::from_utf8(xml_bytes.clone()).unwrap();

        // The raw ampersand must NOT appear unescaped in the output.
        // We check that the literal "& " (ampersand-space) is absent — the namespace
        // URI http://... does not contain "& ", so any match is from the dynamic value.
        assert!(
            !xml_str.contains("& "),
            "Unescaped '& ' found in SOAP 1.2 fault XML: {xml_str}"
        );
        // The escaped forms must be present.
        assert!(xml_str.contains("&amp;"), "Expected &amp;: {xml_str}");
        assert!(xml_str.contains("&lt;"), "Expected &lt;: {xml_str}");
        assert!(xml_str.contains("&gt;"), "Expected &gt;: {xml_str}");
        assert!(xml_str.contains("&quot;"), "Expected &quot;: {xml_str}");
        assert!(xml_str.contains("&apos;"), "Expected &apos;: {xml_str}");

        // Parse with quick_xml to confirm the document is well-formed XML.
        // Any unescaped `<` or bare `&` would cause a parse error here (the
        // expect() would panic with an XML error rather than the assertions below).
        // Parse with quick_xml to confirm the document is well-formed XML.
        // A bare `&` or unescaped `<` would cause a parse error on the expect().
        let mut reader = Reader::from_str(&xml_str);
        reader.config_mut().trim_text(true);
        let mut buf = Vec::new();
        let mut event_count = 0usize;
        loop {
            let is_eof = {
                let ev = reader
                    .read_event_into(&mut buf)
                    .expect("XML must parse as well-formed");
                matches!(ev, Event::Eof)
            };
            buf.clear();
            if is_eof {
                break;
            }
            event_count += 1;
        }
        assert!(event_count > 0, "Expected at least one XML event");
    }

    // ── detail_xml (raw XML child) tests ────────────────────────────────────

    #[test]
    fn serialize_fault_with_raw_xml_detail_soap12() {
        let fault = SoapFault::sender("bad")
            .with_detail_xml(r#"<c:Info xmlns:c="urn:x"><c:Code>42</c:Code></c:Info>"#);
        let xml = String::from_utf8(fault.to_xml_bytes()).unwrap();
        // raw child present, NOT escaped:
        assert!(
            xml.contains(
                r#"<env:Detail><c:Info xmlns:c="urn:x"><c:Code>42</c:Code></c:Info></env:Detail>"#
            ),
            "got: {xml}"
        );
        assert!(
            !xml.contains("&lt;c:Info"),
            "detail must not be escaped: {xml}"
        );
    }

    #[test]
    fn serialize_fault_with_raw_xml_detail_soap11() {
        let fault =
            SoapFault::sender("bad").with_detail_xml(r#"<c:Info xmlns:c="urn:x">x</c:Info>"#);
        let xml = String::from_utf8(fault.to_xml_bytes_v11()).unwrap();
        assert!(
            xml.contains(r#"<detail><c:Info xmlns:c="urn:x">x</c:Info></detail>"#),
            "got: {xml}"
        );
        assert!(
            !xml.contains("&lt;c:Info"),
            "detail must not be escaped: {xml}"
        );
    }

    #[test]
    fn detail_xml_takes_precedence_over_text_detail() {
        let fault = SoapFault::new(FaultCode::Sender, "r", Some("plaintext".into()))
            .with_detail_xml("<x:Y xmlns:x=\"urn:z\"/>");
        let xml = String::from_utf8(fault.to_xml_bytes()).unwrap();
        assert!(
            xml.contains("<x:Y xmlns:x=\"urn:z\"/>"),
            "raw xml should win: {xml}"
        );
        assert!(
            !xml.contains("plaintext"),
            "text detail should be suppressed when detail_xml set: {xml}"
        );
    }

    #[test]
    fn existing_text_detail_still_escaped_when_no_xml() {
        // SOAP 1.2: plain-text `detail` has no valid place in element-only env:Detail
        // (F-3). The human-readable message is already in Reason/Text. Assert no
        // env:Detail element is emitted — the text is dropped, not wrapped.
        let fault = SoapFault::new(FaultCode::Sender, "r", Some("a < b & c".into()));
        let xml = String::from_utf8(fault.to_xml_bytes()).unwrap();
        assert!(
            !xml.contains("<env:Detail>"),
            "SOAP 1.2: env:Detail must not be emitted for plain-text detail (F-3): {xml}"
        );
    }

    // ── F-3: SOAP 1.2 env:Detail is element-only ────────────────────────────

    /// SOAP 1.2 env:Detail has element-only content (xs:any children, no text).
    /// When only a plain-text `detail` is set (no `detail_xml`), no env:Detail
    /// element should appear in the output — the reason is already in Reason/Text.
    #[test]
    fn soap12_text_detail_does_not_emit_env_detail_chardata() {
        let fault = SoapFault::new(
            FaultCode::Receiver,
            "Internal error",
            Some("plain text detail".to_string()),
        );
        let xml = String::from_utf8(fault.to_xml_bytes()).unwrap();
        // Must NOT emit <env:Detail> wrapping character data
        assert!(
            !xml.contains("<env:Detail>plain text detail</env:Detail>"),
            "SOAP 1.2 env:Detail must not contain character data (F-3): {xml}"
        );
        // Must NOT emit env:Detail at all when only text detail is present
        assert!(
            !xml.contains("<env:Detail>"),
            "SOAP 1.2 env:Detail must not be emitted for plain-text detail (F-3): {xml}"
        );
        // The reason must still be present in Reason/Text
        assert!(
            xml.contains("Internal error"),
            "Reason must still appear in Reason/Text: {xml}"
        );
    }

    /// SOAP 1.2: when detail_xml (a real element) is set, env:Detail is still emitted
    /// with the raw element child — this path is valid and must remain unchanged.
    #[test]
    fn soap12_detail_xml_element_still_emits_env_detail() {
        let fault = SoapFault::new(
            FaultCode::Receiver,
            "Internal error",
            Some("plain text".to_string()),
        )
        .with_detail_xml("<c:Child xmlns:c=\"urn:x\"/>");
        let xml = String::from_utf8(fault.to_xml_bytes()).unwrap();
        assert!(
            xml.contains("<env:Detail><c:Child xmlns:c=\"urn:x\"/></env:Detail>"),
            "detail_xml element path must still emit env:Detail: {xml}"
        );
    }

    #[test]
    fn soap11_fault_special_chars_in_reason_and_detail_are_escaped() {
        use quick_xml::events::Event;
        use quick_xml::Reader;

        let special = r#"& < > " '"#;
        let fault = SoapFault::new(FaultCode::Sender, special, Some(special.to_string()));
        let xml_bytes = fault.to_xml_bytes_v11();
        let xml_str = String::from_utf8(xml_bytes).unwrap();

        assert!(
            !xml_str.contains("& "),
            "Unescaped '& ' found in SOAP 1.1 fault XML: {xml_str}"
        );
        assert!(xml_str.contains("&amp;"), "Expected &amp;: {xml_str}");
        assert!(xml_str.contains("&lt;"), "Expected &lt;: {xml_str}");

        // Parse to confirm well-formed.
        let mut reader = Reader::from_str(&xml_str);
        reader.config_mut().trim_text(true);
        let mut buf = Vec::new();
        loop {
            let is_eof = {
                let ev = reader.read_event_into(&mut buf).expect("XML must parse");
                matches!(ev, Event::Eof)
            };
            buf.clear();
            if is_eof {
                break;
            }
        }
    }
}
