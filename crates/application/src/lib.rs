//! ユースケースとポートのトレイト。
//!
//! このcrateはゼロ依存の境界の内側にある（ADR-0001 §3）。
//!
//! - `#![no_std]` で、使えるのは `core` と `alloc` だけ。`std` を使うとコンパイルできない。
//! - サードパーティのcrateに依存しない。`scripts/check-zero-deps.sh` がCIで検査する。
//! - I/O・時刻・乱数・ID生成を内部で行わない。必要な値は外から渡す。
//! - `wasm32-unknown-unknown` とネイティブの両方でビルドする。
//! - テストは `tests/` に置く（テストのcrateは `std` を使ってよい）。
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

/// 依存しているコアのバージョン。
pub fn core_version() -> &'static str {
    shirokuma_core::VERSION
}
