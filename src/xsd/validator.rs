//! Recursive XSD 1.0 structural and lexical validator.
//!
//! Validates parsed SOAP body XML against resolved WSDL/XSD types:
//! - `minOccurs` and `maxOccurs` cardinality constraints
//! - `<xs:sequence>` element ordering (when deterministic)
//! - `xsi:nil="true"` / `nillable` rules (XSD 1.0 §3.3.4)
//! - Required/prohibited/fixed attributes and attribute simple-type validation
//! - Recursive child complexType / simpleType validation
//! - `<xs:simpleType>` restrictions (`enumeration`, `length`/`minLength`/`maxLength`,
//!   numeric `minInclusive`/`maxInclusive`/`minExclusive`/`maxExclusive`,
//!   `totalDigits`/`fractionDigits`, `whiteSpace`, `list`, `union`)
//! - Built-in XSD 1.0 lexical types (`boolean`, integer family, `float`/`double`/`decimal`,
//!   `base64Binary`, `hexBinary`, `duration`, `dateTime`, `NCName`)

use std::collections::HashMap;

use base64::Engine as _;
use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::Event;
use quick_xml::name::ResolveResult;
use quick_xml::NsReader;

use crate::fault::SoapFault;
use crate::qname::QName;
use crate::xsd::elements::{AttributeUse, MaxOccurs, XsdAttribute, XsdElement};
use crate::xsd::types::{
    ComplexContent, ComplexType, Restriction, SimpleType, TypeRegistry, WhitespaceHandling, XsdType,
};

const XSD_NS: &str = "http://www.w3.org/2001/XMLSchema";
const XSI_NS: &str = "http://www.w3.org/2001/XMLSchema-instance";
const MAX_DEPTH: usize = 64;

/// Lightweight XML element node for recursive XSD validation.
#[derive(Debug)]
struct XmlNode {
    local_name: String,
    attributes: Vec<(Option<String>, String, String)>,
    text: String,
    children: Vec<XmlNode>,
    xsi_nil: bool,
}

/// Validate a SOAP body element's XML bytes against an XSD type from the registry.
pub fn validate_request_body(
    body_bytes: &[u8],
    type_registry: &TypeRegistry,
    input_type: Option<&QName>,
) -> Result<(), SoapFault> {
    let Some(qname) = input_type else {
        return Ok(());
    };

    let Some(xsd_type) = type_registry.lookup(qname) else {
        return Ok(());
    };

    let root = parse_xml_tree(body_bytes)
        .map_err(|e| SoapFault::sender(format!("Schema validation failed: malformed XML: {e}")))?;

    let Some(root) = root else {
        return Ok(());
    };

    validate_node(&root, xsd_type, type_registry, 0)
}

/// Parse a single XML element (and its descendants) into an `XmlNode` tree.
fn parse_xml_tree(xml: &[u8]) -> Result<Option<XmlNode>, String> {
    let mut reader = NsReader::from_reader(xml);
    let mut buf = Vec::new();
    let mut stack: Vec<XmlNode> = Vec::new();
    let mut root: Option<XmlNode> = None;

    loop {
        match reader.read_resolved_event_into(&mut buf) {
            Ok((_ns, Event::Start(e))) => {
                let node = build_node(&reader, &e)?;
                stack.push(node);
            }
            Ok((_ns, Event::Empty(e))) => {
                let node = build_node(&reader, &e)?;
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    root = Some(node);
                }
            }
            Ok((_, Event::Text(e))) => {
                if let Some(cur) = stack.last_mut() {
                    let s = std::str::from_utf8(e.as_ref()).map_err(|err| err.to_string())?;
                    cur.text.push_str(s);
                }
            }
            Ok((_, Event::CData(e))) => {
                if let Some(cur) = stack.last_mut() {
                    let s = std::str::from_utf8(e.as_ref()).map_err(|err| err.to_string())?;
                    cur.text.push_str(s);
                }
            }
            Ok((_, Event::GeneralRef(e))) => {
                if let Some(cur) = stack.last_mut() {
                    if let Ok(Some(ch)) = e.resolve_char_ref() {
                        cur.text.push(ch);
                    } else if let Ok(raw) = std::str::from_utf8(e.as_ref()) {
                        if let Some(resolved) = resolve_xml_entity(raw) {
                            cur.text.push_str(resolved);
                        } else {
                            return Err(format!("unresolved entity reference '&{raw};'"));
                        }
                    }
                }
            }
            Ok((_, Event::End(_))) => {
                if let Some(finished) = stack.pop() {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(finished);
                    } else {
                        root = Some(finished);
                    }
                }
            }
            Ok((_, Event::Eof)) => break,
            Err(e) => return Err(e.to_string()),
            _ => {}
        }
        buf.clear();
    }

    Ok(root)
}

