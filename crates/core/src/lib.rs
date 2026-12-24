//! ShirokumaLHのコア。
//!
//! このcrateはゼロ依存の境界の内側にある（ADR-0001 §3）。
//!
//! - `#![no_std]` で、使えるのは `core` と `alloc` だけ。`std` を使うとコンパイルできない。
//! - サードパーティのcrateに依存しない。`scripts/check-zero-deps.sh` がCIで検査する。
//! - I/O・時刻・乱数・ID生成を内部で行わない。必要な値は外から渡す。
//! - `wasm32-unknown-unknown` とネイティブの両方でビルドする。
//! - テストは `tests/` に置く（テストのcrateは `std` を使ってよい）。
//!
//! 製品の意味は [Snowflake互換仕様](../../docs/spec/snowflake-compat.md) に従う。
//!
//! | モジュール | 仕様書 |
//! |---|---|
//! | [`ident`] | §3.4 識別子と名前 |
//! | [`kind`]・[`privilege`] | §3.1 オブジェクトモデル、§4.2 権限の一覧 |
//! | [`catalog`] | §3〜§4、§7（オブジェクト、権限の判定、DROP・UNDROP・CLONE、ポリシーの割り当て） |
//! | [`session`]・[`param`] | §5 セッションとパラメータ |
//! | [`warehouse`] | §6 仮想ウェアハウス |
//! | [`usage`] | §6.4 費用の上限 |
//! | [`operation`] | §3.6 操作の台帳と結果不明の復旧、§7.4 書き込みの借用 |
//! | [`error`] | §10.3 エラー |
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod ai;
pub mod catalog;
pub mod error;
pub mod id;
pub mod ident;
pub mod kind;
pub mod ml;
pub mod operation;
pub mod param;
pub mod privilege;
pub mod resource;
pub mod session;
pub mod usage;
pub mod vector;
pub mod wap;
pub mod warehouse;

pub use error::{Error, ErrorCode, Result};

/// コアのバージョン。ビルドとwasmの読み込みの確認に使う。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
