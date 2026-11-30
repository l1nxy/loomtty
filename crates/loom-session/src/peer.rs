//! Shared rules for `loomtty peer` mailbox traffic: addresses, message
//! ids and subjects. Both the CLI and the server validate with these, so
//! a value the CLI accepts is never rejected by the server for a
//! different reason.
//!
//! Mailbox and host names follow [`crate::names::validate_peer_name`].

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use crate::names::validate_peer_name;

/// Length of each half of a message id (`<thread>-<random>`).
pub const PEER_ID_PART_LEN: usize = 6;
/// Total length of a message id.
pub const PEER_ID_LEN: usize = 2 * PEER_ID_PART_LEN + 1;
/// Maximum subject length in bytes (UTF-8).
pub const MAX_PEER_SUBJECT_BYTES: usize = 256;
/// Maximum message body length in bytes (UTF-8). Checked by the CLI and
/// the server.
pub const MAX_PEER_BODY_BYTES: usize = 512 * 1024;

/// A parsed peer address: `name` (this server) or `host:name`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerAddress<'a> {
    pub host: Option<&'a str>,
    pub name: &'a str,
}

/// Parse and validate a peer address (`"name"` or `"host:name"`). Host
/// and name follow the same rule ([`validate_peer_name`]). Used for the
/// `from` of a `PeerSend` and for the CLI's recipient argument.
pub fn parse_peer_address(addr: &str) -> Result<PeerAddress<'_>, String> {
    match addr.split_once(':') {
        None => {
            validate_peer_name(addr)?;
            Ok(PeerAddress {
                host: None,
                name: addr,
            })
        }
        Some((host, name)) => {
            validate_peer_name(host).map_err(|e| format!("host part of {addr:?}: {e}"))?;
            validate_peer_name(name).map_err(|e| format!("name part of {addr:?}: {e}"))?;
            Ok(PeerAddress {
                host: Some(host),
                name,
            })
        }
    }
}

/// Validate a message id (`<thread>-<random>`, each part six characters
/// of `[0-9a-z]`) and return its thread part.
pub fn message_thread(id: &str) -> Result<&str, String> {
    let bytes = id.as_bytes();
    let well_formed = bytes.len() == PEER_ID_LEN
        && bytes[PEER_ID_PART_LEN] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == PEER_ID_PART_LEN || is_id_byte(*b));
    if well_formed {
        Ok(&id[..PEER_ID_PART_LEN])
    } else {
        Err(format!(
            "invalid message id {id:?} (expected six [0-9a-z], '-', six [0-9a-z])"
        ))
    }
}

/// Validate a bare thread id (six characters of `[0-9a-z]`).
pub fn validate_thread(thread: &str) -> Result<(), String> {
    if thread.len() == PEER_ID_PART_LEN && thread.bytes().all(is_id_byte) {
        Ok(())
    } else {
        Err(format!(
            "invalid thread id {thread:?} (expected six [0-9a-z])"
        ))
    }
}

fn is_id_byte(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit()
}

/// A fresh message id. With `thread`, the id continues that thread
/// (the caller has validated it, e.g. via [`message_thread`]); without,
/// it starts a new one.
pub fn new_message_id(thread: Option<&str>) -> String {
    let thread = match thread {
        Some(t) => {
            debug_assert!(validate_thread(t).is_ok(), "invalid thread {t:?}");
            t.to_string()
        }
        None => random_base36(PEER_ID_PART_LEN),
    };
    format!("{thread}-{}", random_base36(PEER_ID_PART_LEN))
}

/// `len` random characters of `[0-9a-z]`. Unpredictable enough for ids
/// and output markers (seeded from the OS via `RandomState`); not meant
/// for secrets.
pub fn random_base36(len: usize) -> String {
    const ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let mut out = String::with_capacity(len);
    let mut bits = 0u64;
    let mut left = 0;
    while out.len() < len {
        if left == 0 {
            let mut hasher = RandomState::new().build_hasher();
            hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
            if let Ok(d) = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) {
                hasher.write_u128(d.as_nanos());
            }
            hasher.write_u32(std::process::id());
            bits = hasher.finish();
            // 36^12 < 2^64: twelve digits per hash keep the bias negligible.
            left = 12;
        }
        out.push(ALPHABET[(bits % 36) as usize] as char);
        bits /= 36;
        left -= 1;
    }
    out
}

