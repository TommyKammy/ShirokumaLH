//! Use fresh processes because the runtime is shared across sessions.
use shirokuma_engine::{SecurityContext, engine::base_session, runtime};
use std::process::Command;

#[test]
fn spill_codec_from_environment() {
    if let Ok(expected) = std::env::var("LH_TEST_SPILL_CODEC") {
        if expected == "invalid" {
            assert!(
                runtime::init()
                    .unwrap_err()
                    .contains("SHIROKUMA_SPILL_COMPRESSION")
            );
            return;
        }
        runtime::init().unwrap();
        let ctx = base_session(&SecurityContext::default());
        assert_eq!(
            ctx.state()
                .config_options()
                .execution
                .spill_compression
                .to_string(),
            expected
        );
        return;
    }
    for (setting, expected) in [
        ("", "uncompressed"),
        ("ZSTD", "zstd"),
        ("lz4_frame", "lz4_frame"),
        ("invalid", "invalid"),
    ] {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.env_remove("SHIROKUMA_SPILL_COMPRESSION");
        if !setting.is_empty() {
            child.env("SHIROKUMA_SPILL_COMPRESSION", setting);
        }
        assert!(
            child
                .env("LH_TEST_SPILL_CODEC", expected)
                .status()
                .unwrap()
                .success()
        );
    }
}
