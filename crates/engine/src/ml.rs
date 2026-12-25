//! 時系列と分類の学習・推論（仕様書 2-26・2-27、
//! [`docs/spec/ml-timeseries.md`]・[`docs/spec/ml-classification.md`]）。
//!
//! 学習は認可済み SELECT の結果から行い、入力表とマッピング表の実際の固定版を
//! 成果物に含める。推論では再学習せず、再度実行した SELECT の固定版が成果物と
//! 完全に一致したときだけ結果を返す。

pub(crate) mod classification;

use std::sync::Arc;

use augurs_core::{Fit, Predict};
use augurs_ets::AutoETS;
use augurs_mstl::MSTLModel;
use base64::Engine as _;
use datafusion::arrow::array::{
    Array, ArrayRef, BooleanArray, Float64Array, Int64Array, RecordBatch,
};
use datafusion::arrow::compute::{CastOptions, cast_with_options};
use datafusion::arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use serde::{Deserialize, Deserializer, Serialize};

use crate::engine::StatementResult;
use crate::error::{EngineError, ErrorCode, Result};

pub const DEFAULT_SEASON_LENGTH: i64 = 7;
pub const MIN_SEASON_LENGTH: i64 = 2;
pub const MAX_SEASON_LENGTH: i64 = 64;
pub const MIN_POINTS: usize = 16;
pub const MAX_POINTS: usize = 4096;
pub const MIN_PERIODS: i64 = 1;
pub const MAX_PERIODS: i64 = 120;
/// 新しく学習する時系列モデルが保存する将来の点数。
pub const HORIZON: usize = 120;
/// 既存の v1 成果物が保存する将来の点数。読み込みと推論だけを互換維持する。
pub const LEGACY_HORIZON: usize = 64;
pub const MAX_ARTIFACT_BYTES: usize = 32768;
const ARTIFACT_FORMAT_V1: &str = "shirokuma-ml-timeseries-v1";
const ARTIFACT_FORMAT_V2: &str = "shirokuma-ml-timeseries-v2";
const CONFIDENCE_LEVEL: f64 = 0.95;
/// 両側 95% 標準正規分位点。名目 95% 区間の係数として使う。
const NORMAL_95_Z: f64 = 1.959_963_984_540_054;

/// エンジンの ML 文の準備結果。
#[derive(Debug)]
pub enum MlOutcome {
    /// 学習済みの成果物（生バイト列）と、実行した SELECT の結果（監査プロフィール用）。
    Train {
        artifact: Vec<u8>,
        select: StatementResult,
    },
    /// 推論結果の Arrow の表。
    Result(StatementResult),
}

pub(crate) fn invalid_ml(message: impl Into<String>) -> EngineError {
    EngineError::new(ErrorCode::InvalidParameterValue, message)
}

pub(crate) fn invalid_artifact() -> EngineError {
    invalid_ml("The ML model artifact is invalid.")
}

pub(crate) fn resource_limit(message: impl Into<String>) -> EngineError {
    EngineError::new(ErrorCode::ResourceLimitExceeded, message)
}

/// 内部の `/v1/statements` の `ml` フィールド。
#[derive(Clone, Debug, PartialEq)]
pub enum MlAction {
    Train {
        season_length: i64,
    },
    Forecast {
        /// 標準 base64 の成果物。
        artifact: String,
        periods: i64,
    },
    Anomaly {
        /// 標準 base64 の成果物。
        artifact: String,
        timestamp: i64,
        value: f64,
    },
    TrainClassification,
    Classification {
        /// 標準 base64 の成果物。
        artifact: String,
        features: Vec<f64>,
    },
}

impl MlAction {
    /// 内部 JSON の `ml` を厳格に解釈する。数値の範囲などは [`Self::validate`] で検査する。
    pub fn from_value(value: serde_json::Value) -> Result<Self> {
        let map = value
            .as_object()
            .ok_or_else(|| invalid_ml("The ml field must be a JSON object."))?;
        let action = map
            .get("action")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| invalid_ml("The ml.action field must be a string."))?;
        match action {
            "train" => {
                only_keys(map, &["action", "season_length"])?;
                let season_length = match map.get("season_length") {
                    None => DEFAULT_SEASON_LENGTH,
                    Some(value) => json_i64(value, "season_length")?,
                };
                Ok(MlAction::Train { season_length })
            }
            "forecast" => {
                only_keys(map, &["action", "artifact", "periods"])?;
                let artifact = map
                    .get("artifact")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| invalid_ml("The ml.artifact field must be a string."))?
                    .to_string();
                let periods = map
                    .get("periods")
                    .ok_or_else(|| invalid_ml("The ml.periods field is required."))
                    .and_then(|value| json_i64(value, "periods"))?;
                Ok(MlAction::Forecast { artifact, periods })
            }
            "anomaly" => {
                only_keys(map, &["action", "artifact", "timestamp", "value"])?;
                let artifact = map
                    .get("artifact")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| invalid_ml("The ml.artifact field must be a string."))?
                    .to_string();
                let timestamp = map
                    .get("timestamp")
                    .ok_or_else(|| invalid_ml("The ml.timestamp field is required."))
                    .and_then(json_timestamp)?;
                let value = map
                    .get("value")
                    .ok_or_else(|| invalid_ml("The ml.value field is required."))?
                    .as_f64()
                    .ok_or_else(|| invalid_ml("The ml.value field must be a number."))?;
                Ok(MlAction::Anomaly {
                    artifact,
                    timestamp,
                    value,
                })
            }
            "train_classification" => {
                only_keys(map, &["action"])?;
                Ok(MlAction::TrainClassification)
            }
            "classification" => {
                only_keys(map, &["action", "artifact", "features"])?;
                let artifact = map
                    .get("artifact")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| invalid_ml("The ml.artifact field must be a string."))?
                    .to_string();
                let values = map
                    .get("features")
                    .ok_or_else(|| invalid_ml("The ml.features field is required."))?
                    .as_array()
                    .ok_or_else(|| {
                        invalid_ml("The ml.features field must be an array of numbers.")
                    })?;
                let mut features = Vec::with_capacity(values.len());
                for value in values {
                    let number = value.as_f64().ok_or_else(|| {
                        invalid_ml("The ml.features field must contain only numbers.")
                    })?;
                    features.push(number);
                }
                Ok(MlAction::Classification { artifact, features })
            }
            _ => Err(invalid_ml(
                "The ml.action field must be train, forecast, anomaly, train_classification, or classification.",
            )),
        }
    }

    pub fn validate(&self) -> Result<()> {
        match self {
            MlAction::Train { season_length } => {
                if !(MIN_SEASON_LENGTH..=MAX_SEASON_LENGTH).contains(season_length) {
                    return Err(invalid_ml(format!(
                        "season_length must be an integer between {MIN_SEASON_LENGTH} and {MAX_SEASON_LENGTH}."
                    )));
                }
            }
            MlAction::Forecast { periods, .. } => {
                if !(MIN_PERIODS..=MAX_PERIODS).contains(periods) {
                    return Err(invalid_ml(format!(
                        "periods must be an integer between {MIN_PERIODS} and {MAX_PERIODS}."
                    )));
                }
            }
            MlAction::Anomaly { value, .. } => {
                if !value.is_finite() {
                    return Err(EngineError::new(
                        ErrorCode::NumericValueOutOfRange,
                        "The ML anomaly value must be finite.",
                    ));
                }
            }
            MlAction::TrainClassification => {}
            MlAction::Classification { features, .. } => {
                if !(classification::MIN_FEATURES..=classification::MAX_FEATURES)
                    .contains(&features.len())
                {
                    return Err(invalid_ml(format!(
                        "features must contain between {} and {} numbers.",
                        classification::MIN_FEATURES,
                        classification::MAX_FEATURES
                    )));
                }
                if features.iter().any(|value| !value.is_finite()) {
                    return Err(EngineError::new(
                        ErrorCode::NumericValueOutOfRange,
                        "The ML classification features must be finite.",
                    ));
                }
            }
        }
        Ok(())
    }
}

impl<'de> Deserialize<'de> for MlAction {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        MlAction::from_value(value).map_err(serde::de::Error::custom)
    }
}

fn only_keys(map: &serde_json::Map<String, serde_json::Value>, allowed: &[&str]) -> Result<()> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(invalid_ml(format!("Unknown ml field: {key}.")));
        }
    }
    Ok(())
}

fn json_i64(value: &serde_json::Value, field: &str) -> Result<i64> {
    value
        .as_i64()
        .ok_or_else(|| invalid_ml(format!("The ml.{field} field must be an integer.")))
}

fn json_timestamp(value: &serde_json::Value) -> Result<i64> {
    match value {
        serde_json::Value::String(text) => parse_i64_text(text)
            .ok_or_else(|| invalid_ml("The ml.timestamp field must be a signed 64-bit integer.")),
        serde_json::Value::Number(number) => number
            .as_i64()
            .ok_or_else(|| invalid_ml("The ml.timestamp field must be a signed 64-bit integer.")),
        _ => Err(invalid_ml(
            "The ml.timestamp field must be a signed 64-bit integer.",
        )),
    }
}

fn parse_i64_text(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let digits = bytes.strip_prefix(b"-").unwrap_or(bytes);
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    text.parse::<i64>().ok()
}

/// 成果物へ入れる、固定した表の版。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArtifactPin {
    pub name: String,
    pub table_uuid: String,
    pub snapshot_id: Option<i64>,
    pub schema_id: i32,
}

/// 成果物へ入れる、ポリシーのマッピング表の固定版。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArtifactMappingPin {
    pub namespace: String,
    pub table: String,
    pub table_uuid: String,
    pub snapshot_id: Option<i64>,
    pub schema_id: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Artifact {
    format: String,
    version: u32,
    season_length: u32,
    last_timestamp: i64,
    step: i64,
    forecast: Vec<f64>,
    lower: Vec<f64>,
    upper: Vec<f64>,
    pinned: Vec<ArtifactPin>,
    mapping_pins: Vec<ArtifactMappingPin>,
}

impl Artifact {
    /// 成果物の形式と版の組を厳格に対応させ、その成果物が保存する将来点数を返す。
    /// v1 は 64 点のまま変更せず読み込み、新規学習の v2 は 120 点を保存する。
    fn horizon(&self) -> Result<usize> {
        match (self.format.as_str(), self.version) {
            (ARTIFACT_FORMAT_V1, 1) => Ok(LEGACY_HORIZON),
            (ARTIFACT_FORMAT_V2, 2) => Ok(HORIZON),
            _ => Err(invalid_artifact()),
        }
    }

    fn validate(&self) -> Result<()> {
        let horizon = self.horizon()?;
        if !(MIN_SEASON_LENGTH as u32..=MAX_SEASON_LENGTH as u32).contains(&self.season_length) {
            return Err(invalid_artifact());
        }
        if self.step <= 0 || self.pinned.is_empty() {
            return Err(invalid_artifact());
        }
        if self.forecast.len() != horizon
            || self.lower.len() != horizon
            || self.upper.len() != horizon
        {
            return Err(invalid_artifact());
        }
        for index in 0..horizon {
            let point = self.forecast[index];
            let lower = self.lower[index];
            let upper = self.upper[index];
            if !point.is_finite() || !lower.is_finite() || !upper.is_finite() || lower > upper {
                return Err(invalid_artifact());
            }
        }
        for pinned in &self.pinned {
            if pinned.table_uuid.is_empty() {
                return Err(invalid_artifact());
            }
        }
        for pinned in &self.mapping_pins {
            if pinned.namespace.is_empty()
                || pinned.table.is_empty()
                || pinned.table_uuid.is_empty()
            {
                return Err(invalid_artifact());
            }
        }
        for k in 1..=horizon {
            self.future_timestamp(k).map_err(|_| invalid_artifact())?;
        }
        Ok(())
    }

