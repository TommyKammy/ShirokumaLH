//! AI モデルの定義・関数・利用履歴のコア型（仕様書 §9.14、ADR-0002）。
//!
//! 2-20 では型と制約だけを置く。資格情報・送信先の接続設定・本文・応答は持たない。

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{Error, ErrorCode, Result};
use crate::id::{ObjectId, OperationId, Timestamp};
use crate::vector::VECTOR_MAX_DIMENSION;

/// 1米ドルあたりの百万分の一単位（履歴の金額はこの非負整数）。
pub const MICROS_PER_USD: u64 = 1_000_000;

/// AI モデルの用途（仕様書 §9.14.1）。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum AiPurpose {
    Complete,
    Classify,
    Extract,
    Summarize,
    Sentiment,
    Translate,
    Embed,
    Assistant,
}

impl AiPurpose {
    pub const ALL: &'static [AiPurpose] = &[
        AiPurpose::Complete,
        AiPurpose::Classify,
        AiPurpose::Extract,
        AiPurpose::Summarize,
        AiPurpose::Sentiment,
        AiPurpose::Translate,
        AiPurpose::Embed,
        AiPurpose::Assistant,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            AiPurpose::Complete => "COMPLETE",
            AiPurpose::Classify => "CLASSIFY",
            AiPurpose::Extract => "EXTRACT",
            AiPurpose::Summarize => "SUMMARIZE",
            AiPurpose::Sentiment => "SENTIMENT",
            AiPurpose::Translate => "TRANSLATE",
            AiPurpose::Embed => "EMBED",
            AiPurpose::Assistant => "ASSISTANT",
        }
    }

    pub fn from_name(name: &str) -> Option<AiPurpose> {
        AiPurpose::ALL
            .iter()
            .copied()
            .find(|p| p.name().eq_ignore_ascii_case(name))
    }
}

/// AI モデルのアダプター上のモデル名を検査する（仕様書 §9.14.1）。
///
/// 1〜255 バイトの英数字と `@._/-` の ASCII 文字だけ。URL・資格情報・空のパス要素・
/// `.` と `..` の要素を拒否する。
pub fn validate_model_name(name: &str) -> Result<()> {
    let invalid = |why: &str| {
        Err(Error::new(
            ErrorCode::InvalidParameterValue,
            format!("Invalid AI model name: {why}."),
        ))
    };
    if name.is_empty() || name.len() > 255 {
        return invalid("must be 1 to 255 bytes");
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'.' | b'_' | b'/' | b'-'))
    {
        return invalid("contains characters that are not allowed");
    }
    if name.contains("://") {
        return invalid("URLs are not allowed");
    }
    for segment in name.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return invalid("empty, '.' and '..' path elements are not allowed");
        }
    }
    Ok(())
}

/// AI モデルの定義（`Detail::AiModel`）。
///
/// 接続先・資格情報はアダプターが持ち、ここには置かない。
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct AiModelDetail {
    /// アダプター上のモデル名（SQL の `MODEL_NAME = '...'`）。
    pub model_name: String,
    /// 空でない用途の集合（重複なし）。
    pub purposes: Vec<AiPurpose>,
    /// `EMBED` を含む場合に必須で、それ以外では指定できない次元（1〜4096）。
    pub dimension: Option<u32>,
}

impl AiModelDetail {
    pub fn new(
        model_name: impl Into<String>,
        purposes: Vec<AiPurpose>,
        dimension: Option<u32>,
    ) -> Result<Self> {
        let detail = AiModelDetail {
            model_name: model_name.into(),
            purposes,
            dimension,
        };
        detail.validate()?;
        Ok(detail)
    }

    pub fn validate(&self) -> Result<()> {
        validate_model_name(&self.model_name)?;
        if self.purposes.is_empty() {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                "An AI model requires at least one purpose.",
            ));
        }
        let mut seen = BTreeSet::new();
        for purpose in &self.purposes {
            if !seen.insert(*purpose) {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    format!("AI purpose {} is specified more than once.", purpose.name()),
                ));
            }
        }
        if let Some(dimension) = self.dimension
            && !(1..=VECTOR_MAX_DIMENSION).contains(&dimension)
        {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                format!("AI model DIMENSION must be between 1 and {VECTOR_MAX_DIMENSION}."),
            ));
        }
        if self.purposes.contains(&AiPurpose::Embed) {
            if self.dimension.is_none() {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    "An AI model with purpose EMBED requires DIMENSION.",
                ));
            }
        } else if self.dimension.is_some() {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                "DIMENSION is only allowed when the AI model has purpose EMBED.",
            ));
        }
        Ok(())
    }
}

/// AI 関数の結果の型（[`AiFunction`]）。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum AiFunctionResult {
    Varchar,
    Float,
    Vector,
}

/// 仕様書 §9.14.2 の AI SQL 関数の識別子。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum AiFunction {
    Complete,
    Classify,
    Extract,
    Summarize,
    Sentiment,
    Translate,
    Embed,
}

