/// Sum of 1..=n. The test says what it should be; the code disagrees.
pub fn sum_to(n: u64) -> u64 {
    (1..n).sum()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sums_inclusive() {
        assert_eq!(sum_to(1), 1);
        assert_eq!(sum_to(10), 55);
    }
}
