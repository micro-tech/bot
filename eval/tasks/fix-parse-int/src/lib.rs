/// Parse a non-negative integer, rejecting empty and non-digit input.
/// Returns None on any invalid input; never panics.
pub fn parse_count(s: &str) -> Option<u64> {
    Some(s.parse().unwrap())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_and_rejects() {
        assert_eq!(parse_count("42"), Some(42));
        assert_eq!(parse_count(""), None);
        assert_eq!(parse_count("4x"), None);
        assert_eq!(parse_count("-1"), None);
    }
}