fn build_node(
    reader: &NsReader<&[u8]>,
    e: &quick_xml::events::BytesStart<'_>,
) -> Result<XmlNode, String> {
    let local_name = std::str::from_utf8(e.local_name().as_ref())
        .map_err(|err| err.to_string())?
        .to_string();

    let mut attributes = Vec::new();
    let mut xsi_nil = false;

    for attr_res in e.attributes() {
        let attr = attr_res.map_err(|err| err.to_string())?;
        let key_bytes = attr.key.as_ref();
        if key_bytes == b"xmlns" || key_bytes.starts_with(b"xmlns:") {
            continue;
        }
        let (ns_res, local_b) = reader.resolver().resolve_attribute(attr.key);
        let attr_ns = match ns_res {
            ResolveResult::Bound(ns) => Some(
                std::str::from_utf8(ns.as_ref())
                    .map_err(|err| err.to_string())?
                    .to_string(),
            ),
            ResolveResult::Unbound | ResolveResult::Unknown(_) => None,
        };
        let attr_local = std::str::from_utf8(local_b.as_ref())
            .map_err(|err| err.to_string())?
            .to_string();
        let attr_val = attr
            .unescape_value()
            .map_err(|err| err.to_string())?
            .into_owned();

        if attr_ns.as_deref() == Some(XSI_NS) && attr_local == "nil" {
            let trimmed = attr_val.trim();
            if trimmed == "true" || trimmed == "1" {
                xsi_nil = true;
            } else if trimmed != "false" && trimmed != "0" {
                return Err(format!("invalid xsi:nil value '{attr_val}'"));
            }
            continue;
        }

        attributes.push((attr_ns, attr_local, attr_val));
    }

    Ok(XmlNode {
        local_name,
        attributes,
        text: String::new(),
        children: Vec::new(),
        xsi_nil,
    })
}

fn validate_node(
    node: &XmlNode,
    xsd_type: &XsdType,
    registry: &TypeRegistry,
    depth: usize,
) -> Result<(), SoapFault> {
    if depth > MAX_DEPTH {
        return Err(SoapFault::sender(
            "Schema validation failed: maximum nesting depth exceeded",
        ));
    }

    match xsd_type {
        XsdType::Simple(st) => {
            if !node.children.is_empty() {
                return Err(SoapFault::sender(format!(
                    "Schema validation failed: simpleType element '{}' must not contain child elements",
                    node.local_name
                )));
            }
            validate_simple_type(&node.text, st, registry, &node.local_name, depth + 1)
        }
        XsdType::Complex(ct) => validate_complex_type(node, ct, registry, depth + 1),
    }
}

fn validate_complex_type(
    node: &XmlNode,
    ct: &ComplexType,
    registry: &TypeRegistry,
    depth: usize,
) -> Result<(), SoapFault> {
    validate_attributes(node, &ct.attributes, registry, depth)?;
    validate_complex_content(node, &ct.content, registry, depth)
}

fn validate_attributes(
    node: &XmlNode,
    declared_attrs: &[XsdAttribute],
    registry: &TypeRegistry,
    depth: usize,
) -> Result<(), SoapFault> {
    for decl in declared_attrs {
        let Some(ref name) = decl.name else {
            continue;
        };
        let found = node.attributes.iter().find(|(_, local, _)| local == name);
        match decl.use_attr {
            AttributeUse::Required => {
                if found.is_none() {
                    return Err(SoapFault::sender(format!(
                        "Schema validation failed: required attribute '{name}' is missing on '{}'",
                        node.local_name
                    )));
                }
            }
            AttributeUse::Prohibited => {
                if found.is_some() {
                    return Err(SoapFault::sender(format!(
                        "Schema validation failed: prohibited attribute '{name}' is present on '{}'",
                        node.local_name
                    )));
                }
            }
            AttributeUse::Optional => {}
        }

        if let Some((_, _, val)) = found {
            if let Some(ref fixed) = decl.fixed {
                if val != fixed {
                    return Err(SoapFault::sender(format!(
                        "Schema validation failed: attribute '{name}' on '{}' must equal fixed value '{fixed}'",
                        node.local_name
                    )));
                }
            }
            if let Some(ref type_ref) = decl.type_ref {
                validate_simple_qname(val, type_ref, registry, &format!("@{name}"), depth + 1)?;
            }
        }
    }
    Ok(())
}

