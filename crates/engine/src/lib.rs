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
//! - [`snapshot`](mod@snapshot)・[`dml`](mod@dml): Copy-on-WriteのDMLと書き込み後の検査（計画05a）
//! - [`operations`](mod@operations): 操作の台帳を通した書き込みと、結果が分からなくなったときの復旧（計画05a）、台帳を通したCLONE（計画06a）
//!
//! - [`clone`](mod@clone): テーブルのCLONEの3方式と、共有するファイルの回収（計画06a）
//! - [`load`](mod@load): Parquetファイルの一括の取り込み（計画06c）
//! - [`runtime`](mod@runtime): メモリの上限、ディスクへの退避、その最大値、文の待ち行列（計画06c）
//! - [`uniform_parts`](mod@uniform_parts): R2のマルチパートのために、書き込みを同じ大きさのパートに分ける（計画06c）

pub mod access;
pub mod audit;
pub mod barrier;
pub mod cancel;
pub mod clone;
pub mod context;
pub(crate) mod csv;
mod decoded;
pub mod dml;
mod early_aggregate;
pub mod engine;
pub mod error;
pub mod explain;
mod formats;
pub(crate) mod functions;
pub mod gc;
mod hot_count;
pub mod load;
pub mod metadata;
pub mod ml;
pub mod numeric;
pub mod operations;
mod parallel_scan;
pub mod physical;
pub mod pinned;
pub mod policy;
pub mod profile;
pub mod recovery;
pub mod rest;
mod routine;
pub mod row_identity;
pub mod runtime;
pub(crate) mod sample;
pub(crate) mod scan_pruning;
pub mod snapshot;
pub mod stream;
mod time_travel;
pub mod types;
pub mod uniform_parts;
pub mod variant;
pub mod vector;
mod vector_storage;
mod visibility;
pub mod wap;

pub use context::SecurityContext;
pub use engine::{
    Binding, BindingPolicies, ColumnChangeResult, ColumnChangeSpec, ColumnMode, ColumnSpec,
    CommitOutcome, Engine, EngineConfig, MappingPin, Prepared, PreparedSchemaChange, PreparedWrite,
    StageBinding, StageSource, StatementResult, StatementScope, StreamBinding, ViewBinding,
    commit_outcome,
};
pub use error::{EngineError, Result};
pub use ml::{MlAction, MlOutcome};
pub use physical::Evidence;
pub use pinned::{PinnedTable, PinnedVersion};
pub use policy::{MaskSpec, PolicyArg, RowAccessSpec};
