//! SQL文のパースと、制御プレーンとウェアハウスへの振り分け（段階0の計画11）。
//!
//! | モジュール | 内容 |
//! |---|---|
//! | [`ai_sql`] | AI SQL 関数の AST 書き換え計画 |
//! | [`analyze`] | 文をパースして振り分け先を決める入口 |
//! | [`parser`]・[`lexer`] | 管理系の文の手書きパーサ（文法は docs/spec/sql-grammar.md） |
//! | [`query`] | sqlparser-rs（`SnowflakeDialect`、版を固定）に任せる文と式 |
//! | [`classify`]・[`functions`] | 必要な能力（読取・書込・管理・外部送信）の分類 |
//! | [`control`] | 制御プレーンの文をコアで実行する |
//! | [`bind`] | ウェアハウスの文の名前を解決し、認可を確定して束縛を作る |
//! | [`definitions`] | カタログから定義を引く（能力の合成に使う） |
//! | [`viewcols`] | ビューの出力の列と、実行する定義 |
//!
//! wasm（エッジ）とネイティブ（サーバー）の両方でビルドする。I/O・時刻・ID生成は外から渡す。

pub mod ai_sql;
pub mod analyze;
pub mod bind;
pub mod classify;
pub mod control;
pub mod definitions;
pub mod functions;
mod history;
mod information;
pub mod lexer;
mod metadata;
pub mod ml;
pub mod names;
pub mod operations;
pub mod parser;
pub mod query;
pub mod session_batch;
pub mod stage;
pub mod time_travel;
pub mod viewcols;
pub mod wap;

pub use analyze::{Analysis, Statement, parse, parse_ddl_version};