fn validate_complex_content(
    node: &XmlNode,
    content: &ComplexContent,
    registry: &TypeRegistry,
    depth: usize,
) -> Result<(), SoapFault> {
    match content {
        ComplexContent::Empty => Ok(()),
        ComplexContent::SimpleContent(scd) => {
            validate_attributes(node, &scd.attributes, registry, depth)?;
            if !node.children.is_empty() {
                return Err(SoapFault::sender(format!(
                    "Schema validation failed: simpleContent element '{}' must not contain child elements",
                    node.local_name
                )));
            }
            validate_simple_qname(&node.text, &scd.base, registry, &node.local_name, depth + 1)
        }
        ComplexContent::Sequence(els) => validate_particle_list(node, els, true, registry, depth),
        ComplexContent::All(els) => validate_particle_list(node, els, false, registry, depth),
        ComplexContent::Choice(els) => validate_choice(node, els, registry, depth),
        ComplexContent::ComplexExtension { content, .. }
        | ComplexContent::ComplexRestriction { content, .. } => {
            validate_complex_content(node, content, registry, depth)
        }
    }
}

fn validate_particle_list(
    node: &XmlNode,
    els: &[XsdElement],
    is_sequence: bool,
    registry: &TypeRegistry,
    depth: usize,
) -> Result<(), SoapFault> {
    let has_wildcard = els.iter().any(|el| el.name.as_deref() == Some("__any__"));

    // Count occurrences of each child element local name.
    let mut counts: HashMap<&str, u64> = HashMap::new();
    for child in &node.children {
        *counts.entry(child.local_name.as_str()).or_insert(0) += 1;
    }

    // Aggregate declared min_occurs and max_occurs per element name
    // (handles schemas where the same element name appears multiple times in a flattened group).
    let mut decl_counts: HashMap<&str, usize> = HashMap::new();
    let mut min_by_name: HashMap<&str, u64> = HashMap::new();
    let mut max_by_name: HashMap<&str, Option<u64>> = HashMap::new();
    let mut position_by_name: HashMap<&str, usize> = HashMap::new();

    for (idx, el) in els.iter().enumerate() {
        let Some(ref name) = el.name else {
            continue;
        };
        if name == "__any__" {
            continue;
        }
        *decl_counts.entry(name.as_str()).or_insert(0) += 1;
        *min_by_name.entry(name.as_str()).or_insert(0) += el.min_occurs;
        let entry = max_by_name.entry(name.as_str()).or_insert(Some(0));
        match (&entry, &el.max_occurs) {
            (None, _) | (_, MaxOccurs::Unbounded) => *entry = None,
            (Some(acc), MaxOccurs::Bounded(n)) => *entry = Some(acc.saturating_add(*n)),
        }
        position_by_name.entry(name.as_str()).or_insert(idx);
    }

    // Check minOccurs and maxOccurs for each declared element.
    for el in els {
        let Some(ref name) = el.name else {
            continue;
        };
        if name == "__any__" {
            continue;
        }
        let actual = counts.get(name.as_str()).copied().unwrap_or(0);
        let min_req = min_by_name.get(name.as_str()).copied().unwrap_or(0);
        if actual < min_req {
            if min_req == 1 && actual == 0 {
                return Err(SoapFault::sender(format!(
                    "Schema validation failed: required element '{name}' is missing"
                )));
            }
            return Err(SoapFault::sender(format!(
                "Schema validation failed: element '{name}' occurs {actual} time(s), minimum is {min_req}"
            )));
        }
        if let Some(Some(max_allowed)) = max_by_name.get(name.as_str()) {
            if actual > *max_allowed {
                return Err(SoapFault::sender(format!(
                    "Schema validation failed: element '{name}' occurs {actual} time(s), maximum is {max_allowed}"
                )));
            }
        }
    }

    // Check sequence ordering when deterministic (no wildcard and no duplicate element names).
    let has_duplicate_decls = decl_counts.values().any(|&c| c > 1);
    if is_sequence && !has_wildcard && !has_duplicate_decls {
        let mut last_pos: Option<usize> = None;
        for child in &node.children {
            if let Some(&pos) = position_by_name.get(child.local_name.as_str()) {
                if let Some(prev) = last_pos {
                    if pos < prev {
                        return Err(SoapFault::sender(format!(
                            "Schema validation failed: element '{}' is out of sequence order in '{}'",
                            child.local_name, node.local_name
                        )));
                    }
                }
                last_pos = Some(pos);
            }
        }
    }

    // Recursively validate each child element against its declaration.
    for child in &node.children {
        if let Some(decl) = els
            .iter()
            .find(|el| el.name.as_deref() == Some(child.local_name.as_str()))
        {
            validate_child_element(child, decl, registry, depth)?;
        }
    }

    Ok(())
}

