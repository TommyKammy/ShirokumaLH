//! ShirokumaLHのエンジン（段階0の計画03）。DataFusionとiceberg-rustでIcebergのテーブルを読み書きする。
//!
//! - [`physical`](mod@physical): 物理名と証跡（仕様書 §3.3、§3.6.3）
//! - [`pinned`](mod@pinned): スナップショットと列の解決のメタデータを固定して読むテーブルプロバイダ（仕様書 §4.3の13）
//! - [`numeric`](mod@numeric): 数値演算の規則（仕様書 §10.2）
//! - [`engine`](mod@engine): カタログへの接続、テーブルの作成、文の実行、メタデータだけのコミット
//! - [`rest`](mod@rest): Iceberg RESTへ直接送る要求（冪等キー、列の改名）
//!
//! ポリシーの強制（計画04）とDMLの書き換え（計画05a）は、まだ入れていない。

pub mod engine;
pub mod error;
pub mod numeric;
pub mod physical;
pub mod pinned;
pub mod rest;
pub mod types;

pub use engine::{Binding, ColumnSpec, Engine, EngineConfig, StatementResult};
pub use error::{EngineError, Result};
pub use physical::Evidence;
pub use pinned::{PinnedTable, PinnedVersion};