/// Validate an explicit subject: one line, no control characters, at
/// most [`MAX_PEER_SUBJECT_BYTES`] bytes. Empty is allowed.
pub fn validate_subject(subject: &str) -> Result<(), String> {
    if subject.len() > MAX_PEER_SUBJECT_BYTES {
        return Err(format!(
            "subject too long ({} bytes, max {MAX_PEER_SUBJECT_BYTES})",
            subject.len()
        ));
    }
    if let Some(c) = subject.chars().find(|c| is_subject_forbidden(*c)) {
        return Err(format!(
            "subject must be a single line without control characters (found U+{:04X})",
            c as u32
        ));
    }
    Ok(())
}

/// Turn arbitrary text into a valid subject: tabs become spaces, other
/// control characters and line separators are dropped, surrounding
/// whitespace is trimmed and the result is cut to at most
/// [`MAX_PEER_SUBJECT_BYTES`] bytes on a character boundary. The result
/// always passes [`validate_subject`].
pub fn sanitize_subject(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .filter_map(|c| match c {
            '\t' => Some(' '),
            c if is_subject_forbidden(c) => None,
            c => Some(c),
        })
        .collect();
    let trimmed = cleaned.trim();
    truncate_at_char_boundary(trimmed, MAX_PEER_SUBJECT_BYTES)
        .trim_end()
        .to_string()
}

/// Default subject when none is given: the first non-blank line of the
/// body, sanitised. Empty when the body has no visible text.
pub fn subject_from_body(body: &str) -> String {
    body.lines()
        .map(sanitize_subject)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
}

/// Characters a subject may not contain: control characters (C0, DEL,
/// C1) and the Unicode line / paragraph separators.
fn is_subject_forbidden(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
}