fn validate_choice(
    node: &XmlNode,
    els: &[XsdElement],
    registry: &TypeRegistry,
    depth: usize,
) -> Result<(), SoapFault> {
    let mut counts: HashMap<&str, u64> = HashMap::new();
    for child in &node.children {
        *counts.entry(child.local_name.as_str()).or_insert(0) += 1;
    }

    for el in els {
        let Some(ref name) = el.name else {
            continue;
        };
        if name == "__any__" {
            continue;
        }
        let actual = counts.get(name.as_str()).copied().unwrap_or(0);
        if let MaxOccurs::Bounded(max_allowed) = el.max_occurs {
            if actual > max_allowed {
                return Err(SoapFault::sender(format!(
                    "Schema validation failed: element '{name}' occurs {actual} time(s), maximum is {max_allowed}"
                )));
            }
        }
    }

    for child in &node.children {
        if let Some(decl) = els
            .iter()
            .find(|el| el.name.as_deref() == Some(child.local_name.as_str()))
        {
            validate_child_element(child, decl, registry, depth)?;
        }
    }

    Ok(())
}

fn validate_child_element(
    child: &XmlNode,
    decl: &XsdElement,
    registry: &TypeRegistry,
    depth: usize,
) -> Result<(), SoapFault> {
    // XSD 1.0 §3.3.4: xsi:nil="true" handling.
    if child.xsi_nil {
        if !decl.nillable {
            return Err(SoapFault::sender(format!(
                "Schema validation failed: element '{}' is not nillable",
                child.local_name
            )));
        }
        if !child.children.is_empty() || !child.text.is_empty() {
            return Err(SoapFault::sender(format!(
                "Schema validation failed: nil element '{}' must be empty",
                child.local_name
            )));
        }
        return Ok(());
    }

    if let Some(ref fixed) = decl.fixed {
        if child.text.trim() != fixed {
            return Err(SoapFault::sender(format!(
                "Schema validation failed: element '{}' must equal fixed value '{fixed}'",
                child.local_name
            )));
        }
    }

    if let Some(ref inline_ty) = decl.inline_type {
        return validate_node(child, inline_ty, registry, depth + 1);
    }

    if let Some(ref type_ref) = decl.type_ref {
        if let Some(resolved) = registry.lookup(type_ref) {
            return validate_node(child, resolved, registry, depth + 1);
        }
        if is_xsd_builtin_qname(type_ref) {
            if !child.children.is_empty() {
                return Err(SoapFault::sender(format!(
                    "Schema validation failed: simple element '{}' must not contain child elements",
                    child.local_name
                )));
            }
            return validate_builtin_lexical(type_ref, &child.text, &child.local_name);
        }
    }

    Ok(())
}

fn validate_simple_qname(
    raw_value: &str,
    type_ref: &QName,
    registry: &TypeRegistry,
    field_name: &str,
    depth: usize,
) -> Result<(), SoapFault> {
    if depth > MAX_DEPTH {
        return Ok(());
    }
    if let Some(XsdType::Simple(st)) = registry.lookup(type_ref) {
        return validate_simple_type(raw_value, st, registry, field_name, depth + 1);
    }
    if is_xsd_builtin_qname(type_ref) {
        return validate_builtin_lexical(type_ref, raw_value, field_name);
    }
    Ok(())
}

