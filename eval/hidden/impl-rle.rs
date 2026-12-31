use impl_rle::rle;
#[test]
fn encodes_runs() {
    assert_eq!(rle(""), "");
    assert_eq!(rle("a"), "a1");
    assert_eq!(rle("aaabbc"), "a3b2c1");
    assert_eq!(rle("abc"), "a1b1c1");
    assert_eq!(rle("zzzzzzzzzz"), "z10");
}
