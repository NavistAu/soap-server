//! XML character escaping helpers.
//!
//! `escape_text` and `escape_attr` are intentionally separate even though
//! both currently delegate to `quick_xml::escape::escape` (which handles all
//! five XML special characters).  Keeping them distinct lets callers
//! communicate intent, and leaves room to differentiate behaviour in the
//! future (e.g. skipping `"` / `'` in text-only contexts for smaller output).
//!
//! # Decision: `detail` escaping
//! `SoapFault::detail` is always treated as **plain text** in this codebase.
//! All call sites in soap-server construct detail from internal error messages
//! or static strings; none embed pre-formed XML markup.  Therefore `detail`
//! content is escaped with `escape_text` just like `reason`.  If a future
//! caller needs to embed literal XML in a fault detail element it must
//! construct a `SoapFault` whose `detail` field already contains the correct
//! escaped representation, or it must supply the literal XML via a wrapper
//! element and bypass this helper.

/// Returns `true` if `c` is a valid XML 1.0 `Char` (W3C XML 1.0 §2.2 production `[2]`).
///
/// Valid XML 1.0 characters are:
/// `#x9 | #xA | #xD | [#x20-#xD7FF] | [#xE000-#xFFFD] | [#x10000-#x10FFFF]`.
#[inline]
fn is_valid_xml10_char(c: char) -> bool {
    matches!(
        c as u32,
        0x09 | 0x0A | 0x0D | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF
    )
}

/// Strip characters illegal in XML 1.0 before escaping special markup characters.
fn sanitize_and_escape(s: &str) -> String {
    if s.chars().all(is_valid_xml10_char) {
        quick_xml::escape::escape(s).into_owned()
    } else {
        let cleaned: String = s.chars().filter(|&c| is_valid_xml10_char(c)).collect();
        quick_xml::escape::escape(&cleaned).into_owned()
    }
}

/// Escape a string for use in XML text content (`&`, `<`, `>`, `"`, `'`) and strip
/// characters illegal in XML 1.0 (e.g. NUL and C0 control chars other than TAB/LF/CR).
pub fn escape_text(s: &str) -> String {
    sanitize_and_escape(s)
}

/// Escape a string for use in an XML attribute value (`&`, `<`, `>`, `"`, `'`) and strip
/// characters illegal in XML 1.0.
pub fn escape_attr(s: &str) -> String {
    sanitize_and_escape(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_text_all_special_chars() {
        let input = r#"& < > " '"#;
        let out = escape_text(input);
        assert_eq!(out, "&amp; &lt; &gt; &quot; &apos;");
    }

    #[test]
    fn escape_attr_all_special_chars() {
        let input = r#"& < > " '"#;
        let out = escape_attr(input);
        assert_eq!(out, "&amp; &lt; &gt; &quot; &apos;");
    }

    #[test]
    fn escape_text_plain_string_unchanged() {
        let s = "hello world";
        assert_eq!(escape_text(s), s);
    }

    #[test]
    fn escape_attr_plain_string_unchanged() {
        let s = "hello world";
        assert_eq!(escape_attr(s), s);
    }

    #[test]
    fn escape_text_ampersand_only() {
        assert_eq!(escape_text("Acme & Sons"), "Acme &amp; Sons");
    }

    #[test]
    fn escape_text_angle_brackets() {
        assert_eq!(escape_text("<tag>"), "&lt;tag&gt;");
    }

    #[test]
    fn escape_attr_double_quote() {
        assert_eq!(escape_attr(r#"say "hi""#), "say &quot;hi&quot;");
    }

    #[test]
    fn escape_attr_single_quote() {
        assert_eq!(escape_attr("it's"), "it&apos;s");
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_escape_text_and_attr_xml10_safety() {
        let c: char = kani::any();
        let mut buf = [0u8; 4];
        let s = c.encode_utf8(&mut buf);

        let esc_t = escape_text(s);
        for out in esc_t.chars() {
            assert!(is_valid_xml10_char(out));
            assert!(out != '<' && out != '>');
        }

        let esc_a = escape_attr(s);
        for out in esc_a.chars() {
            assert!(is_valid_xml10_char(out));
            assert!(out != '<' && out != '>' && out != '"');
        }
    }
}