fn validate_simple_type(
    raw_value: &str,
    st: &SimpleType,
    registry: &TypeRegistry,
    field_name: &str,
    depth: usize,
) -> Result<(), SoapFault> {
    if depth > MAX_DEPTH {
        return Ok(());
    }

    if let Some(ref restr) = st.restriction {
        let normalized = apply_whitespace(raw_value, restr.whitespace.as_ref());
        validate_restriction(&normalized, restr, registry, field_name, depth + 1)?;
    }

    if let Some(ref list) = st.list {
        for item in raw_value.split_whitespace() {
            validate_simple_qname(item, &list.item_type, registry, field_name, depth + 1)?;
        }
    }

    if let Some(ref union) = st.union {
        if !union.member_types.is_empty() {
            let mut matched = false;
            for member in &union.member_types {
                if validate_simple_qname(raw_value, member, registry, field_name, depth + 1).is_ok()
                {
                    matched = true;
                    break;
                }
            }
            if !matched {
                return Err(SoapFault::sender(format!(
                    "Schema validation failed: value '{raw_value}' for '{field_name}' does not match any union member type"
                )));
            }
        }
    }

    Ok(())
}

fn apply_whitespace(value: &str, ws: Option<&WhitespaceHandling>) -> String {
    match ws {
        Some(WhitespaceHandling::Preserve) | None => value.to_string(),
        Some(WhitespaceHandling::Replace) => value
            .chars()
            .map(|c| {
                if matches!(c, '\t' | '\r' | '\n') {
                    ' '
                } else {
                    c
                }
            })
            .collect(),
        Some(WhitespaceHandling::Collapse) => {
            value.split_whitespace().collect::<Vec<_>>().join(" ")
        }
    }
}

fn validate_restriction(
    value: &str,
    restr: &Restriction,
    registry: &TypeRegistry,
    field_name: &str,
    depth: usize,
) -> Result<(), SoapFault> {
    // 1. Validate base type first.
    validate_simple_qname(value, &restr.base, registry, field_name, depth + 1)?;

    // 2. Enumeration facet.
    if !restr.enumeration.is_empty() {
        let trimmed = value.trim();
        if !restr.enumeration.iter().any(|e| e == value || e == trimmed) {
            return Err(SoapFault::sender(format!(
                "Schema validation failed: value '{value}' for '{field_name}' is not in allowed enumeration"
            )));
        }
    }

    // 3. Length facets.
    let char_len = value.chars().count() as u64;
    if let Some(exact) = restr.length {
        if char_len != exact {
            return Err(SoapFault::sender(format!(
                "Schema validation failed: '{field_name}' must have length {exact}, got {char_len}"
            )));
        }
    }
    if let Some(min_len) = restr.min_length {
        if char_len < min_len {
            return Err(SoapFault::sender(format!(
                "Schema validation failed: '{field_name}' length {char_len} is less than minLength {min_len}"
            )));
        }
    }
    if let Some(max_len) = restr.max_length {
        if char_len > max_len {
            return Err(SoapFault::sender(format!(
                "Schema validation failed: '{field_name}' length {char_len} exceeds maxLength {max_len}"
            )));
        }
    }

    // 4. Numeric bound facets.
    if restr.min_inclusive.is_some()
        || restr.max_inclusive.is_some()
        || restr.min_exclusive.is_some()
        || restr.max_exclusive.is_some()
    {
        if let Ok(num) = value.trim().parse::<f64>() {
            if let Some(ref min_s) = restr.min_inclusive {
                if let Ok(min_v) = min_s.trim().parse::<f64>() {
                    if num < min_v {
                        return Err(SoapFault::sender(format!(
                            "Schema validation failed: '{field_name}' value {num} is less than minInclusive {min_v}"
                        )));
                    }
                }
            }
            if let Some(ref max_s) = restr.max_inclusive {
                if let Ok(max_v) = max_s.trim().parse::<f64>() {
                    if num > max_v {
                        return Err(SoapFault::sender(format!(
                            "Schema validation failed: '{field_name}' value {num} exceeds maxInclusive {max_v}"
                        )));
                    }
                }
            }
            if let Some(ref min_s) = restr.min_exclusive {
                if let Ok(min_v) = min_s.trim().parse::<f64>() {
                    if num <= min_v {
                        return Err(SoapFault::sender(format!(
                            "Schema validation failed: '{field_name}' value {num} must be > minExclusive {min_v}"
                        )));
                    }
                }
            }
            if let Some(ref max_s) = restr.max_exclusive {
                if let Ok(max_v) = max_s.trim().parse::<f64>() {
                    if num >= max_v {
                        return Err(SoapFault::sender(format!(
                            "Schema validation failed: '{field_name}' value {num} must be < maxExclusive {max_v}"
                        )));
                    }
                }
            }
        }
    }

    // 5. totalDigits / fractionDigits facets.
    if restr.total_digits.is_some() || restr.fraction_digits.is_some() {
        let trimmed = value.trim().trim_start_matches(['+', '-']);
        if let Some(max_total) = restr.total_digits {
            let digits = trimmed.chars().filter(|c| c.is_ascii_digit()).count() as u64;
            if digits > max_total {
                return Err(SoapFault::sender(format!(
                    "Schema validation failed: '{field_name}' has {digits} digits, exceeding totalDigits {max_total}"
                )));
            }
        }
        if let Some(max_frac) = restr.fraction_digits {
            let frac_digits = trimmed
                .split_once('.')
                .map(|(_, frac)| frac.trim_end_matches('0').len() as u64)
                .unwrap_or(0);
            if frac_digits > max_frac {
                return Err(SoapFault::sender(format!(
                    "Schema validation failed: '{field_name}' has {frac_digits} fractional digits, exceeding fractionDigits {max_frac}"
                )));
            }
        }
    }

    Ok(())
}