    fn future_timestamp(&self, step_index: usize) -> Result<i64> {
        let horizon = self.horizon()?;
        if step_index == 0 || step_index > horizon {
            return Err(invalid_artifact());
        }
        let offset = self
            .step
            .checked_mul(i64::try_from(step_index).map_err(|_| invalid_artifact())?)
            .ok_or_else(invalid_artifact)?;
        self.last_timestamp
            .checked_add(offset)
            .ok_or_else(invalid_artifact)
    }
}

#[derive(Debug)]
pub(crate) struct Series {
    pub(crate) times: Vec<i64>,
    pub(crate) values: Vec<f64>,
}

pub(crate) fn is_integer_time_type(data_type: &DataType) -> bool {
    data_type.is_integer()
        || matches!(
            data_type,
            DataType::Decimal32(_, 0)
                | DataType::Decimal64(_, 0)
                | DataType::Decimal128(_, 0)
                | DataType::Decimal256(_, 0)
        )
}

/// 認可済み SELECT の結果から、時刻順・等間隔・重複なし・欠損なし・有限の系列を取り出す。
pub(crate) fn extract_series(result: &StatementResult) -> Result<Series> {
    if result.schema.fields().len() != 2 {
        return Err(invalid_ml(
            "ML input must select exactly two columns: time and value.",
        ));
    }
    let mut total = 0usize;
    for batch in &result.batches {
        total = total.saturating_add(batch.num_rows());
        if total > MAX_POINTS {
            return Err(resource_limit(format!(
                "ML input exceeds the maximum of {MAX_POINTS} rows."
            )));
        }
    }
    if total == 0 {
        return Err(invalid_ml("ML input requires at least one row."));
    }
    let mut rows = Vec::with_capacity(total);
    for batch in &result.batches {
        if batch.num_columns() != 2 {
            return Err(invalid_ml(
                "ML input must select exactly two columns: time and value.",
            ));
        }
        let times = batch.column(0);
        let values = batch.column(1);
        if times.null_count() > 0 || values.null_count() > 0 {
            return Err(invalid_ml("ML input cannot contain NULL values."));
        }
        if !is_integer_time_type(times.data_type()) {
            return Err(EngineError::new(
                ErrorCode::InvalidValueForType,
                "The ML time column must be an integer.",
            ));
        }
        if !values.data_type().is_numeric() {
            return Err(EngineError::new(
                ErrorCode::InvalidValueForType,
                "The ML value column must be numeric.",
            ));
        }
        let times =
            cast_with_options(times, &DataType::Int64, &CastOptions::default()).map_err(|_| {
                EngineError::new(
                    ErrorCode::InvalidValueForType,
                    "The ML time column must contain signed 64-bit integers.",
                )
            })?;
        if times.null_count() > 0 {
            return Err(EngineError::new(
                ErrorCode::NumericValueOutOfRange,
                "The ML time column contains a value outside the signed 64-bit range.",
            ));
        }
        let values = cast_with_options(values, &DataType::Float64, &CastOptions::default())
            .map_err(|_| {
                EngineError::new(
                    ErrorCode::InvalidValueForType,
                    "The ML value column must be numeric.",
                )
            })?;
        if values.null_count() > 0 {
            return Err(EngineError::new(
                ErrorCode::NumericValueOutOfRange,
                "The ML value column contains a value outside the supported numeric range.",
            ));
        }
        let times = times
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or_else(|| EngineError::internal("invalid ML time array"))?;
        let values = values
            .as_any()
            .downcast_ref::<Float64Array>()
            .ok_or_else(|| EngineError::internal("invalid ML value array"))?;
        for index in 0..batch.num_rows() {
            let value = values.value(index);
            if !value.is_finite() {
                return Err(EngineError::new(
                    ErrorCode::NumericValueOutOfRange,
                    "ML input values must be finite.",
                ));
            }
            rows.push((times.value(index), value));
        }
    }
    rows.sort_unstable_by_key(|(time, _)| *time);
    let mut first_step: Option<i128> = None;
    for pair in rows.windows(2) {
        let delta = i128::from(pair[1].0) - i128::from(pair[0].0);
        if delta == 0 {
            return Err(invalid_ml("ML input timestamps must be unique."));
        }
        let expected = *first_step.get_or_insert(delta);
        if delta != expected {
            return Err(invalid_ml(
                "ML input timestamps must form an evenly spaced grid without gaps.",
            ));
        }
    }
    if let Some(step) = first_step
        && (step <= 0 || step > i128::from(i64::MAX))
    {
        return Err(EngineError::new(
            ErrorCode::NumericValueOutOfRange,
            "The ML input time interval is out of range.",
        ));
    }
    let (times, values) = rows.into_iter().unzip();
    Ok(Series { times, values })
}

pub(crate) fn current_versions(
    result: &StatementResult,
) -> (Vec<ArtifactPin>, Vec<ArtifactMappingPin>) {
    let mut pinned: Vec<ArtifactPin> = result
        .pinned
        .iter()
        .map(|(name, version)| ArtifactPin {
            name: name.clone(),
            table_uuid: version.table_uuid.clone(),
            snapshot_id: version.snapshot_id,
            schema_id: version.schema_id,
        })
        .collect();
    pinned.sort();
    let mut mapping_pins: Vec<ArtifactMappingPin> = result
        .mapping_pins
        .iter()
        .map(|pin| ArtifactMappingPin {
            namespace: pin.namespace.clone(),
            table: pin.table.clone(),
            table_uuid: pin.version.table_uuid.clone(),
            snapshot_id: pin.version.snapshot_id,
            schema_id: pin.version.schema_id,
        })
        .collect();
    mapping_pins.sort();
    (pinned, mapping_pins)
}

pub(crate) fn versions_match(
    pinned: &[ArtifactPin],
    mapping_pins: &[ArtifactMappingPin],
    result: &StatementResult,
) -> Result<()> {
    let (current_pinned, current_mapping_pins) = current_versions(result);
    if current_pinned.as_slice() != pinned || current_mapping_pins.as_slice() != mapping_pins {
        return Err(EngineError::new(
            ErrorCode::ObjectNotFound,
            "The ML model input or mapping table no longer matches its trained version.",
        ));
    }
    Ok(())
}

pub(crate) fn ensure_versions_match(artifact: &Artifact, result: &StatementResult) -> Result<()> {
    versions_match(&artifact.pinned, &artifact.mapping_pins, result)
}

pub(crate) fn overflow(message: impl Into<String>) -> EngineError {
    EngineError::new(ErrorCode::NumericValueOutOfRange, message)
}

fn validate_values(values: &[f64]) -> Result<()> {
    if values.iter().any(|value| !value.is_finite()) {
        return Err(overflow("ML input values must be finite."));
    }
    if values.iter().any(|value| !(*value as f32).is_finite()) {
        return Err(overflow(
            "The ML input value is outside the supported numeric range.",
        ));
    }
    Ok(())
}

/// 季節差分の平均を除去した分散から雑音標準偏差を推定する。
///
/// 季節差分 `y[t] - y[t-p]` の平均を除くことで、一定の線形トレンドに由来する
/// 増分（傾き × 周期）を雑音に数えない。差分の有効点数が 2 未満なら推定不能として
/// 0 を返し、平均と二乗偏差は Welford 法で逐次更新して大きな値でも桁落ちを避ける。
/// 学習データだけを使い、将来の値は参照しない。差分数 m の標本分散を 1/2 して
/// 雑音分散を推定する（分母は `2 * (m - 1)`）。
fn seasonal_difference_noise(values: &[f64], season_length: usize) -> Result<f64> {
    if values.iter().any(|value| !value.is_finite()) {
        return Err(overflow("The ML seasonal difference input must be finite."));
    }
    if season_length == 0 || values.len() <= season_length + 1 {
        return Ok(0.0);
    }
    let mut count = 0usize;
    let mut mean = 0.0f64;
    let mut sum_centered_squared = 0.0f64;
    for index in season_length..values.len() {
        let difference = values[index] - values[index - season_length];
        if !difference.is_finite() {
            return Err(overflow("The ML seasonal difference overflowed."));
        }
        count += 1;
        let delta = difference - mean;
        if !delta.is_finite() {
            return Err(overflow("The ML seasonal difference overflowed."));
        }
        mean += delta / count as f64;
        if !mean.is_finite() {
            return Err(overflow("The ML seasonal difference overflowed."));
        }
        let delta2 = difference - mean;
        if !delta2.is_finite() {
            return Err(overflow("The ML seasonal difference overflowed."));
        }
        let term = delta * delta2;
        if !term.is_finite() {
            return Err(overflow("The ML seasonal difference overflowed."));
        }
        sum_centered_squared += term;
        if !sum_centered_squared.is_finite() || sum_centered_squared < 0.0 {
            return Err(overflow("The ML seasonal difference is invalid."));
        }
    }
    if count < 2 {
        return Ok(0.0);
    }
    let variance = sum_centered_squared / (2.0 * (count - 1) as f64);
    if !variance.is_finite() || variance < 0.0 {
        return Err(overflow("The ML seasonal difference is invalid."));
    }
    let sigma = variance.sqrt();
    if !sigma.is_finite() || sigma < 0.0 {
        return Err(overflow("The ML seasonal difference is invalid."));
    }
    Ok(sigma)
}

/// モデルの 95% 予測区間と季節差分から推定した雑音の 95% 幅を保守的に合成する。
///
/// 将来値の誤差を「モデルが推定した予測誤差」と「季節差分から推定した雑音」の
/// 二つの成分として扱い、二乗和の平方根で区間幅を広げる近似である。両者の
/// 独立性は仮定しない。各成分は学習データだけから得ており、名目 95% の係数と
/// 異常判定（区間外かどうか）は変えない。
fn conservative_interval_bounds(
    point: f64,
    lower: f64,
    upper: f64,
    noise_sigma: f64,
) -> Result<(f64, f64)> {
    if !point.is_finite() {
        return Err(overflow("The ML model produced a non-finite forecast."));
    }
    if !lower.is_finite() {
        return Err(overflow("The ML model produced a non-finite lower bound."));
    }
    if !upper.is_finite() {
        return Err(overflow("The ML model produced a non-finite upper bound."));
    }
    if lower > upper {
        return Err(invalid_ml(
            "The time series model produced an invalid prediction interval.",
        ));
    }
    if !noise_sigma.is_finite() || noise_sigma < 0.0 {
        return Err(overflow("The ML seasonal difference is invalid."));
    }
    let noise_half_width = NORMAL_95_Z * noise_sigma;
    if !noise_half_width.is_finite() {
        return Err(overflow(
            "The ML model produced a non-finite prediction interval.",
        ));
    }
    let lower_span = (point - lower).max(0.0);
    let upper_span = (upper - point).max(0.0);
    let lower_span = lower_span.hypot(noise_half_width);
    let upper_span = upper_span.hypot(noise_half_width);
    let conservative_lower = lower.min(point - lower_span);
    let conservative_upper = upper.max(point + upper_span);
    if !conservative_lower.is_finite() || !conservative_upper.is_finite() {
        return Err(overflow(
            "The ML model produced a non-finite prediction interval.",
        ));
    }
    if conservative_lower > conservative_upper {
        return Err(invalid_ml(
            "The time series model produced an invalid prediction interval.",
        ));
    }
    Ok((conservative_lower, conservative_upper))
}

