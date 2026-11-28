#[test]
fn depends_on_core() {
    assert_eq!(
        shirokuma_application::core_version(),
        shirokuma_core::VERSION
    );
}