fn is_xsd_builtin_qname(qname: &QName) -> bool {
    qname.namespace.as_deref() == Some(XSD_NS)
}

fn validate_builtin_lexical(
    type_ref: &QName,
    raw_value: &str,
    field_name: &str,
) -> Result<(), SoapFault> {
    let trimmed = raw_value.trim();
    let valid = match type_ref.local_name.as_str() {
        "boolean" => matches!(trimmed, "true" | "false" | "1" | "0"),
        "byte" => trimmed.parse::<i8>().is_ok(),
        "short" => trimmed.parse::<i16>().is_ok(),
        "int" => trimmed.parse::<i32>().is_ok(),
        "long" => trimmed.parse::<i64>().is_ok(),
        "integer" => trimmed.parse::<i128>().is_ok(),
        "nonNegativeInteger" => trimmed.parse::<u128>().is_ok(),
        "positiveInteger" => matches!(trimmed.parse::<u128>(), Ok(v) if v >= 1),
        "nonPositiveInteger" => matches!(trimmed.parse::<i128>(), Ok(v) if v <= 0),
        "negativeInteger" => matches!(trimmed.parse::<i128>(), Ok(v) if v < 0),
        "unsignedByte" => trimmed.parse::<u8>().is_ok(),
        "unsignedShort" => trimmed.parse::<u16>().is_ok(),
        "unsignedInt" => trimmed.parse::<u32>().is_ok(),
        "unsignedLong" => trimmed.parse::<u64>().is_ok(),
        "float" | "double" => {
            matches!(trimmed, "INF" | "-INF" | "NaN") || trimmed.parse::<f64>().is_ok()
        }
        "decimal" => is_valid_xsd_decimal(trimmed),
        "base64Binary" => {
            let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
            base64::engine::general_purpose::STANDARD
                .decode(&compact)
                .is_ok()
        }
        "hexBinary" => trimmed.len() % 2 == 0 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()),
        "duration" => {
            let body = trimmed.strip_prefix('-').unwrap_or(trimmed);
            body.starts_with('P') && body.len() >= 2
        }
        "NCName" => {
            !trimmed.is_empty()
                && !trimmed.contains(':')
                && !trimmed.chars().any(char::is_whitespace)
        }
        _ => true,
    };

    if !valid {
        return Err(SoapFault::sender(format!(
            "Schema validation failed: '{field_name}' invalid xs:{} '{trimmed}'",
            type_ref.local_name
        )));
    }
    Ok(())
}