impl AiFunction {
    pub const ALL: &'static [AiFunction] = &[
        AiFunction::Complete,
        AiFunction::Classify,
        AiFunction::Extract,
        AiFunction::Summarize,
        AiFunction::Sentiment,
        AiFunction::Translate,
        AiFunction::Embed,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            AiFunction::Complete => "AI_COMPLETE",
            AiFunction::Classify => "AI_CLASSIFY",
            AiFunction::Extract => "AI_EXTRACT",
            AiFunction::Summarize => "AI_SUMMARIZE",
            AiFunction::Sentiment => "AI_SENTIMENT",
            AiFunction::Translate => "AI_TRANSLATE",
            AiFunction::Embed => "AI_EMBED",
        }
    }

    pub fn from_name(name: &str) -> Option<AiFunction> {
        AiFunction::ALL
            .iter()
            .copied()
            .find(|f| f.name().eq_ignore_ascii_case(name))
    }

    /// 引数の数（モデル名や SQL の値引数を含む、SQL の呼び出しでの個数）。
    pub const fn arity(self) -> usize {
        match self {
            AiFunction::Complete => 2,
            AiFunction::Classify => 2,
            AiFunction::Extract => 2,
            AiFunction::Summarize => 1,
            AiFunction::Sentiment => 1,
            AiFunction::Translate => 3,
            AiFunction::Embed => 2,
        }
    }

    pub const fn purpose(self) -> AiPurpose {
        match self {
            AiFunction::Complete => AiPurpose::Complete,
            AiFunction::Classify => AiPurpose::Classify,
            AiFunction::Extract => AiPurpose::Extract,
            AiFunction::Summarize => AiPurpose::Summarize,
            AiFunction::Sentiment => AiPurpose::Sentiment,
            AiFunction::Translate => AiPurpose::Translate,
            AiFunction::Embed => AiPurpose::Embed,
        }
    }

    pub const fn result_type(self) -> AiFunctionResult {
        match self {
            AiFunction::Complete
            | AiFunction::Classify
            | AiFunction::Extract
            | AiFunction::Summarize
            | AiFunction::Translate => AiFunctionResult::Varchar,
            AiFunction::Sentiment => AiFunctionResult::Float,
            AiFunction::Embed => AiFunctionResult::Vector,
        }
    }
}

/// AI 使用履歴の呼び出し元（仕様書 §9.14.3）。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum AiCaller {
    Sql,
    Workbench,
    Cli,
    Mcp,
}

impl AiCaller {
    pub const ALL: &'static [AiCaller] = &[
        AiCaller::Sql,
        AiCaller::Workbench,
        AiCaller::Cli,
        AiCaller::Mcp,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            AiCaller::Sql => "SQL",
            AiCaller::Workbench => "WORKBENCH",
            AiCaller::Cli => "CLI",
            AiCaller::Mcp => "MCP",
        }
    }
}

/// AI 試行の状態（仕様書 §9.14.3）。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum AiUsageState {
    Rejected,
    Reserved,
    Succeeded,
    Failed,
    SettlementPending,
}

impl AiUsageState {
    pub const ALL: &'static [AiUsageState] = &[
        AiUsageState::Rejected,
        AiUsageState::Reserved,
        AiUsageState::Succeeded,
        AiUsageState::Failed,
        AiUsageState::SettlementPending,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            AiUsageState::Rejected => "REJECTED",
            AiUsageState::Reserved => "RESERVED",
            AiUsageState::Succeeded => "SUCCEEDED",
            AiUsageState::Failed => "FAILED",
            AiUsageState::SettlementPending => "SETTLEMENT_PENDING",
        }
    }
}

/// `ACCOUNT_USAGE.AI_USAGE_HISTORY` の1行（仕様書 §9.14.3）。
///
/// 入力・応答・SQL 本文・エラー本文・秘密は持たない。未確定・不明の値は `None`（NULL）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AiUsageHistoryRow {
    pub attempt_id: OperationId,
    pub request_id: OperationId,
    pub query_id: Option<OperationId>,
    pub user_id: ObjectId,
    pub primary_role_id: ObjectId,
    pub caller: AiCaller,
    /// 送信前の拒否などで未確定なら `None`。
    pub model_id: Option<ObjectId>,
    pub purpose: AiPurpose,
    /// 経路の識別子（1〜128 バイトの英数字と `._-`）。未確定なら `None`。
    pub route: Option<String>,
    pub at: Timestamp,
    pub state: AiUsageState,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub neurons_used: Option<u64>,
    pub reserved_micros: Option<u64>,
    pub estimated_micros: Option<u64>,
    pub pricing_version: Option<String>,
    pub error_code: Option<ErrorCode>,
}

fn validate_deployment_identifier(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 128
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(Error::new(
            ErrorCode::InvalidParameterValue,
            "Deployment identifiers must be 1 to 128 ASCII letters, digits, '.', '_' or '-'.",
        ));
    }
    Ok(())
}

impl AiUsageHistoryRow {
    /// この履歴を閲覧できるか。`MONITOR USAGE` は全件、それ以外は本人分だけ。
    pub fn visible_to(&self, user: ObjectId, monitor_usage: bool) -> bool {
        monitor_usage || self.user_id == user
    }

    /// 整形上の検査。識別子の形式だけを確かめ、秘密や本文は扱わない。
    pub fn validate(&self) -> Result<()> {
        if let Some(route) = &self.route {
            validate_deployment_identifier(route)?;
        }
        if let Some(version) = &self.pricing_version {
            validate_deployment_identifier(version)?;
        }
        Ok(())
    }
}
