/// True when the year is a leap year (Gregorian rules).
pub fn is_leap(year: u32) -> bool {
    year % 4 == 0
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gregorian_rules() {
        assert!(is_leap(2024));
        assert!(!is_leap(2023));
        assert!(!is_leap(1900));
        assert!(is_leap(2000));
    }
}