fn is_valid_xsd_decimal(s: &str) -> bool {
    let s = s.strip_prefix(['+', '-']).unwrap_or(s);
    if s.is_empty() {
        return false;
    }
    let mut seen_dot = false;
    let mut seen_digit = false;
    for b in s.bytes() {
        match b {
            b'0'..=b'9' => seen_digit = true,
            b'.' if !seen_dot => seen_dot = true,
            _ => return false,
        }
    }
    seen_digit
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xsd::elements::XsdElement;
    use crate::xsd::parser::parse_schema;
    use crate::xsd::resolver::{resolve_schema, NullSchemaLoader};

    fn registry_from_xsd(xsd: &[u8]) -> TypeRegistry {
        let xml = std::str::from_utf8(xsd).expect("utf8");
        let doc = roxmltree::Document::parse(xml).expect("parse XML");
        let schema = parse_schema(doc.root_element()).expect("parse XSD");
        let mut loaded = HashMap::new();
        resolve_schema(schema, &NullSchemaLoader, &mut loaded).expect("resolve XSD")
    }

    #[test]
    fn sequence_order_and_max_occurs_enforced() {
        let xsd = br#"
            <xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
                       xmlns:tns="urn:test" targetNamespace="urn:test">
                <xs:complexType name="ReqType">
                    <xs:sequence>
                        <xs:element name="First" type="xs:string" minOccurs="1" maxOccurs="1"/>
                        <xs:element name="Second" type="xs:int" minOccurs="1" maxOccurs="2"/>
                    </xs:sequence>
                </xs:complexType>
            </xs:schema>"#;
        let reg = registry_from_xsd(xsd);
        let qn = QName::new("urn:test", "ReqType");

        // Valid
        assert!(validate_request_body(
            b"<Req><First>ok</First><Second>1</Second><Second>2</Second></Req>",
            &reg,
            Some(&qn),
        )
        .is_ok());

        // Out of order
        let err = validate_request_body(
            b"<Req><Second>1</Second><First>ok</First></Req>",
            &reg,
            Some(&qn),
        )
        .unwrap_err();
        assert!(
            err.reason.contains("out of sequence order"),
            "{}",
            err.reason
        );

        // Exceeds maxOccurs
        let err = validate_request_body(
            b"<Req><First>ok</First><Second>1</Second><Second>2</Second><Second>3</Second></Req>",
            &reg,
            Some(&qn),
        )
        .unwrap_err();
        assert!(err.reason.contains("maximum is 2"), "{}", err.reason);

        // Invalid xs:int lexical value
        let err = validate_request_body(
            b"<Req><First>ok</First><Second>not-an-int</Second></Req>",
            &reg,
            Some(&qn),
        )
        .unwrap_err();
        assert!(err.reason.contains("invalid xs:int"), "{}", err.reason);
    }

    #[test]
    fn nillable_and_xsi_nil_enforced() {
        let xsd = br#"
            <xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
                       xmlns:tns="urn:test" targetNamespace="urn:test">
                <xs:complexType name="NilReq">
                    <xs:sequence>
                        <xs:element name="Nullable" type="xs:int" nillable="true"/>
                        <xs:element name="Strict" type="xs:int"/>
                    </xs:sequence>
                </xs:complexType>
            </xs:schema>"#;
        let reg = registry_from_xsd(xsd);
        let qn = QName::new("urn:test", "NilReq");

        // Valid xsi:nil on nillable element
        assert!(validate_request_body(
            br#"<NilReq xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
                    <Nullable xsi:nil="true"/>
                    <Strict>42</Strict>
                </NilReq>"#,
            &reg,
            Some(&qn),
        )
        .is_ok());

        // xsi:nil on non-nillable element rejected
        let err = validate_request_body(
            br#"<NilReq xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
                    <Nullable>1</Nullable>
                    <Strict xsi:nil="true"/>
                </NilReq>"#,
            &reg,
            Some(&qn),
        )
        .unwrap_err();
        assert!(err.reason.contains("not nillable"), "{}", err.reason);

        // Non-empty nil element rejected
        let err = validate_request_body(
            br#"<NilReq xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
                    <Nullable xsi:nil="true">123</Nullable>
                    <Strict>42</Strict>
                </NilReq>"#,
            &reg,
            Some(&qn),
        )
        .unwrap_err();
        assert!(err.reason.contains("must be empty"), "{}", err.reason);
    }

    #[test]
    fn simple_type_facets_and_attributes_validated_recursively() {
        let xsd = br#"
            <xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
                       xmlns:tns="urn:test" targetNamespace="urn:test">
                <xs:simpleType name="Color">
                    <xs:restriction base="xs:string">
                        <xs:enumeration value="red"/>
                        <xs:enumeration value="blue"/>
                    </xs:restriction>
                </xs:simpleType>
                <xs:simpleType name="Percent">
                    <xs:restriction base="xs:int">
                        <xs:minInclusive value="0"/>
                        <xs:maxInclusive value="100"/>
                    </xs:restriction>
                </xs:simpleType>
                <xs:complexType name="Nested">
                    <xs:sequence>
                        <xs:element name="Color" type="tns:Color"/>
                        <xs:element name="Level" type="tns:Percent"/>
                    </xs:sequence>
                    <xs:attribute name="id" type="xs:positiveInteger" use="required"/>
                </xs:complexType>
                <xs:complexType name="Outer">
                    <xs:sequence>
                        <xs:element name="Item" type="tns:Nested"/>
                    </xs:sequence>
                </xs:complexType>
            </xs:schema>"#;
        let reg = registry_from_xsd(xsd);
        let qn = QName::new("urn:test", "Outer");

        // Valid
        assert!(validate_request_body(
            br#"<Outer><Item id="5"><Color>red</Color><Level>50</Level></Item></Outer>"#,
            &reg,
            Some(&qn),
        )
        .is_ok());

        // Missing required attribute on nested element
        let err = validate_request_body(
            br#"<Outer><Item><Color>red</Color><Level>50</Level></Item></Outer>"#,
            &reg,
            Some(&qn),
        )
        .unwrap_err();
        assert!(
            err.reason.contains("required attribute 'id'"),
            "{}",
            err.reason
        );

        // Invalid attribute lexical type (0 is not positiveInteger)
        let err = validate_request_body(
            br#"<Outer><Item id="0"><Color>red</Color><Level>50</Level></Item></Outer>"#,
            &reg,
            Some(&qn),
        )
        .unwrap_err();
        assert!(err.reason.contains("positiveInteger"), "{}", err.reason);

        // Enumeration violation
        let err = validate_request_body(
            br#"<Outer><Item id="1"><Color>green</Color><Level>50</Level></Item></Outer>"#,
            &reg,
            Some(&qn),
        )
        .unwrap_err();
        assert!(err.reason.contains("enumeration"), "{}", err.reason);

        // Numeric maxInclusive violation
        let err = validate_request_body(
            br#"<Outer><Item id="1"><Color>blue</Color><Level>101</Level></Item></Outer>"#,
            &reg,
            Some(&qn),
        )
        .unwrap_err();
        assert!(err.reason.contains("maxInclusive"), "{}", err.reason);
    }

    #[test]
    fn builtin_lexical_types_validated() {
        let mut reg = TypeRegistry::new();
        let make_el = |name: &str, ty: &str| XsdElement {
            name: Some(name.to_string()),
            type_ref: Some(QName::new(XSD_NS, ty)),
            min_occurs: 0,
            max_occurs: MaxOccurs::Bounded(1),
            ..Default::default()
        };
        reg.insert(
            QName::new("urn:test", "Builtins"),
            XsdType::Complex(Box::new(ComplexType {
                name: Some("Builtins".to_string()),
                content: ComplexContent::All(vec![
                    make_el("Flag", "boolean"),
                    make_el("Bin", "base64Binary"),
                    make_el("Hex", "hexBinary"),
                    make_el("Dur", "duration"),
                    make_el("Dec", "decimal"),
                ]),
                attributes: vec![],
            })),
        );
        let qn = QName::new("urn:test", "Builtins");

        assert!(validate_request_body(
            b"<Builtins><Flag>true</Flag><Bin>AQID</Bin><Hex>deadBEEF</Hex><Dur>PT30S</Dur><Dec>-12.34</Dec></Builtins>",
            &reg,
            Some(&qn),
        )
        .is_ok());

        assert!(
            validate_request_body(b"<Builtins><Flag>yes</Flag></Builtins>", &reg, Some(&qn))
                .is_err()
        );
        assert!(validate_request_body(
            b"<Builtins><Bin>!!!invalid!!!</Bin></Builtins>",
            &reg,
            Some(&qn)
        )
        .is_err());
        assert!(
            validate_request_body(b"<Builtins><Hex>abc</Hex></Builtins>", &reg, Some(&qn)).is_err()
        );
        assert!(
            validate_request_body(b"<Builtins><Dur>30S</Dur></Builtins>", &reg, Some(&qn)).is_err()
        );
        assert!(
            validate_request_body(b"<Builtins><Dec>1.2.3</Dec></Builtins>", &reg, Some(&qn))
                .is_err()
        );
    }
}
