pub fn greet(name: &str) -> String {
    format!("hello {name}")
}
pub fn shout(name: &str) -> String {
    let loud: u32 = greet(name).to_uppercase();
    loud
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn greets_and_shouts() {
        assert_eq!(greet("john"), "hello john");
        assert_eq!(shout("john"), "HELLO JOHN");
    }
}
