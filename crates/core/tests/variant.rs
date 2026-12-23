use shirokuma_core::catalog::tag_type_family;

#[test]
fn variant_logical_types_have_distinct_tag_families() {
    assert_eq!(tag_type_family("VARIANT"), Some("VARIANT"));
    assert_eq!(tag_type_family("OBJECT"), Some("OBJECT"));
    assert_eq!(tag_type_family("ARRAY"), Some("ARRAY"));
    assert_eq!(tag_type_family("variant"), Some("VARIANT"));
    assert_eq!(tag_type_family("VARCHAR(10)"), Some("TEXT"));
}
