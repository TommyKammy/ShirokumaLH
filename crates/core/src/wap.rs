//! WAP（Write-Audit-Publish、仕様書 §9.13.4）の純粋な状態遷移。
//!
//! 候補はテーブル ID と候補名の組で解決する。物理ブランチ名は内部で生成し、
//! 候補の状態は WRITTEN → AUDITED → PUBLISHED、または WRITTEN/AUDITED → DISCARDED と進む。
//! 検査に失敗した候補は WRITTEN に戻り、以前の合格を使わない。
//! このモジュールは I/O を持たず、Catalog が状態を保存する。

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{Error, ErrorCode, Result};
use crate::id::{ObjectId, OperationId};

/// 候補の状態（`SHOW WAPS` の state 列）。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum WapState {
    Written,
    Audited,
    Published,
    Discarded,
}

impl WapState {
    pub const fn name(self) -> &'static str {
        match self {
            WapState::Written => "WRITTEN",
            WapState::Audited => "AUDITED",
            WapState::Published => "PUBLISHED",
            WapState::Discarded => "DISCARDED",
        }
    }

    /// まだ公開も破棄もされていない候補か。
    pub const fn is_open(self) -> bool {
        matches!(self, WapState::Written | WapState::Audited)
    }
}

/// 候補の内容。固定した main の基点と候補スナップショットを保持する。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct WapCandidate {
    pub table: ObjectId,
    pub table_uuid: String,
    pub schema_id: i32,
    /// 書き込み時に固定した main の基点スナップショット（空表は `None`）。
    pub base_snapshot: Option<i64>,
    pub name: String,
    /// WRITE の操作ID。候補の所有を表す。
    pub operation: OperationId,
    pub branch: String,
    pub snapshot_id: i64,
    /// WRITE が書き込んだ列（アクセス履歴と公開時の監査に使う）。
    pub columns: Vec<String>,
    pub state: WapState,
    /// 最後に合格した検査の行数。検査に失敗すると消える。
    pub audited_rows: Option<u64>,
}

/// 候補を作る前の予約（WRITE の処理中）。候補名の重複と表の削除を止める。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct WapReservation {
    pub name: String,
    pub operation: OperationId,
}

/// 候補の物理ブランチ名（内部で生成する。利用者の候補名は使わない）。
pub fn branch_name(operation: OperationId) -> String {
    format!("wap_{:032x}", operation.0)
}

fn invalid_state(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::InvalidState, message)
}

impl WapCandidate {
    #[allow(clippy::too_many_arguments)]
    pub fn written(
        table: ObjectId,
        table_uuid: String,
        schema_id: i32,
        base_snapshot: Option<i64>,
        name: String,
        operation: OperationId,
        branch: String,
        snapshot_id: i64,
        columns: Vec<String>,
    ) -> Result<WapCandidate> {
        if table_uuid.is_empty() || name.is_empty() || branch.is_empty() || snapshot_id <= 0 {
            return Err(Error::internal("Invalid WAP candidate"));
        }
        Ok(WapCandidate {
            table,
            table_uuid,
            schema_id,
            base_snapshot,
            name,
            operation,
            branch,
            snapshot_id,
            columns,
            state: WapState::Written,
            audited_rows: None,
        })
    }

    /// 検査結果を反映する。一致なら AUDITED、不一致なら WRITTEN に戻して合格を取り消す。
    /// 戻り値は一致したか。
    pub fn audit(&mut self, expected: u64, actual: u64) -> Result<bool> {
        if !self.state.is_open() {
            return Err(invalid_state(
                "Only an unpublished WAP candidate can be audited.",
            ));
        }
        if expected == actual {
            self.state = WapState::Audited;
            self.audited_rows = Some(actual);
            Ok(true)
        } else {
            self.state = WapState::Written;
            self.audited_rows = None;
            Ok(false)
        }
    }

    /// 公開できる候補か（STATE と固定した版の照合）。
    pub fn check_publish(
        &self,
        table_uuid: &str,
        schema_id: i32,
        base_snapshot: Option<i64>,
        branch: &str,
        snapshot_id: i64,
    ) -> Result<()> {
        if self.state != WapState::Audited {
            return Err(invalid_state(
                "Only an audited WAP candidate can be published.",
            ));
        }
        if self.table_uuid != table_uuid
            || self.schema_id != schema_id
            || self.base_snapshot != base_snapshot
            || self.branch != branch
            || self.snapshot_id != snapshot_id
        {
            return Err(Error::new(
                ErrorCode::CommitConflict,
                "The WAP candidate no longer matches the table.",
            ));
        }
        Ok(())
    }

    /// PUBLISH の確定を反映する。
    pub fn publish(&mut self) -> Result<()> {
        if self.state != WapState::Audited {
            return Err(invalid_state(
                "Only an audited WAP candidate can be published.",
            ));
        }
        self.state = WapState::Published;
        Ok(())
    }

    /// DISCARD の確定を反映する（検査結果によらず未公開なら破棄できる）。
    pub fn discard(&mut self) -> Result<()> {
        if !self.state.is_open() {
            return Err(invalid_state(
                "Only an unpublished WAP candidate can be discarded.",
            ));
        }
        self.state = WapState::Discarded;
        self.audited_rows = None;
        Ok(())
    }

    /// 未公開のまま残っているか。
    pub fn blocks_drop(&self) -> bool {
        self.state.is_open()
    }
}
