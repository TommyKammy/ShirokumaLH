//! ML モデルの定義と可視範囲の比較（仕様書 §9.14.4、ADR-0002 §4）。
//!
//! 学習成果物は元データの可視範囲を保持する派生データ。推論の認可はカタログが行い、
//! ここでは型と純粋な比較だけを置く。

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{Error, ErrorCode, Result};
use crate::id::ObjectId;

/// ML モデルの種類（仕様書 §9.14.4）。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default)]
pub enum MlModelKind {
    #[default]
    Forecast,
    AnomalyDetection,
    Classification,
}

impl MlModelKind {
    pub const ALL: &'static [MlModelKind] = &[
        MlModelKind::Forecast,
        MlModelKind::AnomalyDetection,
        MlModelKind::Classification,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            MlModelKind::Forecast => "FORECAST",
            MlModelKind::AnomalyDetection => "ANOMALY_DETECTION",
            MlModelKind::Classification => "CLASSIFICATION",
        }
    }

    pub fn from_name(name: &str) -> Option<MlModelKind> {
        MlModelKind::ALL
            .iter()
            .copied()
            .find(|k| k.name().eq_ignore_ascii_case(name))
    }
}

/// 仕様書 §9.14.4 の ML 関数の識別子。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum MlFunction {
    Forecast,
    AnomalyDetection,
    Classification,
}

impl MlFunction {
    pub const ALL: &'static [MlFunction] = &[
        MlFunction::Forecast,
        MlFunction::AnomalyDetection,
        MlFunction::Classification,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            MlFunction::Forecast => "FORECAST",
            MlFunction::AnomalyDetection => "ANOMALY_DETECTION",
            MlFunction::Classification => "CLASSIFICATION",
        }
    }

    pub fn from_name(name: &str) -> Option<MlFunction> {
        MlFunction::ALL
            .iter()
            .copied()
            .find(|f| f.name().eq_ignore_ascii_case(name))
    }

    pub const fn arity(self) -> usize {
        match self {
            MlFunction::Forecast => 2,
            MlFunction::AnomalyDetection => 3,
            MlFunction::Classification => 2,
        }
    }

    pub const fn kind(self) -> MlModelKind {
        match self {
            MlFunction::Forecast => MlModelKind::Forecast,
            MlFunction::AnomalyDetection => MlModelKind::AnomalyDetection,
            MlFunction::Classification => MlModelKind::Classification,
        }
    }
}

/// 学習時の可視範囲（仕様書 §9.14.4、§9.12）。
///
/// すべての項目が揃っていること（`None` や `unknown` は不明として拒否）と、
/// 時刻に依存しないことを比較で確かめる。主ロールと有効ロールの集合を別に持つので、
/// 主ロールとセカンダリロールを入れ替えた場合も一致しない。
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct VisibilityScope {
    /// 学習・推論を実行する利用者。
    pub user: Option<ObjectId>,
    /// 主ロール。
    pub primary_role: Option<ObjectId>,
    /// 有効なロールの ID 集合（主ロールを含む）。
    pub active_roles: Option<BTreeSet<ObjectId>>,
    /// ポリシー本体が実際に参照したセッション値。
    pub session_values: Option<BTreeMap<String, String>>,
    /// §9.12 の認可依存先 ID と、その版（ポリシー・マッピング表を含む）。
    pub auth_dependencies: Option<BTreeMap<ObjectId, u64>>,
    /// 時刻に依存するポリシー・依存先を含む。
    pub time_dependent: bool,
    /// 不明な項目がある（要求された依存先や版を取得できない）。
    pub unknown: bool,
}

impl VisibilityScope {
    /// すべての項目が揃い、不明でないか。時刻依存は比較側で別に拒否する。
    pub fn has_all_fields(&self) -> bool {
        if self.unknown {
            return false;
        }
        let (Some(primary), Some(roles)) = (self.primary_role, &self.active_roles) else {
            return false;
        };
        self.user.is_some()
            && roles.contains(&primary)
            && self.session_values.is_some()
            && self.auth_dependencies.is_some()
    }

    /// すべての項目が揃った範囲を作る。
    pub fn new(
        user: ObjectId,
        primary_role: ObjectId,
        active_roles: BTreeSet<ObjectId>,
        session_values: BTreeMap<String, String>,
        auth_dependencies: BTreeMap<ObjectId, u64>,
    ) -> Self {
        VisibilityScope {
            user: Some(user),
            primary_role: Some(primary_role),
            active_roles: Some(active_roles),
            session_values: Some(session_values),
            auth_dependencies: Some(auth_dependencies),
            time_dependent: false,
            unknown: false,
        }
    }
}

/// 学習時と現在の可視範囲が一致するか。欠落・不明・時刻依存は常に不一致。
pub fn visibility_matches(training: &VisibilityScope, current: &VisibilityScope) -> bool {
    training.has_all_fields()
        && current.has_all_fields()
        && !training.time_dependent
        && !current.time_dependent
        && training.user == current.user
        && training.primary_role == current.primary_role
        && training.active_roles == current.active_roles
        && training.session_values == current.session_values
        && training.auth_dependencies == current.auth_dependencies
}

/// ML モデルの定義（`Detail::MlModel`）。
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct MlModelDetail {
    pub kind: MlModelKind,
    /// 学習に使う SELECT の定義（空は不正）。
    pub definition: String,
    /// 学習の入力にする表・ビュー（1件以上。作成時に SELECT を再確認する）。
    pub referenced: Vec<ObjectId>,
    /// 学習時の可視範囲。
    pub training_scope: VisibilityScope,
}

impl MlModelDetail {
    pub fn new(
        kind: MlModelKind,
        definition: impl Into<String>,
        referenced: Vec<ObjectId>,
        training_scope: VisibilityScope,
    ) -> Result<Self> {
        let detail = MlModelDetail {
            kind,
            definition: definition.into(),
            referenced,
            training_scope,
        };
        detail.validate()?;
        Ok(detail)
    }

    pub fn validate(&self) -> Result<()> {
        if self.definition.trim().is_empty() {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                "An ML model requires a training SELECT definition.",
            ));
        }
        if self.referenced.is_empty() {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                "An ML model requires at least one input table or view.",
            ));
        }
        let mut seen = BTreeSet::new();
        for id in &self.referenced {
            if !seen.insert(*id) {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    "An ML model input table is listed more than once.",
                ));
            }
        }
        if !self.training_scope.has_all_fields() {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                "The ML model visibility scope is missing a required field or is unknown.",
            ));
        }
        if self.training_scope.time_dependent {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                "An ML model cannot be trained from a time-dependent policy.",
            ));
        }
        let deps = self
            .training_scope
            .auth_dependencies
            .as_ref()
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::InvalidParameterValue,
                    "The ML model visibility scope is missing authorization dependencies.",
                )
            })?;
        for id in &self.referenced {
            if !deps.contains_key(id) {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    "The ML model training scope must include every input ID and version.",
                ));
            }
        }
        Ok(())
    }
}
