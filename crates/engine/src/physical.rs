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

    /// `shirokuma.op.<操作ID>.<子要求ID>` を読む。証跡のキーでなければ `None`。
    pub fn parse_key(key: &str) -> Option<Evidence> {
        let rest = key.strip_prefix(Self::PREFIX)?;
        let (op, child) = rest.split_once('.')?;
        if op.len() != 32 {
            return None;
        }
        Some(Evidence {
            operation: OperationId(u128::from_str_radix(op, 16).ok()?),
            child: child.parse().ok()?,
        })
    }

    /// Iceberg RESTの `Idempotency-Key` に使う値。操作IDと子要求IDの組の全体からUUIDv5を作る
    /// （組が違えば、衝突しない限り別の値。同じ組からは常に同じ値）。
    pub fn idempotency_key(&self) -> String {
        let mut name = [0u8; 20];
        name[..16].copy_from_slice(&self.operation.0.to_be_bytes());
        name[16..].copy_from_slice(&self.child.to_be_bytes());
        uuid::Uuid::new_v5(&Self::KEY_NAMESPACE, &name).to_string()
    }

    /// 冪等キーの名前空間（ShirokumaLHの証跡用に固定した値）。
    const KEY_NAMESPACE: uuid::Uuid =
        uuid::Uuid::from_u128(0x5f1c_7d2a_8b3e_4c90_a6d1_2e7b_9f04_c3a8);
}
