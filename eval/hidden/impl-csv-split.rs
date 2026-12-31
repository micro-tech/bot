use impl_csv_split::split_csv;
#[test]
fn csv_cases() {
    assert_eq!(split_csv("a,b,c"), vec!["a", "b", "c"]);
    assert_eq!(split_csv("a,\"b,c\",d"), vec!["a", "b,c", "d"]);
    assert_eq!(split_csv("\"say \"\"hi\"\"\",x"), vec!["say \"hi\"", "x"]);
    assert_eq!(split_csv(""), vec![""]);
}