fn fit_series(values: &[f64], season_length: usize) -> Result<(Vec<f64>, Vec<f64>, Vec<f64>)> {
    validate_values(values)?;
    // MSTL は内部で f32 に変換するため、大きな定数成分を f64 で除いてから学習し、
    // 予測と区間をすべて同じ定数で逆変換する（数値レンジの拡張や再スケールはしない）。
    let offset = if values.is_empty() {
        0.0
    } else if values.windows(2).all(|pair| pair[0] == pair[1]) {
        values[0]
    } else {
        values.iter().sum::<f64>() / values.len() as f64
    };
    let centered: Vec<f64> = values.iter().map(|value| value - offset).collect();
    validate_values(&centered)?;
    let trend = AutoETS::new(1, "ZZN")
        .map_err(|_| invalid_ml("The ML model configuration is invalid."))?
        .into_trend_model();
    let model = MSTLModel::new(vec![season_length], trend);
    let fitted = model
        .fit(&centered)
        .map_err(|_| invalid_ml("The time series model could not be fitted."))?;
    let forecast = fitted
        .predict(HORIZON, Some(CONFIDENCE_LEVEL))
        .map_err(|_| invalid_ml("The time series model could not be forecast."))?;
    let intervals = forecast.intervals.ok_or_else(|| {
        EngineError::internal("The time series model did not return prediction intervals.")
    })?;
    if forecast.point.len() != HORIZON
        || intervals.lower.len() != HORIZON
        || intervals.upper.len() != HORIZON
    {
        return Err(EngineError::internal(
            "The time series model returned an unexpected forecast length.",
        ));
    }
    let noise_sigma = seasonal_difference_noise(&centered, season_length)?;
    let mut point = Vec::with_capacity(HORIZON);
    let mut lower = Vec::with_capacity(HORIZON);
    let mut upper = Vec::with_capacity(HORIZON);
    for index in 0..HORIZON {
        let center = forecast.point[index];
        let (conservative_lower, conservative_upper) = conservative_interval_bounds(
            center,
            intervals.lower[index],
            intervals.upper[index],
            noise_sigma,
        )?;
        point.push(center + offset);
        lower.push(conservative_lower + offset);
        upper.push(conservative_upper + offset);
    }
    for (label, values) in [
        ("forecast", &point),
        ("lower bound", &lower),
        ("upper bound", &upper),
    ] {
        if values.iter().any(|value| !value.is_finite()) {
            return Err(overflow(format!(
                "The ML model produced a non-finite {label}."
            )));
        }
    }
    for index in 0..HORIZON {
        if lower[index] > upper[index] {
            return Err(invalid_ml(
                "The time series model produced an invalid prediction interval.",
            ));
        }
    }
    Ok((point, lower, upper))
}

pub(crate) fn train_artifact(
    series: Series,
    season_length: usize,
    pinned: Vec<ArtifactPin>,
    mapping_pins: Vec<ArtifactMappingPin>,
) -> Result<Vec<u8>> {
    if !(MIN_SEASON_LENGTH as usize..=MAX_SEASON_LENGTH as usize).contains(&season_length) {
        return Err(invalid_ml(format!(
            "season_length must be an integer between {MIN_SEASON_LENGTH} and {MAX_SEASON_LENGTH}."
        )));
    }
    if series.times.len() > MAX_POINTS {
        return Err(resource_limit(format!(
            "ML input exceeds the maximum of {MAX_POINTS} rows."
        )));
    }
    let minimum = MIN_POINTS.max(season_length.saturating_mul(4));
    if series.times.len() < minimum {
        return Err(invalid_ml(format!(
            "ML input requires at least {minimum} rows for season_length {season_length}."
        )));
    }
    validate_values(&series.values)?;
    let step = i128::from(series.times[1]) - i128::from(series.times[0]);
    let step =
        i64::try_from(step).map_err(|_| overflow("The ML input time interval is out of range."))?;
    if step <= 0 {
        return Err(invalid_ml("The ML input time interval must be positive."));
    }
    let last_timestamp = *series
        .times
        .last()
        .ok_or_else(|| EngineError::internal("missing ML timestamp"))?;
    for k in 1..=HORIZON {
        let offset = step
            .checked_mul(i64::try_from(k).map_err(|_| EngineError::internal("step overflow"))?)
            .ok_or_else(|| {
                overflow("The ML future timestamp grid overflows signed 64-bit time.")
            })?;
        last_timestamp.checked_add(offset).ok_or_else(|| {
            overflow("The ML future timestamp grid overflows signed 64-bit time.")
        })?;
    }
    let (forecast, lower, upper) = fit_series(&series.values, season_length)?;
    let artifact = Artifact {
        format: ARTIFACT_FORMAT_V2.to_string(),
        version: 2,
        season_length: u32::try_from(season_length)
            .map_err(|_| EngineError::internal("invalid season length"))?,
        last_timestamp,
        step,
        forecast,
        lower,
        upper,
        pinned,
        mapping_pins,
    };
    artifact.validate()?;
    let bytes = serde_json::to_vec(&artifact)?;
    if bytes.is_empty() || bytes.len() > MAX_ARTIFACT_BYTES {
        return Err(resource_limit(format!(
            "The ML model artifact exceeds the maximum of {MAX_ARTIFACT_BYTES} bytes."
        )));
    }
    Ok(bytes)
}

pub(crate) fn decode_artifact(encoded: &str) -> Result<Artifact> {
    let max_encoded = MAX_ARTIFACT_BYTES.div_ceil(3) * 4;
    if encoded.is_empty() || encoded.len() > max_encoded {
        return Err(invalid_artifact());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| invalid_artifact())?;
    if bytes.is_empty()
        || bytes.len() > MAX_ARTIFACT_BYTES
        || base64::engine::general_purpose::STANDARD.encode(&bytes) != encoded
    {
        return Err(invalid_artifact());
    }
    let artifact: Artifact = serde_json::from_slice(&bytes).map_err(|_| invalid_artifact())?;
    artifact.validate()?;
    Ok(artifact)
}

fn output_schema(with_anomaly: bool) -> SchemaRef {
    let mut fields = vec![
        Field::new("TIMESTAMP", DataType::Int64, false),
        Field::new("FORECAST", DataType::Float64, false),
        Field::new("LOWER_BOUND", DataType::Float64, false),
        Field::new("UPPER_BOUND", DataType::Float64, false),
    ];
    if with_anomaly {
        fields.push(Field::new("IS_ANOMALY", DataType::Boolean, false));
    }
    Arc::new(Schema::new(fields))
}

pub(crate) fn build_forecast_result(
    artifact: &Artifact,
    periods: usize,
    select: &StatementResult,
) -> Result<StatementResult> {
    let horizon = artifact.horizon()?;
    if periods == 0 || periods > horizon {
        return Err(invalid_ml(format!(
            "periods must be an integer between {MIN_PERIODS} and {horizon}."
        )));
    }
    let mut timestamps = Vec::with_capacity(periods);
    for k in 1..=periods {
        timestamps.push(artifact.future_timestamp(k)?);
    }
    let schema = output_schema(false);
    let columns: Vec<ArrayRef> = vec![
        Arc::new(Int64Array::from(timestamps)),
        Arc::new(Float64Array::from(artifact.forecast[..periods].to_vec())),
        Arc::new(Float64Array::from(artifact.lower[..periods].to_vec())),
        Arc::new(Float64Array::from(artifact.upper[..periods].to_vec())),
    ];
    let batch = RecordBatch::try_new(Arc::clone(&schema), columns)?;
    Ok(StatementResult {
        schema,
        batches: vec![batch],
        pinned: select.pinned.clone(),
        mapping_pins: select.mapping_pins.clone(),
        committed_snapshot: None,
        access: select.access.clone(),
    })
}

