//! ShirokumaLHのエンジン（段階0の計画03）。DataFusionとiceberg-rustでIcebergのテーブルを読み書きする。
//!
//! - [`physical`](mod@physical): 物理名と証跡（仕様書 §3.3、§3.6.3）
//! - [`pinned`](mod@pinned): スナップショットと列の解決のメタデータを固定して読むテーブルプロバイダ（仕様書 §4.3の13）
//! - [`numeric`](mod@numeric): 数値演算の規則（仕様書 §10.2）
//! - [`engine`](mod@engine): カタログへの接続、テーブルの作成、文の実行、メタデータだけのコミット
//! - [`rest`](mod@rest): Iceberg RESTへ直接送る要求（冪等キー、列の改名）
//!
//! - [`policy`](mod@policy)・[`barrier`](mod@barrier)・[`explain`](mod@explain): ポリシーの強制と表示の可視性（計画04）
//!
//! DMLの書き換えと書き込み後の検査（計画05a）は、まだ入れていない。

pub mod barrier;
pub mod context;
pub mod engine;
pub mod error;
pub mod explain;
pub mod numeric;
pub mod physical;
pub mod pinned;
pub mod policy;
pub mod rest;
pub mod types;

pub use context::SecurityContext;
pub use engine::{
    Binding, BindingPolicies, ColumnSpec, Engine, EngineConfig, StatementResult, StatementScope,
    ViewBinding,
};
pub use error::{EngineError, Result};
pub use physical::Evidence;
pub use pinned::{PinnedTable, PinnedVersion};
pub use policy::{MaskSpec, PolicyArg, RowAccessSpec};
