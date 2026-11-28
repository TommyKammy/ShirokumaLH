//! 論理名と物理名（仕様書 §3.3）。Icebergカタログ上の名前は、不変のオブジェクトIDから作る。

use shirokuma_core::id::{ObjectId, OperationId};

/// データベースのnamespace: `d_<データベースID>`（IDは32桁の16進）。
pub fn namespace_name(database: ObjectId) -> String {
    format!("d_{:032x}", database.0)
}

/// テーブル: `t_<テーブルID>`。
pub fn table_name(table: ObjectId) -> String {
    format!("t_{:032x}", table.0)
}

/// 操作と子要求の証跡（仕様書 §3.6.3）。テーブルのプロパティとスナップショットのsummaryのキー。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Evidence {
    pub operation: OperationId,
    pub child: u32,
}

impl Evidence {
    pub const PREFIX: &'static str = "shirokuma.op.";

    /// `shirokuma.op.<操作ID>.<子要求ID>`。
    pub fn key(&self) -> String {
        format!("{}{:032x}.{}", Self::PREFIX, self.operation.0, self.child)
    }

    /// Iceberg RESTの `Idempotency-Key` に使う値。操作ID（UUIDv7）の下位ビットに子要求IDを混ぜ、
    /// UUIDの形と版のビットを保ったまま子要求ごとに別の値にする。
    pub fn idempotency_key(&self) -> String {
        let v = self.operation.0 ^ u128::from(self.child);
        let hex = format!("{v:032x}");
        format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        )
    }
}