pub(crate) fn build_anomaly_result(
    artifact: &Artifact,
    timestamp: i64,
    value: f64,
    select: &StatementResult,
) -> Result<StatementResult> {
    if !value.is_finite() {
        return Err(overflow("The ML anomaly value must be finite."));
    }
    let horizon = artifact.horizon()?;
    let mut found = None;
    for k in 1..=horizon {
        if artifact.future_timestamp(k)? == timestamp {
            found = Some(k - 1);
            break;
        }
    }
    let index = found.ok_or_else(|| {
        invalid_ml(format!(
            "The timestamp must be one of the next {horizon} grid points of the ML model."
        ))
    })?;
    let lower = artifact.lower[index];
    let upper = artifact.upper[index];
    let is_anomaly = value < lower || value > upper;
    let schema = output_schema(true);
    let columns: Vec<ArrayRef> = vec![
        Arc::new(Int64Array::from(vec![timestamp])),
        Arc::new(Float64Array::from(vec![artifact.forecast[index]])),
        Arc::new(Float64Array::from(vec![lower])),
        Arc::new(Float64Array::from(vec![upper])),
        Arc::new(BooleanArray::from(vec![is_anomaly])),
    ];
    let batch = RecordBatch::try_new(Arc::clone(&schema), columns)?;
    Ok(StatementResult {
        schema,
        batches: vec![batch],
        pinned: select.pinned.clone(),
        mapping_pins: select.mapping_pins.clone(),
        committed_snapshot: None,
        access: select.access.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{MappingPin, StatementResult};
    use crate::pinned::PinnedVersion;
    use datafusion::arrow::array::Decimal128Array;

    fn result(times: &[i64], values: &[f64]) -> StatementResult {
        let schema = Arc::new(Schema::new(vec![
            Field::new("TS", DataType::Int64, true),
            Field::new("Y", DataType::Float64, true),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(times.to_vec())),
                Arc::new(Float64Array::from(values.to_vec())),
            ],
        )
        .unwrap();
        StatementResult {
            schema,
            batches: vec![batch],
            pinned: Vec::new(),
            mapping_pins: Vec::new(),
            committed_snapshot: None,
            access: None,
        }
    }

    fn pinned(name: &str, snapshot: i64) -> (String, PinnedVersion) {
        (
            name.to_string(),
            PinnedVersion {
                table_uuid: format!("uuid-{name}"),
                snapshot_id: Some(snapshot),
                schema_id: 1,
            },
        )
    }

    fn mapping(name: &str, snapshot: i64) -> MappingPin {
        MappingPin {
            namespace: "NS".into(),
            table: name.into(),
            version: PinnedVersion {
                table_uuid: format!("uuid-{name}"),
                snapshot_id: Some(snapshot),
                schema_id: 1,
            },
        }
    }

    fn artifact_with_versions(
        pinned: Vec<ArtifactPin>,
        mapping_pins: Vec<ArtifactMappingPin>,
    ) -> Artifact {
        Artifact {
            format: ARTIFACT_FORMAT_V2.to_string(),
            version: 2,
            season_length: 7,
            last_timestamp: 10,
            step: 1,
            forecast: vec![5.0; HORIZON],
            lower: vec![4.0; HORIZON],
            upper: vec![6.0; HORIZON],
            pinned,
            mapping_pins,
        }
    }

    fn legacy_artifact_with_versions(
        pinned: Vec<ArtifactPin>,
        mapping_pins: Vec<ArtifactMappingPin>,
    ) -> Artifact {
        Artifact {
            format: ARTIFACT_FORMAT_V1.to_string(),
            version: 1,
            season_length: 7,
            last_timestamp: 10,
            step: 1,
            forecast: vec![5.0; LEGACY_HORIZON],
            lower: vec![4.0; LEGACY_HORIZON],
            upper: vec![6.0; LEGACY_HORIZON],
            pinned,
            mapping_pins,
        }
    }

    fn pin(name: &str) -> ArtifactPin {
        ArtifactPin {
            name: name.into(),
            table_uuid: "uuid".into(),
            snapshot_id: Some(1),
            schema_id: 0,
        }
    }

    fn encode_artifact(artifact: &Artifact) -> String {
        base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(artifact).unwrap())
    }

    fn synthetic(length: usize, period: usize) -> Vec<f64> {
        (0..length)
            .map(|index| {
                let phase = (index % period) as f64 / period as f64;
                let seasonal = 100.0
                    + 25.0 * (2.0 * std::f64::consts::PI * phase).sin()
                    + 10.0 * (4.0 * std::f64::consts::PI * phase).cos();
                let noise = ((((index * 37 + 11) % 17) as f64 - 8.0) / 10.0) * 0.8;
                ((seasonal + noise) * 1000.0).round() / 1000.0
            })
            .collect()
    }

    #[test]
    fn ml_action_parses_and_validates_boundaries() {
        let train = MlAction::from_value(serde_json::json!({"action": "train"})).unwrap();
        assert_eq!(
            train,
            MlAction::Train {
                season_length: DEFAULT_SEASON_LENGTH
            }
        );
        for season in [2, 7, 64] {
            let action = MlAction::from_value(
                serde_json::json!({"action": "train", "season_length": season}),
            )
            .unwrap();
            assert_eq!(
                action,
                MlAction::Train {
                    season_length: season
                }
            );
            action.validate().unwrap();
        }
        for season in [-1, 0, 1, 65, 100] {
            let action = MlAction::from_value(
                serde_json::json!({"action": "train", "season_length": season}),
            )
            .unwrap();
            assert_eq!(
                action.validate().unwrap_err().code,
                ErrorCode::InvalidParameterValue
            );
        }
        for periods in [1, 14, 64, 120] {
            let action = MlAction::from_value(serde_json::json!({
                "action": "forecast", "artifact": "e30=", "periods": periods
            }))
            .unwrap();
            action.validate().unwrap();
        }
        for periods in [-1, 0, 121] {
            let action = MlAction::from_value(serde_json::json!({
                "action": "forecast", "artifact": "e30=", "periods": periods
            }))
            .unwrap();
            assert_eq!(
                action.validate().unwrap_err().code,
                ErrorCode::InvalidParameterValue
            );
        }
        let anomaly = MlAction::from_value(serde_json::json!({
            "action": "anomaly", "artifact": "e30=", "timestamp": "9223372036854775807", "value": 1.5
        }))
        .unwrap();
        assert_eq!(
            anomaly,
            MlAction::Anomaly {
                artifact: "e30=".into(),
                timestamp: i64::MAX,
                value: 1.5
            }
        );
        assert_eq!(
            MlAction::from_value(serde_json::json!({
                "action": "anomaly", "artifact": "e30=", "timestamp": "9223372036854775808", "value": 1.5
            }))
            .unwrap_err()
            .code,
            ErrorCode::InvalidParameterValue
        );
        for timestamp in [
            serde_json::json!("12.5"),
            serde_json::json!(1.5),
            serde_json::json!(true),
        ] {
            assert!(
                MlAction::from_value(serde_json::json!({
                    "action": "anomaly", "artifact": "e30=", "timestamp": timestamp, "value": 1.5
                }))
                .is_err()
            );
        }
        for bad in [
            serde_json::json!({"action": "unknown"}),
            serde_json::json!({"action": "train", "extra": 1}),
            serde_json::json!({"action": "forecast", "artifact": "e30="}),
            serde_json::json!({"action": "forecast", "artifact": "e30=", "periods": "14"}),
            serde_json::json!({"action": "anomaly", "artifact": "e30=", "timestamp": "1"}),
            serde_json::json!({"action": "anomaly", "artifact": "e30=", "timestamp": "1", "value": "x"}),
            serde_json::json!([]),
        ] {
            assert!(
                MlAction::from_value(bad.clone()).is_err(),
                "unexpectedly accepted {bad}"
            );
        }
        assert!(
            serde_json::from_str::<MlAction>(r#"{"action":"train","season_length":7}"#).is_ok()
        );
    }

    #[test]
    fn ml_query_shape_requires_one_direct_table_select_with_limit_4097() {
        for sql in [
            r#"SELECT "TS", "Y" FROM "DB"."S"."T" LIMIT 4097"#,
            "SELECT TS, Y FROM DB.S.T LIMIT 4097",
            "SELECT t.TS, t.Y FROM DB.S.T AS t ORDER BY t.TS LIMIT 4097",
            "SELECT TS AS T, Y AS V FROM DB.S.T LIMIT 4097",
        ] {
            crate::engine::validate_ml_query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        for sql in [
            "SELECT TS, Y FROM DB.S.T",
            "SELECT TS, Y FROM DB.S.T LIMIT 4096",
            "SELECT TS, Y FROM DB.S.T LIMIT 4098",
            "SELECT TS, Y FROM DB.S.T LIMIT 4097 OFFSET 1",
            "SELECT TS, Y FROM DB.S.T LIMIT 4097 LIMIT BY TS",
            "SELECT TS + 1, Y FROM DB.S.T LIMIT 4097",
            "SELECT TS, Y FROM DB.S.T WHERE Y > 0 LIMIT 4097",
            "SELECT TS, Y FROM DB.S.T GROUP BY TS, Y LIMIT 4097",
            "SELECT DISTINCT TS, Y FROM DB.S.T LIMIT 4097",
            "SELECT TS FROM DB.S.T LIMIT 4097",
            "SELECT TS, Y, TS FROM DB.S.T LIMIT 4097",
            "SELECT * FROM DB.S.T LIMIT 4097",
            "SELECT TS, Y FROM T LIMIT 4097",
            "SELECT TS, Y FROM S.T LIMIT 4097",
            "SELECT TS, Y FROM DB.S.T AS a JOIN DB.S.U AS b ON a.TS = b.TS LIMIT 4097",
            "SELECT TS, Y FROM (SELECT TS, Y FROM DB.S.T) AS x LIMIT 4097",
            "WITH x AS (SELECT TS, Y FROM DB.S.T) SELECT TS, Y FROM x LIMIT 4097",
            "SELECT TS, Y FROM DB.S.T UNION SELECT TS, Y FROM DB.S.U LIMIT 4097",
            "SELECT TS, Y FROM DB.S.T AT (OFFSET => 0) LIMIT 4097",
            "INSERT INTO DB.S.T VALUES (1, 2)",
            "UPDATE DB.S.T SET Y = 1",
            "DELETE FROM DB.S.T",
            "SELECT TS, Y FROM DB.S.T LIMIT 4097; SELECT 1",
        ] {
            assert!(
                crate::engine::validate_ml_query(sql).is_err(),
                "unexpectedly accepted {sql}"
            );
        }
    }

    #[test]
    fn ml_artifact_decode_rejects_invalid_sizes_and_contents() {
        let oversized =
            base64::engine::general_purpose::STANDARD.encode(vec![b'x'; MAX_ARTIFACT_BYTES + 1]);
        for encoded in ["", "%%%", "AAAA", "e30", oversized.as_str()] {
            assert_eq!(
                decode_artifact(encoded).unwrap_err().code,
                ErrorCode::InvalidParameterValue
            );
        }
        let mut artifact = artifact_with_versions(
            vec![ArtifactPin {
                name: "DB.S.T".into(),
                table_uuid: "uuid".into(),
                snapshot_id: Some(1),
                schema_id: 0,
            }],
            vec![],
        );
        artifact.upper[3] = f64::INFINITY;
        let encoded = base64::engine::general_purpose::STANDARD
            .encode(serde_json::to_vec(&artifact).unwrap());
        assert_eq!(
            decode_artifact(&encoded).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );

        let mut artifact = artifact_with_versions(
            vec![ArtifactPin {
                name: "DB.S.T".into(),
                table_uuid: "uuid".into(),
                snapshot_id: Some(1),
                schema_id: 0,
            }],
            vec![],
        );
        artifact.lower[0] = 7.0;
        artifact.upper[0] = 6.0;
        let encoded = base64::engine::general_purpose::STANDARD
            .encode(serde_json::to_vec(&artifact).unwrap());
        assert_eq!(
            decode_artifact(&encoded).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );

        let mut artifact = artifact_with_versions(
            vec![ArtifactPin {
                name: "DB.S.T".into(),
                table_uuid: "uuid".into(),
                snapshot_id: Some(1),
                schema_id: 0,
            }],
            vec![],
        );
        artifact.last_timestamp = i64::MAX;
        let encoded = base64::engine::general_purpose::STANDARD
            .encode(serde_json::to_vec(&artifact).unwrap());
        assert_eq!(
            decode_artifact(&encoded).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );
    }

    #[test]
    fn ml_artifact_v1_stays_64_and_v2_is_strictly_120() {
        let select = result(&[1, 2, 3], &[1.0, 2.0, 3.0]);

        let legacy = legacy_artifact_with_versions(vec![pin("DB.S.T")], vec![]);
        legacy.validate().unwrap();
        let decoded_legacy = decode_artifact(&encode_artifact(&legacy)).unwrap();
        assert_eq!(decoded_legacy.format, ARTIFACT_FORMAT_V1);
        assert_eq!(decoded_legacy.version, 1);
        assert_eq!(decoded_legacy.horizon().unwrap(), LEGACY_HORIZON);
        assert_eq!(decoded_legacy.forecast.len(), LEGACY_HORIZON);
        let legacy_full = build_forecast_result(&decoded_legacy, LEGACY_HORIZON, &select).unwrap();
        assert_eq!(legacy_full.batches[0].num_rows(), LEGACY_HORIZON);
        let legacy_timestamps = legacy_full.batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(
            legacy_timestamps.value(LEGACY_HORIZON - 1),
            10 + LEGACY_HORIZON as i64
        );
        for periods in [0, LEGACY_HORIZON + 1, HORIZON] {
            assert_eq!(
                build_forecast_result(&decoded_legacy, periods, &select)
                    .unwrap_err()
                    .code,
                ErrorCode::InvalidParameterValue,
                "legacy periods {periods}"
            );
        }
        for value in [4.0, 6.0] {
            let result = build_anomaly_result(&decoded_legacy, 74, value, &select).unwrap();
            assert!(
                !result.batches[0]
                    .column(4)
                    .as_any()
                    .downcast_ref::<BooleanArray>()
                    .unwrap()
                    .value(0)
            );
        }
        assert!(
            build_anomaly_result(&decoded_legacy, 75, 5.0, &select)
                .unwrap_err()
                .code
                == ErrorCode::InvalidParameterValue
        );

        let current = artifact_with_versions(vec![pin("DB.S.T")], vec![]);
        current.validate().unwrap();
        let decoded_current = decode_artifact(&encode_artifact(&current)).unwrap();
        assert_eq!(decoded_current.format, ARTIFACT_FORMAT_V2);
        assert_eq!(decoded_current.version, 2);
        assert_eq!(decoded_current.horizon().unwrap(), HORIZON);
        assert_eq!(decoded_current.forecast.len(), HORIZON);
        assert!(build_forecast_result(&decoded_current, 65, &select).is_ok());
        let current_full = build_forecast_result(&decoded_current, HORIZON, &select).unwrap();
        assert_eq!(current_full.batches[0].num_rows(), HORIZON);
        let current_timestamps = current_full.batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(current_timestamps.value(HORIZON - 1), 10 + HORIZON as i64);
        for periods in [0, HORIZON + 1] {
            assert_eq!(
                build_forecast_result(&decoded_current, periods, &select)
                    .unwrap_err()
                    .code,
                ErrorCode::InvalidParameterValue,
                "current periods {periods}"
            );
        }
        assert!(build_anomaly_result(&decoded_current, 10 + HORIZON as i64, 5.0, &select).is_ok());
        assert!(
            build_anomaly_result(&decoded_current, 10 + HORIZON as i64 + 1, 5.0, &select)
                .unwrap_err()
                .code
                == ErrorCode::InvalidParameterValue
        );

        let invalid = |mutate: &dyn Fn(&mut Artifact)| {
            let mut artifact = current.clone();
            mutate(&mut artifact);
            let encoded = encode_artifact(&artifact);
            assert_eq!(
                decode_artifact(&encoded).unwrap_err().code,
                ErrorCode::InvalidParameterValue
            );
        };
        invalid(&|artifact| artifact.format = ARTIFACT_FORMAT_V1.to_string());
        invalid(&|artifact| artifact.version = 1);
        invalid(&|artifact| artifact.format = "shirokuma-ml-timeseries-v3".into());
        invalid(&|artifact| artifact.version = 3);
        invalid(&|artifact| artifact.season_length = 1);
        invalid(&|artifact| artifact.season_length = 65);
        invalid(&|artifact| {
            artifact.forecast.pop();
        });
        invalid(&|artifact| {
            artifact.lower.truncate(LEGACY_HORIZON);
        });
        invalid(&|artifact| artifact.upper.push(6.0));
        invalid(&|artifact| {
            artifact.forecast = vec![5.0; LEGACY_HORIZON];
            artifact.lower = vec![4.0; LEGACY_HORIZON];
            artifact.upper = vec![6.0; LEGACY_HORIZON];
        });

        let mut legacy_v2 = legacy.clone();
        legacy_v2.version = 2;
        assert_eq!(
            decode_artifact(&encode_artifact(&legacy_v2))
                .unwrap_err()
                .code,
            ErrorCode::InvalidParameterValue
        );
        let mut legacy_long = legacy.clone();
        legacy_long.forecast = vec![5.0; HORIZON];
        legacy_long.lower = vec![4.0; HORIZON];
        legacy_long.upper = vec![6.0; HORIZON];
        assert_eq!(
            decode_artifact(&encode_artifact(&legacy_long))
                .unwrap_err()
                .code,
            ErrorCode::InvalidParameterValue
        );
        let mut legacy_bad_format = legacy.clone();
        legacy_bad_format.format = ARTIFACT_FORMAT_V2.to_string();
        assert_eq!(
            decode_artifact(&encode_artifact(&legacy_bad_format))
                .unwrap_err()
                .code,
            ErrorCode::InvalidParameterValue
        );

        for mut value in [
            serde_json::to_value(&legacy).unwrap(),
            serde_json::to_value(&current).unwrap(),
        ] {
            value
                .as_object_mut()
                .unwrap()
                .insert("extra".into(), serde_json::json!(1));
            let encoded = base64::engine::general_purpose::STANDARD
                .encode(serde_json::to_vec(&value).unwrap());
            assert_eq!(
                decode_artifact(&encoded).unwrap_err().code,
                ErrorCode::InvalidParameterValue
            );
        }
    }

    #[test]
    fn ml_timestamp_grid_overflow_covers_120_points_and_legacy_limit() {
        let select = result(&[1, 2, 3], &[1.0, 2.0, 3.0]);
        let last_fits_120 = i64::MAX - HORIZON as i64;
        let mut current = artifact_with_versions(vec![pin("DB.S.T")], vec![]);
        current.last_timestamp = last_fits_120;
        current.step = 1;
        current.validate().unwrap();
        assert_eq!(current.future_timestamp(HORIZON).unwrap(), i64::MAX);
        assert_eq!(
            current.future_timestamp(HORIZON + 1).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );

        let last_overflows_120 = i64::MAX - HORIZON as i64 + 1;
        let mut legacy = legacy_artifact_with_versions(vec![pin("DB.S.T")], vec![]);
        legacy.last_timestamp = last_overflows_120;
        legacy.step = 1;
        legacy.validate().unwrap();
        assert_eq!(
            legacy.future_timestamp(LEGACY_HORIZON).unwrap(),
            i64::MAX - 55
        );
        assert_eq!(
            build_forecast_result(&legacy, LEGACY_HORIZON, &select)
                .unwrap()
                .batches[0]
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(LEGACY_HORIZON - 1),
            i64::MAX - 55
        );

        let mut overflow = artifact_with_versions(vec![pin("DB.S.T")], vec![]);
        overflow.last_timestamp = last_overflows_120;
        overflow.step = 1;
        assert_eq!(
            overflow.validate().unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );
        assert_eq!(
            decode_artifact(&encode_artifact(&overflow))
                .unwrap_err()
                .code,
            ErrorCode::InvalidParameterValue
        );

        let near_max: Vec<i64> = (0..28).map(|index| i64::MAX - 27 - 100 + index).collect();
        let train_overflow = train_artifact(
            Series {
                times: near_max,
                values: vec![1.0; 28],
            },
            7,
            vec![pin("DB.S.T")],
            vec![],
        )
        .unwrap_err();
        assert_eq!(train_overflow.code, ErrorCode::NumericValueOutOfRange);
    }

    #[test]
    fn ml_input_validation_rejects_bad_types_nulls_duplicates_gaps_and_limits() {
        let error = extract_series(&StatementResult {
            schema: Arc::new(Schema::new(vec![Field::new("TS", DataType::Int64, true)])),
            batches: vec![
                RecordBatch::try_new(
                    Arc::new(Schema::new(vec![Field::new("TS", DataType::Int64, true)])),
                    vec![Arc::new(Int64Array::from(vec![1]))],
                )
                .unwrap(),
            ],
            pinned: vec![],
            mapping_pins: vec![],
            committed_snapshot: None,
            access: None,
        })
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidParameterValue);

        let float_time = StatementResult {
            schema: Arc::new(Schema::new(vec![
                Field::new("TS", DataType::Float64, true),
                Field::new("Y", DataType::Float64, true),
            ])),
            batches: vec![
                RecordBatch::try_new(
                    Arc::new(Schema::new(vec![
                        Field::new("TS", DataType::Float64, true),
                        Field::new("Y", DataType::Float64, true),
                    ])),
                    vec![
                        Arc::new(Float64Array::from(vec![1.0, 2.0])),
                        Arc::new(Float64Array::from(vec![1.0, 2.0])),
                    ],
                )
                .unwrap(),
            ],
            pinned: vec![],
            mapping_pins: vec![],
            committed_snapshot: None,
            access: None,
        };
        assert_eq!(
            extract_series(&float_time).unwrap_err().code,
            ErrorCode::InvalidValueForType
        );

        let string_value = StatementResult {
            schema: Arc::new(Schema::new(vec![
                Field::new("TS", DataType::Int64, true),
                Field::new("Y", DataType::Utf8, true),
            ])),
            batches: vec![
                RecordBatch::try_new(
                    Arc::new(Schema::new(vec![
                        Field::new("TS", DataType::Int64, true),
                        Field::new("Y", DataType::Utf8, true),
                    ])),
                    vec![
                        Arc::new(Int64Array::from(vec![1, 2])),
                        Arc::new(datafusion::arrow::array::StringArray::from(vec!["a", "b"])),
                    ],
                )
                .unwrap(),
            ],
            pinned: vec![],
            mapping_pins: vec![],
            committed_snapshot: None,
            access: None,
        };
        assert_eq!(
            extract_series(&string_value).unwrap_err().code,
            ErrorCode::InvalidValueForType
        );

        let nulls = StatementResult {
            schema: Arc::new(Schema::new(vec![
                Field::new("TS", DataType::Int64, true),
                Field::new("Y", DataType::Float64, true),
            ])),
            batches: vec![
                RecordBatch::try_new(
                    Arc::new(Schema::new(vec![
                        Field::new("TS", DataType::Int64, true),
                        Field::new("Y", DataType::Float64, true),
                    ])),
                    vec![
                        Arc::new(Int64Array::from(vec![Some(1), None])),
                        Arc::new(Float64Array::from(vec![Some(1.0), Some(2.0)])),
                    ],
                )
                .unwrap(),
            ],
            pinned: vec![],
            mapping_pins: vec![],
            committed_snapshot: None,
            access: None,
        };
        assert_eq!(
            extract_series(&nulls).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );

        let non_finite = result(&[1, 2], &[1.0, f64::NAN]);
        assert_eq!(
            extract_series(&non_finite).unwrap_err().code,
            ErrorCode::NumericValueOutOfRange
        );

        let duplicate = result(&[1, 2, 2], &[1.0, 2.0, 3.0]);
        assert_eq!(
            extract_series(&duplicate).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );

        let gaps = result(&[1, 2, 4], &[1.0, 2.0, 3.0]);
        assert_eq!(
            extract_series(&gaps).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );

        let mut times: Vec<i64> = (0..=MAX_POINTS).map(|i| i as i64).collect();
        let mut values = vec![1.0; times.len()];
        let too_many = result(&times, &values);
        assert_eq!(
            extract_series(&too_many).unwrap_err().code,
            ErrorCode::ResourceLimitExceeded
        );
        times.truncate(16);
        values.truncate(16);

        let sorted = result(&[3, 1, 2], &[3.0, 1.0, 2.0]);
        let series = extract_series(&sorted).unwrap();
        assert_eq!(series.times, vec![1, 2, 3]);
        assert_eq!(series.values, vec![1.0, 2.0, 3.0]);
    }

    fn decimal_result(
        times: &[Option<i128>],
        values: &[Option<f64>],
        precision: u8,
        scale: i8,
    ) -> StatementResult {
        let schema = Arc::new(Schema::new(vec![
            Field::new("TS", DataType::Decimal128(precision, scale), true),
            Field::new("Y", DataType::Float64, true),
        ]));
        let times = Decimal128Array::from(times.to_vec())
            .with_precision_and_scale(precision, scale)
            .unwrap();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(times),
                Arc::new(Float64Array::from(values.to_vec())),
            ],
        )
        .unwrap();
        StatementResult {
            schema,
            batches: vec![batch],
            pinned: Vec::new(),
            mapping_pins: Vec::new(),
            committed_snapshot: None,
            access: None,
        }
    }

    #[test]
    fn ml_decimal_time_inputs_preserve_exact_int64_and_reject_non_unit_scale() {
        let base = (1_i128 << 53) + 1;
        let step = 3_600_i128;
        let valid = decimal_result(
            &[Some(base + 2 * step), Some(base), Some(base + step)],
            &[Some(3.0), Some(1.0), Some(2.0)],
            38,
            0,
        );
        let series = extract_series(&valid).unwrap();
        assert_eq!(
            series.times,
            vec![
                i64::try_from(base).unwrap(),
                i64::try_from(base + step).unwrap(),
                i64::try_from(base + 2 * step).unwrap(),
            ]
        );
        assert_eq!(series.values, vec![1.0, 2.0, 3.0]);

        for times in [
            vec![Some(i128::from(i64::MAX) + 1)],
            vec![Some(i128::from(i64::MIN) - 1)],
        ] {
            let out_of_range = decimal_result(&times, &[Some(1.0)], 38, 0);
            assert_eq!(
                extract_series(&out_of_range).unwrap_err().code,
                ErrorCode::NumericValueOutOfRange
            );
        }

        let null_time = decimal_result(&[Some(base), None], &[Some(1.0), Some(2.0)], 38, 0);
        assert_eq!(
            extract_series(&null_time).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );

        for scale in [2, -2] {
            let fractional_scale = decimal_result(
                &[Some(base), Some(base + step)],
                &[Some(1.0), Some(2.0)],
                38,
                scale,
            );
            assert_eq!(
                extract_series(&fractional_scale).unwrap_err().code,
                ErrorCode::InvalidValueForType
            );
        }
    }

    #[test]
    fn ml_train_validates_length_overflow_and_numeric_range() {
        let times: Vec<i64> = (0..16).collect();
        let values: Vec<f64> = times.iter().map(|&t| 10.0 + (t as f64) * 0.1).collect();
        let too_short = train_artifact(
            Series {
                times: times[..15].to_vec(),
                values: values[..15].to_vec(),
            },
            7,
            vec![ArtifactPin {
                name: "DB.S.T".into(),
                table_uuid: "uuid".into(),
                snapshot_id: None,
                schema_id: 0,
            }],
            vec![],
        )
        .unwrap_err();
        assert_eq!(too_short.code, ErrorCode::InvalidParameterValue);

        let short_season = train_artifact(
            Series {
                times: (0..27).collect(),
                values: vec![1.0; 27],
            },
            7,
            vec![ArtifactPin {
                name: "DB.S.T".into(),
                table_uuid: "uuid".into(),
                snapshot_id: None,
                schema_id: 0,
            }],
            vec![],
        );
        assert!(short_season.is_err());

        let near_max: Vec<i64> = (0..28).map(|i| i64::MAX - 27 + i).collect();
        let overflow_error = train_artifact(
            Series {
                times: near_max,
                values: vec![1.0; 28],
            },
            7,
            vec![ArtifactPin {
                name: "DB.S.T".into(),
                table_uuid: "uuid".into(),
                snapshot_id: None,
                schema_id: 0,
            }],
            vec![],
        )
        .unwrap_err();
        assert_eq!(overflow_error.code, ErrorCode::NumericValueOutOfRange);

        let mut values = vec![1.0; 64];
        values[3] = f64::MAX;
        let range_error = train_artifact(
            Series {
                times: (0..64).collect(),
                values,
            },
            7,
            vec![ArtifactPin {
                name: "DB.S.T".into(),
                table_uuid: "uuid".into(),
                snapshot_id: None,
                schema_id: 0,
            }],
            vec![],
        )
        .unwrap_err();
        assert_eq!(range_error.code, ErrorCode::NumericValueOutOfRange);

        for season in [1, 65] {
            assert_eq!(
                train_artifact(
                    Series {
                        times: (0..100).collect(),
                        values: vec![1.0; 100],
                    },
                    season,
                    vec![],
                    vec![],
                )
                .unwrap_err()
                .code,
                ErrorCode::InvalidParameterValue
            );
        }
    }

    #[test]
    fn ml_versions_must_match_input_and_mapping_tables() {
        let mut select = result(&[1, 2, 3], &[1.0, 2.0, 3.0]);
        select.pinned = vec![pinned("DB.S.T", 10)];
        select.mapping_pins = vec![mapping("DB.S.M", 20)];
        let (pins, mappings) = current_versions(&select);
        let artifact = artifact_with_versions(pins, mappings);
        ensure_versions_match(&artifact, &select).unwrap();

        let mut changed_input = select.clone();
        changed_input.pinned = vec![pinned("DB.S.T", 11)];
        assert_eq!(
            ensure_versions_match(&artifact, &changed_input)
                .unwrap_err()
                .code,
            ErrorCode::ObjectNotFound
        );

        let mut changed_mapping = select.clone();
        changed_mapping.mapping_pins = vec![mapping("DB.S.M", 21)];
        assert_eq!(
            ensure_versions_match(&artifact, &changed_mapping)
                .unwrap_err()
                .code,
            ErrorCode::ObjectNotFound
        );

        let mut missing_mapping = select.clone();
        missing_mapping.mapping_pins.clear();
        assert_eq!(
            ensure_versions_match(&artifact, &missing_mapping)
                .unwrap_err()
                .code,
            ErrorCode::ObjectNotFound
        );

        let mut changed_schema = select.clone();
        changed_schema.pinned = vec![(
            "DB.S.T".into(),
            PinnedVersion {
                table_uuid: "uuid-DB.S.T".into(),
                snapshot_id: Some(10),
                schema_id: 2,
            },
        )];
        assert_eq!(
            ensure_versions_match(&artifact, &changed_schema)
                .unwrap_err()
                .code,
            ErrorCode::ObjectNotFound
        );
    }

    #[test]
    fn ml_anomaly_and_boundaries_are_strict() {
        let select = result(&[1, 2, 3], &[1.0, 2.0, 3.0]);
        let mut artifact = artifact_with_versions(
            vec![ArtifactPin {
                name: "DB.S.T".into(),
                table_uuid: "uuid".into(),
                snapshot_id: Some(1),
                schema_id: 0,
            }],
            vec![],
        );
        artifact.last_timestamp = 10;
        artifact.step = 2;
        artifact.forecast = vec![5.0; HORIZON];
        artifact.lower = vec![4.0; HORIZON];
        artifact.upper = vec![6.0; HORIZON];
        artifact.validate().unwrap();

        let forecast = build_forecast_result(&artifact, 3, &select).unwrap();
        assert_eq!(forecast.schema.fields().len(), 4);
        assert_eq!(forecast.schema.field(0).name(), "TIMESTAMP");
        assert_eq!(forecast.schema.field(1).name(), "FORECAST");
        assert_eq!(forecast.schema.field(2).name(), "LOWER_BOUND");
        assert_eq!(forecast.schema.field(3).name(), "UPPER_BOUND");
        let batch = &forecast.batches[0];
        assert_eq!(batch.num_rows(), 3);
        let timestamps = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(timestamps.values(), &[12, 14, 16]);

        for (value, expected) in [
            (4.0, false),
            (6.0, false),
            (3.999, true),
            (6.001, true),
            (5.0, false),
        ] {
            let result = build_anomaly_result(&artifact, 12, value, &select).unwrap();
            assert_eq!(result.schema.fields().len(), 5);
            assert_eq!(result.schema.field(4).name(), "IS_ANOMALY");
            let batch = &result.batches[0];
            assert_eq!(batch.num_rows(), 1);
            let flags = batch
                .column(4)
                .as_any()
                .downcast_ref::<BooleanArray>()
                .unwrap();
            assert_eq!(flags.value(0), expected, "value {value}");
        }
        assert_eq!(
            build_anomaly_result(&artifact, 11, 5.0, &select)
                .unwrap_err()
                .code,
            ErrorCode::InvalidParameterValue
        );
        assert_eq!(
            build_anomaly_result(&artifact, 12, f64::NAN, &select)
                .unwrap_err()
                .code,
            ErrorCode::NumericValueOutOfRange
        );
        let full = build_forecast_result(&artifact, HORIZON, &select).unwrap();
        assert_eq!(full.batches[0].num_rows(), HORIZON);
        let full_timestamps = full.batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(full_timestamps.value(HORIZON - 1), 10 + 2 * HORIZON as i64);
        assert!(
            !build_anomaly_result(&artifact, 10 + 2 * HORIZON as i64, 5.0, &select)
                .unwrap()
                .batches[0]
                .column(4)
                .as_any()
                .downcast_ref::<BooleanArray>()
                .unwrap()
                .value(0)
        );
        assert_eq!(
            build_anomaly_result(&artifact, 10 + 2 * HORIZON as i64 + 2, 5.0, &select)
                .unwrap_err()
                .code,
            ErrorCode::InvalidParameterValue
        );
        assert_eq!(
            build_forecast_result(&artifact, HORIZON + 1, &select)
                .unwrap_err()
                .code,
            ErrorCode::InvalidParameterValue
        );
        assert_eq!(
            build_forecast_result(&artifact, 0, &select)
                .unwrap_err()
                .code,
            ErrorCode::InvalidParameterValue
        );
    }

    #[test]
    fn ml_numerical_stability_keeps_forecasts_finite_for_flat_and_offset_series() {
        let flat = vec![100.0; 64];
        let (point, lower, upper) = fit_series(&flat, 7).unwrap();
        for index in 0..HORIZON {
            assert!(point[index].is_finite());
            assert!(lower[index].is_finite() && upper[index].is_finite());
            assert!(lower[index] <= point[index] && point[index] <= upper[index]);
            assert!(lower[index] <= upper[index]);
        }

        let mut offset_series = Vec::with_capacity(196);
        for index in 0..196 {
            let phase = (index % 7) as f64 / 7.0;
            let season = 5.0 * (2.0 * std::f64::consts::PI * phase).sin();
            let noise = ((index % 11) as f64 - 5.0) * 1e-4;
            offset_series.push(1_000_000.0 + season + noise);
        }
        let (point, lower, upper) = fit_series(&offset_series, 7).unwrap();
        assert!(point.iter().all(|value| value.is_finite()));
        assert!(lower.iter().all(|value| value.is_finite()));
        assert!(upper.iter().all(|value| value.is_finite()));
        for index in 0..HORIZON {
            assert!(lower[index] <= point[index] && point[index] <= upper[index]);
            assert!(lower[index] <= upper[index]);
        }

        let tiny: Vec<f64> = (0..84)
            .map(|index| 1e-12 * ((index as f64) * 0.73).sin())
            .collect();
        let (point, lower, upper) = fit_series(&tiny, 7).unwrap();
        assert!(
            point
                .iter()
                .all(|value| value.is_finite() && value.abs() < 1e-9)
        );
        assert!(lower.iter().all(|value| value.is_finite()));
        assert!(upper.iter().all(|value| value.is_finite()));
        for index in 0..HORIZON {
            assert!(lower[index] <= point[index] && point[index] <= upper[index]);
        }
    }

    #[test]
    fn ml_seasonal_difference_noise_removes_linear_trend() {
        let period = 7usize;
        let linear: Vec<f64> = (0..120).map(|index| 3.0 * index as f64 - 12.0).collect();
        assert_eq!(seasonal_difference_noise(&linear, period).unwrap(), 0.0);
        let large_offset_linear: Vec<f64> = (0..120)
            .map(|index| 1_000_000_000_000.0 + 2.0 * index as f64)
            .collect();
        assert_eq!(
            seasonal_difference_noise(&large_offset_linear, period).unwrap(),
            0.0
        );
        let fractional_linear: Vec<f64> = (0..120).map(|index| 0.1 * index as f64 + 4.0).collect();
        assert!(seasonal_difference_noise(&fractional_linear, period).unwrap() < 1e-9);

        let seasonal = synthetic(210, period);
        let base = seasonal_difference_noise(&seasonal, period).unwrap();
        assert!(base > 0.0);
        for slope in [0.25, 1.0, 7.5, -3.0] {
            let sloped: Vec<f64> = seasonal
                .iter()
                .enumerate()
                .map(|(index, value)| value + slope * index as f64)
                .collect();
            let with_slope = seasonal_difference_noise(&sloped, period).unwrap();
            assert!(
                with_slope <= base + 1e-12,
                "slope {slope}: noise {with_slope} exceeded base {base}"
            );
            assert!(
                (with_slope - base).abs() <= base * 1e-12 + 1e-12,
                "slope {slope}: noise {with_slope} changed from base {base}"
            );
        }

        assert_eq!(seasonal_difference_noise(&[1.0, 2.0], 1).unwrap(), 0.0);
        assert_eq!(seasonal_difference_noise(&[1.0, 2.0, 3.0], 2).unwrap(), 0.0);
        for non_finite in [
            vec![1.0, f64::NAN, 2.0],
            vec![1.0, f64::INFINITY, 2.0],
            vec![1.0, f64::NEG_INFINITY, 2.0],
        ] {
            assert_eq!(
                seasonal_difference_noise(&non_finite, 1).unwrap_err().code,
                ErrorCode::NumericValueOutOfRange
            );
        }
        assert_eq!(
            seasonal_difference_noise(&[f64::MAX, 0.0, f64::MAX / 2.0], 1)
                .unwrap_err()
                .code,
            ErrorCode::NumericValueOutOfRange
        );
    }

    #[test]
    fn ml_conservative_interval_rejects_non_finite_before_combining() {
        for (point, lower, upper) in [
            (f64::NAN, 4.0, 6.0),
            (f64::INFINITY, 4.0, 6.0),
            (5.0, f64::NAN, 6.0),
            (5.0, f64::NEG_INFINITY, 6.0),
            (5.0, 4.0, f64::NAN),
            (5.0, 4.0, f64::INFINITY),
        ] {
            assert_eq!(
                conservative_interval_bounds(point, lower, upper, 0.5)
                    .unwrap_err()
                    .code,
                ErrorCode::NumericValueOutOfRange
            );
        }
        assert_eq!(
            conservative_interval_bounds(5.0, 7.0, 6.0, 0.5)
                .unwrap_err()
                .code,
            ErrorCode::InvalidParameterValue
        );
        assert_eq!(
            conservative_interval_bounds(5.0, 4.0, 6.0, f64::NAN)
                .unwrap_err()
                .code,
            ErrorCode::NumericValueOutOfRange
        );
        let (lower, upper) = conservative_interval_bounds(5.0, 4.5, 5.5, 1.0).unwrap();
        assert!(lower.is_finite() && upper.is_finite());
        assert!(lower <= 4.5 && 5.5 <= upper);
        assert!(lower <= 5.0 && 5.0 <= upper);
    }

    #[test]
    fn ml_offset_normalization_regression_keeps_accuracy_and_anomaly_boundaries() {
        let period = 7usize;
        let train_len = 84usize;
        let holdout_len = 14usize;
        let series = |base: f64| -> Vec<f64> {
            (0..train_len + holdout_len)
                .map(|index| {
                    let index = index as f64;
                    base + 100.0
                        + 3.0 * (std::f64::consts::TAU * index / period as f64).sin()
                        + 0.12 * (index * 1.7).cos()
                })
                .collect()
        };
        let times: Vec<i64> = (0..train_len as i64).collect();
        let mut high = None;
        for base in [0.0, 1_000_000_000.0] {
            let all = series(base);
            let bytes = train_artifact(
                Series {
                    times: times.clone(),
                    values: all[..train_len].to_vec(),
                },
                period,
                vec![ArtifactPin {
                    name: "DB.S.T".into(),
                    table_uuid: "uuid".into(),
                    snapshot_id: Some(1),
                    schema_id: 0,
                }],
                vec![],
            )
            .unwrap();
            let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
            let artifact = decode_artifact(&encoded).unwrap();
            let select = result(&times, &all[..train_len]);
            let forecast = build_forecast_result(&artifact, holdout_len, &select).unwrap();
            let batch = &forecast.batches[0];
            let point = batch
                .column(1)
                .as_any()
                .downcast_ref::<Float64Array>()
                .unwrap();
            let lower = batch
                .column(2)
                .as_any()
                .downcast_ref::<Float64Array>()
                .unwrap();
            let upper = batch
                .column(3)
                .as_any()
                .downcast_ref::<Float64Array>()
                .unwrap();
            let mut absolute_error = 0.0;
            for index in 0..holdout_len {
                let actual = all[train_len + index];
                let predicted = point.value(index);
                assert!(predicted.is_finite());
                assert!(lower.value(index) <= predicted && predicted <= upper.value(index));
                absolute_error += (actual - predicted).abs();
            }
            let mae = absolute_error / holdout_len as f64;
            println!("ml offset regression base={base}: MAE={mae:.6}");
            assert!(mae < 0.3, "base={base}: MAE {mae} >= 0.3");
            if base != 0.0 {
                high = Some((artifact, select));
            }
        }
        let (artifact, select) = high.unwrap();
        let observed_at = |value: f64| -> bool {
            let result = build_anomaly_result(&artifact, train_len as i64, value, &select).unwrap();
            let batch = &result.batches[0];
            batch
                .column(4)
                .as_any()
                .downcast_ref::<BooleanArray>()
                .unwrap()
                .value(0)
        };
        let lower = artifact.lower[0];
        let upper = artifact.upper[0];
        assert!(!observed_at(lower));
        assert!(!observed_at(upper));
        assert!(observed_at(lower - 1e-3));
        assert!(observed_at(upper + 1e-3));
    }

    #[test]
    fn ml_known_seasonality_holdout_records_interval_coverage_and_mae() {
        let period = 7usize;
        let train_len = 16 * period;
        let holdout_len = 2 * period;
        let values = synthetic(train_len + holdout_len, period);
        let times: Vec<i64> = (0..values.len() as i64)
            .map(|i| 1_700_000_000 + i * 3_600)
            .collect();
        let mut select = result(&times[..train_len], &values[..train_len]);
        select.pinned = vec![pinned("DB.S.SALES", 7)];
        let (pins, mappings) = current_versions(&select);
        let series = extract_series(&select).unwrap();
        let bytes = train_artifact(series, period, pins, mappings).unwrap();
        assert!(!bytes.is_empty() && bytes.len() <= MAX_ARTIFACT_BYTES);
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let artifact = decode_artifact(&encoded).unwrap();
        ensure_versions_match(&artifact, &select).unwrap();

        let forecast = build_forecast_result(&artifact, holdout_len, &select).unwrap();
        let batch = &forecast.batches[0];
        let point = batch
            .column(1)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        let lower = batch
            .column(2)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        let upper = batch
            .column(3)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        let mut covered = 0usize;
        let mut absolute_error = 0.0;
        let mut baseline_error = 0.0;
        for i in 0..holdout_len {
            let actual = values[train_len + i];
            let predicted = point.value(i);
            assert!(predicted.is_finite(), "forecast must be finite");
            assert!(lower.value(i).is_finite() && upper.value(i).is_finite());
            assert!(
                lower.value(i) <= predicted && predicted <= upper.value(i),
                "forecast must lie within its interval at step {i}"
            );
            assert!(
                predicted > 0.0 && predicted < 300.0,
                "unexpected forecast scale: {predicted}"
            );
            if actual >= lower.value(i) && actual <= upper.value(i) {
                covered += 1;
            }
            absolute_error += (actual - predicted).abs();
            let seasonal_naive = values[train_len + i - period];
            baseline_error += (actual - seasonal_naive).abs();
        }
        let mae = absolute_error / holdout_len as f64;
        let baseline_mae = baseline_error / holdout_len as f64;
        let ratio = covered as f64 / holdout_len as f64;
        println!(
            "ml holdout period={period}: interval coverage={covered}/{holdout_len} ({ratio:.3}), forecast MAE={mae:.4}, seasonal-naive MAE={baseline_mae:.4}"
        );
        assert_eq!(holdout_len, 14);
        assert!(
            covered * 2 >= holdout_len,
            "too few held-out points in interval: {covered}/{holdout_len}"
        );
        assert!(
            mae <= baseline_mae * 1.25 + 1e-9,
            "forecast MAE {mae} is worse than seasonal-naive {baseline_mae}"
        );

        // The artifact is stable and does not need retraining at inference time.
        let decoded = decode_artifact(&encoded).unwrap();
        let full = build_forecast_result(&decoded, HORIZON, &select).unwrap();
        let full_batch = &full.batches[0];
        let full_ts = full_batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        let full_point = full_batch
            .column(1)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        let full_lower = full_batch
            .column(2)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        let full_upper = full_batch
            .column(3)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        for index in 0..HORIZON {
            assert_eq!(
                full_ts.value(index),
                times[train_len] + index as i64 * 3_600
            );
            assert!(full_lower.value(index) <= full_point.value(index));
            assert!(full_point.value(index) <= full_upper.value(index));
        }
        let second = build_forecast_result(&decoded, 3, &select).unwrap();
        let second_batch = &second.batches[0];
        let second_point = second_batch
            .column(1)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        assert_eq!(
            &second_point.values().to_vec(),
            &point.values()[..3].to_vec()
        );
    }

    #[test]
    fn ml_action_parses_classification_strictly_and_validates_features() {
        let train =
            MlAction::from_value(serde_json::json!({"action": "train_classification"})).unwrap();
        assert_eq!(train, MlAction::TrainClassification);
        train.validate().unwrap();

        let action = MlAction::from_value(serde_json::json!({
            "action": "classification",
            "artifact": "e30=",
            "features": [1.25, -0.5]
        }))
        .unwrap();
        assert_eq!(
            action,
            MlAction::Classification {
                artifact: "e30=".into(),
                features: vec![1.25, -0.5]
            }
        );
        action.validate().unwrap();

        for count in [1, 16] {
            let features = vec![1.0; count];
            let action = MlAction::from_value(serde_json::json!({
                "action": "classification",
                "artifact": "e30=",
                "features": features
            }))
            .unwrap();
            action.validate().unwrap();
        }
        for count in [0, 17] {
            let features = vec![1.0; count];
            let action = MlAction::from_value(serde_json::json!({
                "action": "classification",
                "artifact": "e30=",
                "features": features
            }))
            .unwrap();
            assert_eq!(
                action.validate().unwrap_err().code,
                ErrorCode::InvalidParameterValue
            );
        }
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let action = MlAction::Classification {
                artifact: "e30=".into(),
                features: vec![1.0, value],
            };
            assert_eq!(
                action.validate().unwrap_err().code,
                ErrorCode::NumericValueOutOfRange
            );
        }
        for bad in [
            serde_json::json!({"action": "train_classification", "season_length": 7}),
            serde_json::json!({"action": "train_classification", "extra": 1}),
            serde_json::json!({"action": "classification", "artifact": "e30="}),
            serde_json::json!({"action": "classification", "features": [1.0]}),
            serde_json::json!({"action": "classification", "artifact": "e30=", "features": "[1.0]"}),
            serde_json::json!({"action": "classification", "artifact": "e30=", "features": [1.0, "2.0"]}),
            serde_json::json!({"action": "classification", "artifact": "e30=", "features": [null]}),
            serde_json::json!({"action": "classification", "artifact": "e30=", "features": [true]}),
            serde_json::json!({"action": "classification", "artifact": "e30=", "features": [[1.0]]}),
            serde_json::json!({"action": "classification", "artifact": "e30=", "features": [1.0], "season_length": 7}),
            serde_json::json!({"action": "classification", "artifact": 1, "features": [1.0]}),
            serde_json::json!({"action": "classification", "artifact": "e30=", "features": [1.0], "extra": 1}),
        ] {
            assert!(
                MlAction::from_value(bad.clone()).is_err(),
                "unexpectedly accepted {bad}"
            );
        }
        assert!(
            serde_json::from_str::<MlAction>(
                r#"{"action":"classification","artifact":"e30=","features":[1.0]}"#
            )
            .is_ok()
        );
    }

    /// 報告書 `docs/measurements/stage-2-exit-review.md` の s2-seasonal-v1 と同じ
    /// 生成法・順序（種、LCG、Box-Muller、小数点以下7桁への丸め）で系列を作る。
    fn s2_seasonal_values(p: usize, j: u32, length: usize) -> Vec<f64> {
        let mut seed = 20261225u32
            .wrapping_add((p as u32).wrapping_mul(100))
            .wrapping_add(j);
        let mut next_u = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (f64::from(seed) + 0.5) / 4294967296.0
        };
        (0..length)
            .map(|i| {
                let noise =
                    (-2.0 * next_u().ln()).sqrt() * (2.0 * std::f64::consts::PI * next_u()).cos();
                let value =
                    100.0 + 10.0 * (2.0 * std::f64::consts::PI * i as f64 / p as f64).sin() + noise;
                format!("{value:.7}").parse::<f64>().unwrap()
            })
            .collect()
    }

    #[test]
    fn ml_s2_seasonal_v1_regression_meets_adr_quality_with_full_120_points() {
        for p in [7usize, 24usize] {
            let train_len = 30 * p;
            let horizon = (5 * p).min(HORIZON);
            assert_eq!(horizon, 5 * p);
            let mut covered = 0usize;
            let mut total = 0usize;
            let mut abs_error = 0.0;
            let mut baseline_error = 0.0;
            let mut tp = 0usize;
            let mut fp = 0usize;
            let mut false_negative = 0usize;
            for j in 0..10u32 {
                let values = s2_seasonal_values(p, j, 35 * p);
                let times: Vec<i64> = (0..train_len as i64).map(|i| i + 1).collect();
                let select = result(&times, &values[..train_len]);
                let bytes = train_artifact(
                    extract_series(&select).unwrap(),
                    p,
                    vec![pin("DB.S.T")],
                    vec![],
                )
                .unwrap();
                assert!(bytes.len() <= MAX_ARTIFACT_BYTES);
                let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
                let artifact = decode_artifact(&encoded).unwrap();
                assert_eq!(artifact.format, ARTIFACT_FORMAT_V2);
                assert_eq!(artifact.version, 2);
                assert_eq!(artifact.horizon().unwrap(), HORIZON);
                assert_eq!(artifact.forecast.len(), HORIZON);
                assert_eq!(artifact.lower.len(), HORIZON);
                assert_eq!(artifact.upper.len(), HORIZON);

                let forecast = build_forecast_result(&artifact, horizon, &select).unwrap();
                let batch = &forecast.batches[0];
                let timestamps = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap();
                let point = batch
                    .column(1)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .unwrap();
                let lower = batch
                    .column(2)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .unwrap();
                let upper = batch
                    .column(3)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .unwrap();
                for i in 0..horizon {
                    let timestamp = (train_len + i + 1) as i64;
                    assert_eq!(timestamps.value(i), timestamp);
                    let actual = values[train_len + i];
                    let predicted = point.value(i);
                    let l = lower.value(i);
                    let u = upper.value(i);
                    assert!(predicted.is_finite() && l.is_finite() && u.is_finite());
                    assert!(l <= predicted && predicted <= u && l <= u);
                    assert_eq!(predicted, artifact.forecast[i]);
                    assert_eq!(l, artifact.lower[i]);
                    assert_eq!(u, artifact.upper[i]);
                    total += 1;
                    if actual >= l && actual <= u {
                        covered += 1;
                    }
                    abs_error += (actual - predicted).abs();
                    baseline_error += (actual - values[train_len + i - p]).abs();

                    let k = j as usize * horizon + i;
                    let anomalous = k % 20 == 9;
                    let observed = if anomalous {
                        let sign = if (k / 20).is_multiple_of(2) {
                            1.0
                        } else {
                            -1.0
                        };
                        actual + 6.0 * sign
                    } else {
                        actual
                    };
                    let anomaly =
                        build_anomaly_result(&artifact, timestamp, observed, &select).unwrap();
                    let anomaly_batch = &anomaly.batches[0];
                    assert_eq!(anomaly_batch.num_rows(), 1);
                    let flagged = anomaly_batch
                        .column(4)
                        .as_any()
                        .downcast_ref::<BooleanArray>()
                        .unwrap()
                        .value(0);
                    assert_eq!(
                        flagged,
                        observed < l || observed > u,
                        "anomaly flag must use the same 95% interval at p={p} j={j} i={i}"
                    );
                    match (anomalous, flagged) {
                        (true, true) => tp += 1,
                        (false, true) => fp += 1,
                        (true, false) => false_negative += 1,
                        (false, false) => {}
                    }
                }
            }
            assert_eq!(total, 10 * horizon);
            if p == 24 {
                assert_eq!(horizon, HORIZON);
                assert_eq!(total, 1200);
            }
            let expected_anomalies = (0..10 * horizon).filter(|k| k % 20 == 9).count();
            assert_eq!(tp + false_negative, expected_anomalies);
            let coverage = covered as f64 / total as f64;
            let mae = abs_error / total as f64;
            let baseline_mae = baseline_error / total as f64;
            let f1 = 2.0 * tp as f64 / (2.0 * tp as f64 + fp as f64 + false_negative as f64);
            println!(
                "ml s2-seasonal-v1 p={p}: interval coverage={covered}/{total} ({coverage:.4}), MAE={mae:.4}, seasonal-naive MAE={baseline_mae:.4}, TP={tp} FP={fp} FN={false_negative} F1={f1:.4}"
            );
            assert!(
                (0.90..=0.99).contains(&coverage),
                "p={p}: interval coverage {coverage} outside 90..=99%"
            );
            assert!(
                mae <= baseline_mae + 1e-12,
                "p={p}: MAE {mae} exceeds seasonal-naive {baseline_mae}"
            );
            assert!(f1 >= 0.80, "p={p}: F1 {f1} below 0.80");
        }
    }

    #[test]
    fn ml_classification_query_shape_allows_two_to_seventeen_columns_and_rejects_extras() {
        let accepted = [
            "SELECT F, L FROM DB.S.T LIMIT 4097".to_string(),
            "SELECT t.F, t.L FROM DB.S.T AS t LIMIT 4097".to_string(),
            "SELECT t.F, t.L FROM DB.S.T t LIMIT 4097".to_string(),
            "SELECT DB.S.T.F, DB.S.T.L FROM DB.S.T LIMIT 4097".to_string(),
            "SELECT S.T.F, S.T.L FROM DB.S.T LIMIT 4097".to_string(),
            "SELECT \"a\", \"A\" FROM DB.S.T LIMIT 4097".to_string(),
            "SELECT \"a\", a FROM DB.S.T LIMIT 4097".to_string(),
            "SELECT \"t\".\"a\", \"t\".\"A\" FROM DB.S.T AS \"t\" LIMIT 4097".to_string(),
        ];
        for sql in &accepted {
            crate::engine::validate_classification_query(sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        crate::engine::validate_ml_query("SELECT TS AS T, Y AS V FROM DB.S.T LIMIT 4097").unwrap();

        let columns_17: Vec<String> = (0..17).map(|index| format!("C{index}")).collect();
        let sql_17 = format!("SELECT {} FROM DB.S.T LIMIT 4097", columns_17.join(", "));
        crate::engine::validate_classification_query(&sql_17).unwrap();
        assert!(crate::engine::validate_ml_query(&sql_17).is_err());

        let columns_18: Vec<String> = (0..18).map(|index| format!("C{index}")).collect();
        let extra_column = format!("SELECT {} FROM DB.S.T LIMIT 4097", columns_18.join(", "));
        assert!(crate::engine::validate_classification_query(&extra_column).is_err());

        let columns_3: Vec<String> = (0..3).map(|index| format!("C{index}")).collect();
        let sql_3 = format!("SELECT {} FROM DB.S.T LIMIT 4097", columns_3.join(", "));
        assert!(crate::engine::validate_ml_query(&sql_3).is_err());

        for sql in [
            "SELECT L FROM DB.S.T LIMIT 4097",
            "SELECT F, F FROM DB.S.T LIMIT 4097",
            "SELECT a, A FROM DB.S.T LIMIT 4097",
            "SELECT \"a\", \"a\" FROM DB.S.T LIMIT 4097",
            "SELECT T.F, T.L FROM DB.S.T AS \"t\" LIMIT 4097",
            "SELECT t.F, t.L FROM DB.S.T AS \"t\" LIMIT 4097",
            "SELECT t.F, F FROM DB.S.T AS t LIMIT 4097",
            "SELECT F AS X, L FROM DB.S.T LIMIT 4097",
            "SELECT t.F, t.L FROM DB.S.T AS t(F, L) LIMIT 4097",
            "SELECT x.F, x.L FROM DB.S.T AS t LIMIT 4097",
            "SELECT x.F, x.L FROM DB.S.T LIMIT 4097",
            "SELECT F + 1, L FROM DB.S.T LIMIT 4097",
            "SELECT F, L FROM DB.S.T WHERE L > 0 LIMIT 4097",
            "SELECT F, L FROM DB.S.T GROUP BY F, L LIMIT 4097",
            "SELECT DISTINCT F, L FROM DB.S.T LIMIT 4097",
            "SELECT * FROM DB.S.T LIMIT 4097",
            "SELECT F, L FROM T LIMIT 4097",
            "SELECT F, L FROM S.T LIMIT 4097",
            "SELECT F, L FROM DB.S.T LIMIT 4096",
            "SELECT F, L FROM DB.S.T LIMIT 4097 OFFSET 1",
            "SELECT F, L FROM DB.S.T LIMIT 4097 LIMIT BY F",
            "SELECT F, L FROM DB.S.T AS a JOIN DB.S.U AS b ON a.F = b.F LIMIT 4097",
            "SELECT F, L FROM (SELECT F, L FROM DB.S.T) AS x LIMIT 4097",
            "WITH x AS (SELECT F, L FROM DB.S.T) SELECT F, L FROM x LIMIT 4097",
            "SELECT F, L FROM DB.S.T AT (OFFSET => 0) LIMIT 4097",
            "SELECT F, L FROM DB.S.T LIMIT 4097; SELECT 1",
            "CREATE ML MODEL DB.S.C TYPE = CLASSIFICATION AS SELECT F, L FROM DB.S.T",
        ] {
            assert!(
                crate::engine::validate_classification_query(sql).is_err(),
                "unexpectedly accepted {sql}"
            );
        }
    }
}