/// Longest prefix of `s` that is at most `max` bytes and ends on a
/// character boundary.
fn truncate_at_char_boundary(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_parses_local_and_remote() {
        assert_eq!(
            parse_peer_address("main").unwrap(),
            PeerAddress {
                host: None,
                name: "main"
            }
        );
        assert_eq!(
            parse_peer_address("workpc:builder").unwrap(),
            PeerAddress {
                host: Some("workpc"),
                name: "builder"
            }
        );
    }

    #[test]
    fn address_rejects_hostile_input() {
        for bad in [
            "",
            ":",
            ":main",
            "host:",
            "a:b:c",
            "Host:main",
            "host:Main",
            "host:con",
            "nul:main",
            "ho st:main",
            "host:main\n---\nfrom: x",
            "host\n:main",
            "host:../main",
            "host:main ",
            "主机:main",
            "host:名字",
        ] {
            assert!(
                parse_peer_address(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
        let long_host = format!("{}:main", "h".repeat(65));
        assert!(parse_peer_address(&long_host).is_err());
        let err = parse_peer_address("Host:main").unwrap_err();
        assert!(err.starts_with("host part"), "{err}");
    }

    #[test]
    fn message_id_yields_thread() {
        assert_eq!(message_thread("k3f9a2-x81mqd").unwrap(), "k3f9a2");
        assert_eq!(message_thread("000000-zzzzzz").unwrap(), "000000");
    }

    #[test]
    fn message_id_rejects_malformed_input() {
        for bad in [
            "",
            "k3f9a2",
            "k3f9a2-",
            "k3f9a2x81mqd",
            "k3f9a2_x81mqd",
            "K3F9A2-X81MQD",
            "k3f9a2-x81mqd0",
            "k3f9a-2x81mqd",
            "k3f9a2--81mqd",
            "k3f9a2-x81mq\n",
            "../../-x81mqd",
            "k3f9é-x81mqd",
            "ｋ3f9a2-x81mqd",
        ] {
            assert!(message_thread(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn thread_validation() {
        assert!(validate_thread("k3f9a2").is_ok());
        for bad in ["", "k3f9a", "k3f9a2b", "K3F9A2", "k3f9-2", "k3f9é"] {
            assert!(validate_thread(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn new_ids_are_valid_and_keep_the_thread() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            let id = new_message_id(None);
            let thread = message_thread(&id).expect("valid id").to_string();
            let reply = new_message_id(Some(&thread));
            assert_eq!(message_thread(&reply).unwrap(), thread);
            assert_ne!(reply, id);
            assert!(seen.insert(id), "duplicate id");
        }
    }

    #[test]
    fn random_base36_has_requested_length_and_alphabet() {
        for len in [0, 1, 4, 12, 13, 40] {
            let s = random_base36(len);
            assert_eq!(s.len(), len);
            assert!(s.bytes().all(is_id_byte), "{s:?}");
        }
    }

    #[test]
    fn subject_validation() {
        assert!(validate_subject("").is_ok());
        assert!(validate_subject("build result for feat/x: ok").is_ok());
        assert!(validate_subject("请看这次改动 ✓").is_ok());
        assert!(validate_subject(&"a".repeat(MAX_PEER_SUBJECT_BYTES)).is_ok());
        assert!(validate_subject(&"a".repeat(MAX_PEER_SUBJECT_BYTES + 1)).is_err());
        // 86 three-byte characters = 258 bytes.
        assert!(validate_subject(&"中".repeat(86)).is_err());
        for bad in [
            "a\nb",
            "a\r",
            "a\tb",
            "\u{0}",
            "a\u{7f}",
            "a\u{85}b",
            "a\u{1b}[31m",
            "a\u{2028}b",
            "a\u{2029}b",
        ] {
            assert!(validate_subject(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn sanitize_subject_cleans_and_truncates_safely() {
        assert_eq!(sanitize_subject("  a\tb\u{1b}[0m c\r "), "a b[0m c");
        assert_eq!(sanitize_subject("\u{2028}x\u{2029}"), "x");
        assert_eq!(sanitize_subject("\t\r\n"), "");

        // Multi-byte text cut on a character boundary, never above the cap.
        let cjk = "中".repeat(100); // 300 bytes
        let s = sanitize_subject(&cjk);
        assert_eq!(s.len(), 255);
        assert!(validate_subject(&s).is_ok());

        // 4-byte characters straddling the limit.
        let emoji = format!("ab{}", "😀".repeat(70));
        let s = sanitize_subject(&emoji);
        assert!(s.len() <= MAX_PEER_SUBJECT_BYTES);
        assert_eq!(s.len(), 2 + 4 * 63);
        assert!(validate_subject(&s).is_ok());

        // Trailing whitespace exposed by the cut is trimmed.
        let spaced = format!("{} {}", "a".repeat(255), "b".repeat(10));
        assert_eq!(sanitize_subject(&spaced), "a".repeat(255));
    }

    #[test]
    fn sanitize_output_always_validates() {
        let inputs = [
            String::new(),
            "\u{0}\u{1}\u{2}".to_string(),
            "x".repeat(10_000),
            "é".repeat(1000),
            "a\u{301}".repeat(200),
            "\u{feff}hello".to_string(),
            "🏳️‍🌈".repeat(50),
        ];
        for input in &inputs {
            let s = sanitize_subject(input);
            assert!(validate_subject(&s).is_ok(), "{input:?} -> {s:?}");
        }
    }

    #[test]
    fn subject_from_body_takes_first_visible_line() {
        assert_eq!(subject_from_body("# Title\r\nbody"), "# Title");
        assert_eq!(subject_from_body("\r\n  \n\t\nsecond\nthird"), "second");
        assert_eq!(subject_from_body("\u{1b}\u{7}\nreal"), "real");
        assert_eq!(subject_from_body(""), "");
        assert_eq!(subject_from_body("\n\n \t"), "");
        let long_line = format!("{}\nnext", "长".repeat(200));
        let s = subject_from_body(&long_line);
        assert!(s.len() <= MAX_PEER_SUBJECT_BYTES && s.chars().all(|c| c == '长'));
    }
}
