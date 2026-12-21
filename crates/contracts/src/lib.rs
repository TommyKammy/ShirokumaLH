//! バージョン付きのAPI・イベント・SQLコマンドの型（serdeを許可）
//!
//! | モジュール | 内容 |
//! |---|---|
//! | [`command`] | 手書きパーサが作る管理系の文のコマンド型（仕様書 §9「手書き」） |
//! | [`capability`] | 文の必要な能力（読取・書込・管理・外部送信）と振り分け先（仕様書 §9） |
//! | [`result`] | 制御プレーンの文の結果（`SHOW` などの結果セット） |
//! | [`scope`] | ウェアハウスに送る文と束縛（エンジンの `/v1/statements` と同じ形） |
//! | [`status`] | エラーコードとHTTPステータスの対応 |
//!
//! 型はJSONで送受信する。互換性を壊す変更は [`VERSION`] を上げる。
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod capability;
pub mod clone;
pub mod command;
pub mod result;
pub mod scope;
pub mod status;

/// 契約の版。互換性を壊す変更で上げる。
pub const VERSION: u32 = 1;
