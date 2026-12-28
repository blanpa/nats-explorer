//! The NATS subject rules the rest of the server needs, in one place.

/// Whether a subject matches a NATS pattern: `*` is one token, `>` the rest
/// of the subject (at least one token).
pub fn matches(pattern: &str, subject: &str) -> bool {
    let mut st = subject.split('.');
    let mut pt = pattern.split('.');
    while let Some(p) = pt.next() {
        if p == ">" {
            return pt.next().is_none() && st.next().is_some();
        }
        match st.next() {
            Some(s) if p == "*" || p == s => {}
            _ => return false,
        }
    }
    st.next().is_none()
}

/// The leading literal tokens of a pattern, empty when it starts with a wildcard.
pub fn literal_prefix(pattern: &str) -> String {
    pattern
        .split('.')
        .take_while(|t| *t != "*" && *t != ">")
        .collect::<Vec<_>>()
        .join(".")
}

/// Whether `subject` is strictly below `prefix`.
pub fn is_below(subject: &str, prefix: &str) -> bool {
    subject.len() > prefix.len()
        && subject.as_bytes()[prefix.len()] == b'.'
        && subject.starts_with(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        assert!(matches("a.*.c", "a.b.c"));
        assert!(matches("a.>", "a.b.c"));
        assert!(!matches("a.>", "a"));
        assert!(!matches("a.*", "a.b.c"));
        assert!(!matches("a.b", "a"));
        assert!(matches(">", "x"));
        assert_eq!(literal_prefix("a.b.*.c"), "a.b");
        assert_eq!(literal_prefix(">"), "");
        assert!(is_below("a.b", "a"));
        assert!(!is_below("ab.c", "a"));
    }
}
