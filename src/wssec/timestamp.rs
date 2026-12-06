// WS-Security timestamp validation (wsu:Created and wsu:Timestamp)
use crate::fault::SoapFault;
use chrono::{DateTime, Duration, Utc};
use quick_xml::events::Event;
use quick_xml::NsReader;

const WSU_NS: &[u8] =
    b"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd";

/// Parse an `xsd:dateTime` string (wsu:Created / wsu:Expires format) per XML Schema Part 2 §3.2.7.
///
/// Enforces uppercase `'T'` separator (and uppercase `'Z'` when UTC) rather than RFC 3339's
/// lenient space / lowercase variants, and supports `T24:00:00` midnight normalization.
pub fn parse_created(s: &str) -> Result<DateTime<Utc>, SoapFault> {
    let trimmed = s.trim();
    // xsd:dateTime requires uppercase 'T' separator and forbids lowercase 't'/'z' or space.
    if !trimmed.contains('T')
        || trimmed.contains(' ')
        || trimmed.contains('t')
        || trimmed.contains('z')
    {
        return Err(SoapFault::wsse(
            "InvalidSecurityToken",
            "Invalid WS-Security timestamp format",
        ));
    }

    // Handle xsd:dateTime T24:00:00[.0...]Z/offset by normalizing to 00:00:00 + 1 day.
    if let Some((date_part, time_part)) = trimmed.split_once('T') {
        if let Some(rest) = time_part.strip_prefix("24:00:00") {
            let normalized = format!("{date_part}T00:00:00{rest}");
            return DateTime::parse_from_rfc3339(&normalized)
                .map(|dt| dt.with_timezone(&Utc) + Duration::days(1))
                .map_err(|_| {
                    SoapFault::wsse(
                        "InvalidSecurityToken",
                        "Invalid WS-Security timestamp format",
                    )
                });
        }
    }

    DateTime::parse_from_rfc3339(trimmed)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|_| {
            SoapFault::wsse(
                "InvalidSecurityToken",
                "Invalid WS-Security timestamp format",
            )
        })
}

/// Check that `created` is within `tolerance_secs` of `now`.
/// Per WS-Security spec, default tolerance is 300 seconds.
pub fn check_freshness(
    now: DateTime<Utc>,
    created: DateTime<Utc>,
    tolerance_secs: i64,
) -> Result<(), SoapFault> {
    let diff = now.signed_duration_since(created);
    if diff > Duration::seconds(tolerance_secs) {
        return Err(SoapFault::wsse(
            "MessageExpired",
            "WS-Security timestamp expired",
        ));
    }
    if diff < Duration::seconds(-tolerance_secs) {
        return Err(SoapFault::wsse(
            "InvalidSecurityToken",
            "WS-Security timestamp is in the future",
        ));
    }
    Ok(())
}

/// A parsed `<wsu:Timestamp>` element from a `<wsse:Security>` header (OASIS WS-Security Core §10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsuTimestamp {
    pub created: Option<DateTime<Utc>>,
    pub expires: Option<DateTime<Utc>>,
}

/// Parse and validate any `<wsu:Timestamp>` element inside a `<wsse:Security>` header.
///
/// Per OASIS WS-Security Core §10:
/// - At most one `<wsu:Timestamp>` may appear per `<wsse:Security>` header (`wsse:InvalidSecurity`).
/// - If `<wsu:Expires>` is present and `now > expires`, returns `wsse:MessageExpired`.
/// - If `<wsu:Created>` is present, validates freshness within `tolerance_secs`.
/// - If both `<wsu:Created>` and `<wsu:Expires>` are present, requires `created <= expires`.
///
/// Returns `Ok(Some(ts))` if a `<wsu:Timestamp>` was present and valid, `Ok(None)` if absent.
pub fn validate_security_timestamp(
    security_bytes: &[u8],
    now: DateTime<Utc>,
    tolerance_secs: i64,
) -> Result<Option<WsuTimestamp>, SoapFault> {
    let mut reader = NsReader::from_reader(security_bytes);
    let mut timestamp_count = 0usize;
    let mut in_timestamp = false;
    let mut depth_in_timestamp = 0usize;
    let mut active_field: Option<&'static str> = None;
    let mut active_buf = String::new();

    let mut created_str: Option<String> = None;
    let mut expires_str: Option<String> = None;

    loop {
        match reader.read_resolved_event().map_err(|e| {
            SoapFault::wsse("InvalidSecurity", format!("WS-Security XML error: {e}"))
        })? {
            (_, Event::Eof) => break,
            (resolved_ns, Event::Start(e)) => {
                let is_wsu = matches!(
                    resolved_ns,
                    quick_xml::name::ResolveResult::Bound(ns) if ns.0 == WSU_NS
                );
                let local = e.local_name();
                if !in_timestamp && is_wsu && local.as_ref() == b"Timestamp" {
                    timestamp_count += 1;
                    if timestamp_count > 1 {
                        return Err(SoapFault::wsse(
                            "InvalidSecurity",
                            "Multiple wsu:Timestamp elements in wsse:Security header",
                        ));
                    }
                    in_timestamp = true;
                    depth_in_timestamp = 1;
                } else if in_timestamp {
                    depth_in_timestamp += 1;
                    if depth_in_timestamp == 2 && is_wsu {
                        if local.as_ref() == b"Created" {
                            active_field = Some("Created");
                            active_buf.clear();
                        } else if local.as_ref() == b"Expires" {
                            active_field = Some("Expires");
                            active_buf.clear();
                        }
                    }
                }
            }
            (resolved_ns, Event::Empty(e)) => {
                let is_wsu = matches!(
                    resolved_ns,
                    quick_xml::name::ResolveResult::Bound(ns) if ns.0 == WSU_NS
                );
                if !in_timestamp && is_wsu && e.local_name().as_ref() == b"Timestamp" {
                    timestamp_count += 1;
                    if timestamp_count > 1 {
                        return Err(SoapFault::wsse(
                            "InvalidSecurity",
                            "Multiple wsu:Timestamp elements in wsse:Security header",
                        ));
                    }
                }
            }
            (_, Event::Text(t)) if active_field.is_some() => {
                let text = std::str::from_utf8(t.as_ref()).map_err(|_| {
                    SoapFault::wsse("InvalidSecurity", "Invalid UTF-8 in wsu:Timestamp")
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
                    let resolved =
                        quick_xml::escape::resolve_xml_entity(name).ok_or_else(|| {
                            SoapFault::wsse(
                                "InvalidSecurity",
                                format!("Unknown XML entity reference: &{name};"),
                            )
                        })?;
                    active_buf.push_str(resolved);
                }
            }
            (_, Event::CData(c)) if active_field.is_some() => {
                if let Ok(s) = std::str::from_utf8(c.as_ref()) {
                    active_buf.push_str(s);
                }
            }
            (_, Event::End(_)) if in_timestamp => {
                if depth_in_timestamp == 2 {
                    if let Some(field) = active_field.take() {
                        let val = active_buf.trim().to_string();
                        if field == "Created" {
                            created_str = Some(val);
                        } else if field == "Expires" {
                            expires_str = Some(val);
                        }
                    }
                }
                depth_in_timestamp -= 1;
                if depth_in_timestamp == 0 {
                    in_timestamp = false;
                }
            }
            _ => {}
        }
    }

    if timestamp_count == 0 {
        return Ok(None);
    }

    let created = match created_str {
        Some(s) => Some(parse_created(&s)?),
        None => None,
    };
    let expires = match expires_str {
        Some(s) => Some(parse_created(&s)?),
        None => None,
    };

    if let (Some(c), Some(e)) = (created, expires) {
        if c > e {
            return Err(SoapFault::wsse(
                "InvalidSecurity",
                "wsu:Timestamp Created is after Expires",
            ));
        }
    }

    if let Some(exp) = expires {
        if now > exp {
            return Err(SoapFault::wsse(
                "MessageExpired",
                "WS-Security wsu:Timestamp has expired",
            ));
        }
    }

    if let Some(c) = created {
        check_freshness(now, c, tolerance_secs)?;
    }

    Ok(Some(WsuTimestamp { created, expires }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 4, 3, 12, 0, 0).unwrap()
    }

    #[test]
    fn freshness_accepts_recent_timestamp() {
        let created = now() - Duration::seconds(10);
        assert!(check_freshness(now(), created, 300).is_ok());
    }

    #[test]
    fn freshness_rejects_expired_timestamp() {
        let created = now() - Duration::seconds(400);
        let result = check_freshness(now(), created, 300);
        assert!(result.is_err());
        let fault = result.unwrap_err();
        assert!(fault.reason.contains("expired"), "got: {}", fault.reason);
    }

    #[test]
    fn freshness_rejects_future_timestamp() {
        let created = now() + Duration::seconds(400);
        let result = check_freshness(now(), created, 300);
        assert!(result.is_err());
        let fault = result.unwrap_err();
        assert!(fault.reason.contains("future"), "got: {}", fault.reason);
    }

    #[test]
    fn parse_created_valid_rfc3339() {
        let result = parse_created("2026-04-03T12:00:00Z");
        assert!(result.is_ok());
    }

    #[test]
    fn parse_created_invalid_string_returns_err() {
        let result = parse_created("not-a-date");
        assert!(result.is_err());
        let fault = result.unwrap_err();
        assert!(fault.reason.contains("Invalid"), "got: {}", fault.reason);
    }

    #[test]
    fn freshness_accepts_at_tolerance_boundary() {
        // Exactly at the tolerance boundary (equal) should be accepted
        let created = now() - Duration::seconds(300);
        assert!(check_freshness(now(), created, 300).is_ok());
    }

    #[test]
    fn freshness_rejects_one_second_past_tolerance() {
        let created = now() - Duration::seconds(301);
        assert!(check_freshness(now(), created, 300).is_err());
    }
}
