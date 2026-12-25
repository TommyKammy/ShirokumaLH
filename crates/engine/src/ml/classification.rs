//! 分類モデルの学習・推論（仕様書 2-27、[`docs/spec/ml-classification.md`]）。
//!
//! 学習は認可済み SELECT の結果から行い、特徴量の標準化情報・係数・切片・
//! 入力表とマッピング表の固定版を分類専用の成果物に保存する。推論では再学習せず、
//! 成果物の整合性と現在の固定版が一致したときだけ結果を返す。

use std::sync::Arc;

use base64::Engine as _;
use datafusion::arrow::array::{
    Array, ArrayRef, Float64Array, Int64Array, RecordBatch, StringArray,
};
use datafusion::arrow::compute::{CastOptions, cast_with_options};
use datafusion::arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use linfa::prelude::*;
use linfa_logistic::LogisticRegression;
use ndarray::{Array1, Array2};
use serde::{Deserialize, Serialize};

use super::{
    ArtifactMappingPin, ArtifactPin, MAX_ARTIFACT_BYTES, invalid_artifact, invalid_ml,
    is_integer_time_type, overflow, resource_limit, versions_match,
};
use crate::engine::StatementResult;
use crate::error::{EngineError, ErrorCode, Result};

pub(crate) const MIN_FEATURES: usize = 1;
pub(crate) const MAX_FEATURES: usize = 16;
pub(crate) const MIN_ROWS: usize = 16;
pub(crate) const MAX_ROWS: usize = 4096;
/// 互換用の season_length 欄。分類の学習・推論には使用しない。
const COMPAT_SEASON_LENGTH: u32 = 7;
const ARTIFACT_FORMAT: &str = "shirokuma-ml-classification-v1";
const ARTIFACT_VERSION: u32 = 1;

/// 認可済み SELECT の結果から取り出した分類用の学習データ。
/// `features` は特徴量ごとの列（`features[feature][row]`）で、特徴量の順を保存する。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClassificationData {
    pub(crate) features: Vec<Vec<f64>>,
    pub(crate) labels: Vec<i64>,
}

fn is_numeric_feature_type(data_type: &DataType) -> bool {
    data_type.is_numeric()
        || matches!(
            data_type,
            DataType::Decimal32(..)
                | DataType::Decimal64(..)
                | DataType::Decimal128(..)
                | DataType::Decimal256(..)
        )
}

/// 認可済み SELECT の結果から、特徴量 1〜16 列と整数ラベル 1 列を取り出す。
/// 行アクセスとマスキング適用後の結果をそのまま使い、行数・NULL・型・有限値・
/// ラベルの値と両クラスの存在を検査する。
pub(crate) fn extract_classification(result: &StatementResult) -> Result<ClassificationData> {
    let column_count = result.schema.fields().len();
    if !(MIN_FEATURES + 1..=MAX_FEATURES + 1).contains(&column_count) {
        return Err(invalid_ml(format!(
            "ML classification input must select between {} and {} columns: 1-16 features and a label.",
            MIN_FEATURES + 1,
            MAX_FEATURES + 1
        )));
    }
    let feature_count = column_count - 1;
    let mut total = 0usize;
    for batch in &result.batches {
        total = total.saturating_add(batch.num_rows());
        if total > MAX_ROWS {
            return Err(resource_limit(format!(
                "ML classification input exceeds the maximum of {MAX_ROWS} rows."
            )));
        }
    }
    if total < MIN_ROWS {
        return Err(invalid_ml(format!(
            "ML classification input requires at least {MIN_ROWS} rows."
        )));
    }
    let mut features: Vec<Vec<f64>> = (0..feature_count)
        .map(|_| Vec::with_capacity(total))
        .collect();
    let mut labels = Vec::with_capacity(total);
    let mut has_zero = false;
    let mut has_one = false;
    for batch in &result.batches {
        if batch.num_columns() != column_count {
            return Err(invalid_ml(
                "ML classification input columns do not match the result schema.",
            ));
        }
        for (feature_index, column) in features.iter_mut().enumerate() {
            let values = batch.column(feature_index);
            if values.null_count() > 0 {
                return Err(invalid_ml(
                    "ML classification input cannot contain NULL values.",
                ));
            }
            if !is_numeric_feature_type(values.data_type()) {
                return Err(EngineError::new(
                    ErrorCode::InvalidValueForType,
                    "ML classification feature columns must be numeric.",
                ));
            }
            let cast = cast_with_options(values, &DataType::Float64, &CastOptions::default())
                .map_err(|_| {
                    EngineError::new(
                        ErrorCode::InvalidValueForType,
                        "ML classification feature columns must be numeric.",
                    )
                })?;
            if cast.null_count() > 0 {
                return Err(EngineError::new(
                    ErrorCode::NumericValueOutOfRange,
                    "ML classification features contain a value outside the supported numeric range.",
                ));
            }
            let cast = cast
                .as_any()
                .downcast_ref::<Float64Array>()
                .ok_or_else(|| EngineError::internal("invalid ML classification feature array"))?;
            for index in 0..batch.num_rows() {
                let value = cast.value(index);
                if !value.is_finite() {
                    return Err(EngineError::new(
                        ErrorCode::NumericValueOutOfRange,
                        "ML classification features must be finite.",
                    ));
                }
                column.push(value);
            }
        }
        let label_column = batch.column(feature_count);
        if label_column.null_count() > 0 {
            return Err(invalid_ml(
                "ML classification input cannot contain NULL values.",
            ));
        }
        if !is_integer_time_type(label_column.data_type()) {
            return Err(EngineError::new(
                ErrorCode::InvalidValueForType,
                "The ML classification label column must be an integer.",
            ));
        }
        let cast = cast_with_options(label_column, &DataType::Int64, &CastOptions::default())
            .map_err(|_| {
                EngineError::new(
                    ErrorCode::InvalidValueForType,
                    "The ML classification label column must be an integer.",
                )
            })?;
        if cast.null_count() > 0 {
            return Err(EngineError::new(
                ErrorCode::NumericValueOutOfRange,
                "The ML classification label column contains a value outside the signed 64-bit range.",
            ));
        }
        let cast = cast
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or_else(|| EngineError::internal("invalid ML classification label array"))?;
        for index in 0..batch.num_rows() {
            let label = cast.value(index);
            match label {
                0 => has_zero = true,
                1 => has_one = true,
                _ => {
                    return Err(invalid_ml(
                        "ML classification labels must contain only 0 and 1.",
                    ));
                }
            }
            labels.push(label);
        }
    }
    if !has_zero || !has_one {
        return Err(invalid_ml(
            "ML classification input must contain both labels 0 and 1.",
        ));
    }
    Ok(ClassificationData { features, labels })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClassificationArtifact {
    format: String,
    version: u32,
    /// 既存の保存形式との互換用。常に 7 で、学習・推論には使用しない。
    season_length: u32,
    means: Vec<f64>,
    std_devs: Vec<f64>,
    coefficients: Vec<f64>,
    intercept: f64,
    pinned: Vec<ArtifactPin>,
    mapping_pins: Vec<ArtifactMappingPin>,
}

impl ClassificationArtifact {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.format != ARTIFACT_FORMAT
            || self.version != ARTIFACT_VERSION
            || self.season_length != COMPAT_SEASON_LENGTH
        {
            return Err(invalid_artifact());
        }
        let dimension = self.coefficients.len();
        if !(MIN_FEATURES..=MAX_FEATURES).contains(&dimension)
            || self.means.len() != dimension
            || self.std_devs.len() != dimension
        {
            return Err(invalid_artifact());
        }
        if !self.intercept.is_finite() {
            return Err(invalid_artifact());
        }
        for index in 0..dimension {
            let mean = self.means[index];
            let std_dev = self.std_devs[index];
            let coefficient = self.coefficients[index];
            if !mean.is_finite()
                || !std_dev.is_finite()
                || std_dev < 0.0
                || !coefficient.is_finite()
            {
                return Err(invalid_artifact());
            }
            // 定数列は寄与 0 とする（標準化後の列がすべて 0 なので係数も 0）。
            if std_dev == 0.0 && coefficient != 0.0 {
                return Err(invalid_artifact());
            }
        }
        if self.pinned.is_empty() {
            return Err(invalid_artifact());
        }
        for pinned in &self.pinned {
            if pinned.name.is_empty() || pinned.table_uuid.is_empty() {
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
        Ok(())
    }
}

fn mean_and_population_std(values: &[f64]) -> Result<(f64, f64)> {
    if values.is_empty() {
        return Err(EngineError::internal(
            "missing ML classification feature values",
        ));
    }
    let mut max_abs = 0.0f64;
    for &value in values {
        if !value.is_finite() {
            return Err(overflow("ML classification features must be finite."));
        }
        max_abs = max_abs.max(value.abs());
    }
    // 極小の特徴量は二乗で分散が underflow するため、最大絶対値が 1 未満なら
    // その値で正規化してから統計を取り、平均と標準偏差を元のスケールへ戻す。
    let scale = if max_abs > 0.0 && max_abs < 1.0 {
        max_abs
    } else {
        1.0
    };
    let mut mean = 0.0f64;
    let mut m2 = 0.0f64;
    for (index, &original) in values.iter().enumerate() {
        let value = original / scale;
        if !value.is_finite() {
            return Err(overflow(
                "The ML classification standardization overflowed.",
            ));
        }
        let count = (index + 1) as f64;
        let delta = value - mean;
        if !delta.is_finite() {
            return Err(overflow(
                "The ML classification standardization overflowed.",
            ));
        }
        let next_mean = mean + delta / count;
        if !next_mean.is_finite() {
            return Err(overflow(
                "The ML classification standardization overflowed.",
            ));
        }
        let delta2 = value - next_mean;
        if !delta2.is_finite() {
            return Err(overflow(
                "The ML classification standardization overflowed.",
            ));
        }
        let next_m2 = m2 + delta * delta2;
        if !next_m2.is_finite() || next_m2 < 0.0 {
            return Err(overflow(
                "The ML classification standardization overflowed.",
            ));
        }
        mean = next_mean;
        m2 = next_m2;
    }
    let variance = m2 / values.len() as f64;
    if !variance.is_finite() || variance < 0.0 {
        return Err(overflow(
            "The ML classification standardization overflowed.",
        ));
    }
    let scaled_std_dev = variance.sqrt();
    if !scaled_std_dev.is_finite() || scaled_std_dev < 0.0 {
        return Err(overflow(
            "The ML classification standardization overflowed.",
        ));
    }
    let mean = mean * scale;
    if !mean.is_finite() {
        return Err(overflow(
            "The ML classification standardization overflowed.",
        ));
    }
    let std_dev = scaled_std_dev * scale;
    if !std_dev.is_finite() || std_dev < 0.0 {
        return Err(overflow(
            "The ML classification standardization overflowed.",
        ));
    }
    if scaled_std_dev > 0.0 && std_dev == 0.0 {
        return Err(overflow(
            "The ML classification standard deviation is not representable.",
        ));
    }
    Ok((mean, std_dev))
}

pub(crate) fn train_artifact(
    data: ClassificationData,
    pinned: Vec<ArtifactPin>,
    mapping_pins: Vec<ArtifactMappingPin>,
) -> Result<Vec<u8>> {
    let feature_count = data.features.len();
    let row_count = data.labels.len();
    if !(MIN_FEATURES..=MAX_FEATURES).contains(&feature_count) {
        return Err(invalid_ml(format!(
            "ML classification requires between {MIN_FEATURES} and {MAX_FEATURES} features."
        )));
    }
    if row_count < MIN_ROWS {
        return Err(invalid_ml(format!(
            "ML classification input requires at least {MIN_ROWS} rows."
        )));
    }
    if row_count > MAX_ROWS {
        return Err(resource_limit(format!(
            "ML classification input exceeds the maximum of {MAX_ROWS} rows."
        )));
    }
    if data.features.iter().any(|column| column.len() != row_count) {
        return Err(EngineError::internal(
            "ML classification feature columns have inconsistent lengths.",
        ));
    }
    let mut has_zero = false;
    let mut has_one = false;
    for &label in &data.labels {
        match label {
            0 => has_zero = true,
            1 => has_one = true,
            _ => {
                return Err(invalid_ml(
                    "ML classification labels must contain only 0 and 1.",
                ));
            }
        }
    }
    if !has_zero || !has_one {
        return Err(invalid_ml(
            "ML classification input must contain both labels 0 and 1.",
        ));
    }

    let mut means = Vec::with_capacity(feature_count);
    let mut std_devs = Vec::with_capacity(feature_count);
    let mut standardized_columns = Vec::with_capacity(feature_count);
    for column in &data.features {
        let (mean, std_dev) = mean_and_population_std(column)?;
        let standardized = if std_dev == 0.0 {
            vec![0.0; row_count]
        } else {
            column
                .iter()
                .map(|&value| {
                    let centered = value - mean;
                    if !centered.is_finite() {
                        return Err(overflow(
                            "The ML classification standardization overflowed.",
                        ));
                    }
                    let scaled = centered / std_dev;
                    if !scaled.is_finite() {
                        return Err(overflow(
                            "The ML classification standardization overflowed.",
                        ));
                    }
                    Ok(scaled)
                })
                .collect::<Result<Vec<_>>>()?
        };
        means.push(mean);
        std_devs.push(std_dev);
        standardized_columns.push(standardized);
    }

    let mut rows = Vec::with_capacity(row_count * feature_count);
    for row in 0..row_count {
        for column in &standardized_columns {
            rows.push(column[row]);
        }
    }
    let matrix = Array2::from_shape_vec((row_count, feature_count), rows)
        .map_err(|_| EngineError::internal("invalid ML classification feature matrix"))?;
    let targets = Array1::from_iter(data.labels.iter().map(|&label| label as usize));
    let dataset = DatasetBase::new(matrix, targets);
    let model = LogisticRegression::<f64>::new().with_intercept(true);
    let fitted = model
        .fit(&dataset)
        .map_err(|_| invalid_ml("The classification model could not be fitted."))?;
    // linfa はラベルの大小で正負を決める。0 < 1 なので正クラスが 1 であることを確認する。
    let labels = fitted.labels();
    if labels.pos.class != 1 || labels.neg.class != 0 {
        return Err(invalid_ml("The classification model labels are invalid."));
    }
    let intercept = fitted.intercept();
    if !intercept.is_finite() {
        return Err(overflow(
            "The classification model produced a non-finite intercept.",
        ));
    }
    let params = fitted.params();
    if params.len() != feature_count {
        return Err(EngineError::internal(
            "The classification model returned an unexpected coefficient count.",
        ));
    }
    let mut coefficients = Vec::with_capacity(feature_count);
    for (index, &coefficient) in params.iter().enumerate() {
        if !coefficient.is_finite() {
            return Err(overflow(
                "The classification model produced a non-finite coefficient.",
            ));
        }
        // 定数列は標準化後の列がすべて 0 なので寄与を厳密に 0 にする。
        coefficients.push(if std_devs[index] == 0.0 {
            0.0
        } else {
            coefficient
        });
    }
    let artifact = ClassificationArtifact {
        format: ARTIFACT_FORMAT.to_string(),
        version: ARTIFACT_VERSION,
        season_length: COMPAT_SEASON_LENGTH,
        means,
        std_devs,
        coefficients,
        intercept,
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

pub(crate) fn decode_artifact(encoded: &str) -> Result<ClassificationArtifact> {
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
    let artifact: ClassificationArtifact =
        serde_json::from_slice(&bytes).map_err(|_| invalid_artifact())?;
    artifact.validate()?;
    Ok(artifact)
}

pub(crate) fn ensure_versions_match(
    artifact: &ClassificationArtifact,
    result: &StatementResult,
) -> Result<()> {
    versions_match(&artifact.pinned, &artifact.mapping_pins, result)
}

fn feature_importances(artifact: &ClassificationArtifact) -> Result<Vec<f64>> {
    let mut absolute = Vec::with_capacity(artifact.coefficients.len());
    let mut total = 0.0f64;
    for &coefficient in &artifact.coefficients {
        let value = coefficient.abs();
        if !value.is_finite() {
            return Err(overflow(
                "The ML classification feature importance is not finite.",
            ));
        }
        total += value;
        if !total.is_finite() {
            return Err(overflow(
                "The ML classification feature importance is not finite.",
            ));
        }
        absolute.push(value);
    }
    if total == 0.0 {
        return Ok(vec![0.0; absolute.len()]);
    }
    let mut importances = Vec::with_capacity(absolute.len());
    for value in absolute {
        let importance = value / total;
        if !importance.is_finite() || !(0.0..=1.0).contains(&importance) {
            return Err(overflow(
                "The ML classification feature importance is invalid.",
            ));
        }
        importances.push(importance);
    }
    Ok(importances)
}

fn sigmoid(value: f64) -> f64 {
    if value >= 0.0 {
        let exp = (-value).exp();
        1.0 / (1.0 + exp)
    } else {
        let exp = value.exp();
        exp / (1.0 + exp)
    }
}

fn output_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("PREDICTED_CLASS", DataType::Int64, false),
        Field::new("PROBABILITY_0", DataType::Float64, false),
        Field::new("PROBABILITY_1", DataType::Float64, false),
        Field::new("FEATURE_IMPORTANCES", DataType::Utf8, false),
    ]))
}

pub(crate) fn build_result(
    artifact: &ClassificationArtifact,
    features: &[f64],
    select: &StatementResult,
) -> Result<StatementResult> {
    artifact.validate()?;
    if features.len() != artifact.coefficients.len() {
        return Err(invalid_ml(format!(
            "ML classification requires exactly {} features in the trained order.",
            artifact.coefficients.len()
        )));
    }
    if features.iter().any(|value| !value.is_finite()) {
        return Err(overflow("The ML classification features must be finite."));
    }
    let mut logit = artifact.intercept;
    for (((&feature, &mean), &std_dev), &coefficient) in features
        .iter()
        .zip(&artifact.means)
        .zip(&artifact.std_devs)
        .zip(&artifact.coefficients)
    {
        let standardized = if std_dev == 0.0 {
            0.0
        } else {
            let centered = feature - mean;
            if !centered.is_finite() {
                return Err(overflow(
                    "The ML classification standardization overflowed.",
                ));
            }
            let scaled = centered / std_dev;
            if !scaled.is_finite() {
                return Err(overflow(
                    "The ML classification standardization overflowed.",
                ));
            }
            scaled
        };
        let term = coefficient * standardized;
        if !term.is_finite() {
            return Err(overflow("The ML classification prediction overflowed."));
        }
        logit += term;
        if !logit.is_finite() {
            return Err(overflow("The ML classification prediction overflowed."));
        }
    }
    let probability_1 = sigmoid(logit);
    if !probability_1.is_finite() || !(0.0..=1.0).contains(&probability_1) {
        return Err(overflow(
            "The ML classification produced an invalid probability.",
        ));
    }
    let probability_0 = 1.0 - probability_1;
    if !probability_0.is_finite() || !(0.0..=1.0).contains(&probability_0) {
        return Err(overflow(
            "The ML classification produced an invalid probability.",
        ));
    }
    let predicted_class = i64::from(probability_1 >= 0.5);
    let importances = feature_importances(artifact)?;
    let importances = serde_json::to_string(&importances)
        .map_err(|_| EngineError::internal("invalid ML classification feature importances"))?;
    let schema = output_schema();
    let columns: Vec<ArrayRef> = vec![
        Arc::new(Int64Array::from(vec![predicted_class])),
        Arc::new(Float64Array::from(vec![probability_0])),
        Arc::new(Float64Array::from(vec![probability_1])),
        Arc::new(StringArray::from(vec![importances])),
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
    use crate::engine::MappingPin;
    use crate::pinned::PinnedVersion;
    use datafusion::arrow::array::Decimal128Array;

    fn statement_result(fields: Vec<Field>, arrays: Vec<ArrayRef>) -> StatementResult {
        let schema = Arc::new(Schema::new(fields));
        let batch = RecordBatch::try_new(Arc::clone(&schema), arrays).unwrap();
        StatementResult {
            schema,
            batches: vec![batch],
            pinned: Vec::new(),
            mapping_pins: Vec::new(),
            committed_snapshot: None,
            access: None,
        }
    }

    fn classification_result(columns: &[Vec<f64>], labels: &[i64]) -> StatementResult {
        let mut fields: Vec<Field> = (0..columns.len())
            .map(|index| Field::new(format!("F{index}"), DataType::Float64, true))
            .collect();
        fields.push(Field::new("LABEL", DataType::Int64, true));
        let mut arrays: Vec<ArrayRef> = columns
            .iter()
            .map(|column| Arc::new(Float64Array::from(column.clone())) as ArrayRef)
            .collect();
        arrays.push(Arc::new(Int64Array::from(labels.to_vec())));
        statement_result(fields, arrays)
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

    fn with_pins(mut result: StatementResult) -> StatementResult {
        result.pinned = vec![pinned("DB.S.T", 10)];
        result.mapping_pins = vec![mapping("DB.S.M", 20)];
        result
    }

    fn train_dataset(
        columns: &[Vec<f64>],
        labels: &[i64],
    ) -> (ClassificationArtifact, StatementResult, Vec<u8>) {
        let select = with_pins(classification_result(columns, labels));
        let data = extract_classification(&select).unwrap();
        let (pins, mapping_pins) = crate::ml::current_versions(&select);
        let bytes = train_artifact(data, pins, mapping_pins).unwrap();
        assert!(!bytes.is_empty() && bytes.len() <= MAX_ARTIFACT_BYTES);
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let artifact = decode_artifact(&encoded).unwrap();
        ensure_versions_match(&artifact, &select).unwrap();
        (artifact, select, bytes)
    }

    fn infer(
        artifact: &ClassificationArtifact,
        select: &StatementResult,
        features: &[f64],
    ) -> (i64, f64, f64, Vec<f64>) {
        let result = build_result(artifact, features, select).unwrap();
        assert_eq!(result.schema.fields().len(), 4);
        assert_eq!(result.schema.field(0).name(), "PREDICTED_CLASS");
        assert_eq!(result.schema.field(0).data_type(), &DataType::Int64);
        assert_eq!(result.schema.field(1).name(), "PROBABILITY_0");
        assert_eq!(result.schema.field(1).data_type(), &DataType::Float64);
        assert_eq!(result.schema.field(2).name(), "PROBABILITY_1");
        assert_eq!(result.schema.field(2).data_type(), &DataType::Float64);
        assert_eq!(result.schema.field(3).name(), "FEATURE_IMPORTANCES");
        assert_eq!(result.schema.field(3).data_type(), &DataType::Utf8);
        assert!(
            result
                .schema
                .fields()
                .iter()
                .all(|field| !field.is_nullable())
        );
        assert_eq!(result.batches.len(), 1);
        let batch = &result.batches[0];
        assert_eq!(batch.num_rows(), 1);
        let class = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap()
            .value(0);
        let probability_0 = batch
            .column(1)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap()
            .value(0);
        let probability_1 = batch
            .column(2)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap()
            .value(0);
        let importances_text = batch
            .column(3)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap()
            .value(0);
        let importances: Vec<f64> = serde_json::from_str(importances_text).unwrap();
        (class, probability_0, probability_1, importances)
    }

    fn binary_dataset(rows: usize) -> (Vec<Vec<f64>>, Vec<i64>) {
        let mut feature_0 = Vec::with_capacity(rows);
        let mut feature_1 = Vec::with_capacity(rows);
        let mut labels = Vec::with_capacity(rows);
        for index in 0..rows {
            let label = (index % 2) as i64;
            let center = if label == 0 { -2.0 } else { 2.0 };
            feature_0.push(center + 0.4 * (index as f64 * 0.37).sin());
            feature_1.push(center * 0.5 + 0.3 * (index as f64 * 0.91).cos());
            labels.push(label);
        }
        (vec![feature_0, feature_1], labels)
    }

    fn feature_order_dataset(rows: usize) -> (Vec<Vec<f64>>, Vec<i64>) {
        let mut feature_0 = Vec::with_capacity(rows);
        let mut feature_1 = Vec::with_capacity(rows);
        let mut labels = Vec::with_capacity(rows);
        for index in 0..rows {
            let label = (index % 2) as i64;
            let signal = if label == 0 { -2.0 } else { 2.0 };
            feature_0.push(10.0 + signal + 0.05 * (index as f64 * 0.61).sin());
            feature_1.push(
                -5.0 + if (index / 2) % 2 == 0 { 1.0 } else { -1.0 } + 0.02 * (index as f64).cos(),
            );
            labels.push(label);
        }
        (vec![feature_0, feature_1], labels)
    }

    struct EvaluationDataset {
        train_columns: Vec<Vec<f64>>,
        train_labels: Vec<i64>,
        evaluation_rows: Vec<Vec<f64>>,
        evaluation_labels: Vec<i64>,
    }

    fn evaluation_dataset() -> EvaluationDataset {
        let noise = |index: usize, phase: f64| -> f64 {
            let value = ((index as f64 + phase) * 12.9898).sin() * 43758.5453;
            (value - value.floor()) * 2.0 - 1.0
        };
        let mut train_columns = vec![Vec::new(), Vec::new()];
        let mut train_labels = Vec::new();
        let mut evaluation_rows = Vec::new();
        let mut evaluation_labels = Vec::new();
        for class in 0..=1_i64 {
            let center_0 = if class == 0 { -1.8 } else { 1.8 };
            let center_1 = if class == 0 { -1.5 } else { 1.5 };
            for index in 0..500 {
                let feature_0 = center_0 + 0.9 * noise(index, class as f64 * 100.0 + 1.0);
                let feature_1 = center_1
                    + 0.8 * noise(index, class as f64 * 100.0 + 57.0)
                    + 0.2 * noise(index, class as f64 * 100.0 + 13.0);
                if index < 400 {
                    train_columns[0].push(feature_0);
                    train_columns[1].push(feature_1);
                    train_labels.push(class);
                } else {
                    evaluation_rows.push(vec![feature_0, feature_1]);
                    evaluation_labels.push(class);
                }
            }
        }
        EvaluationDataset {
            train_columns,
            train_labels,
            evaluation_rows,
            evaluation_labels,
        }
    }

    fn feature_mean_std(values: &[f64]) -> (f64, f64) {
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        let variance = values
            .iter()
            .map(|value| (value - mean).powi(2))
            .sum::<f64>()
            / values.len() as f64;
        (mean, variance.sqrt())
    }

    #[test]
    fn classification_label_order_does_not_change_class_one_probability() {
        let (columns, labels) = binary_dataset(40);
        let (artifact, select, _) = train_dataset(&columns, &labels);
        let reversed_columns: Vec<Vec<f64>> = columns
            .iter()
            .map(|column| column.iter().rev().copied().collect())
            .collect();
        let reversed_labels: Vec<i64> = labels.iter().rev().copied().collect();
        let (reversed_artifact, reversed_select, _) =
            train_dataset(&reversed_columns, &reversed_labels);
        assert!(artifact.coefficients[0] > 0.0);
        assert!(reversed_artifact.coefficients[0] > 0.0);

        let (class_0, p0_0, p1_0, _) = infer(&artifact, &select, &[-2.0, -1.0]);
        let (class_1, p0_1, p1_1, _) = infer(&artifact, &select, &[2.0, 1.0]);
        assert_eq!(class_0, 0);
        assert_eq!(class_1, 1);
        assert!(p1_0 < 0.5 && p1_1 >= 0.5);
        assert!((p0_0 + p1_0 - 1.0).abs() < 1e-12);
        assert!((p0_1 + p1_1 - 1.0).abs() < 1e-12);

        let (reversed_class_0, _, reversed_p1_0, _) =
            infer(&reversed_artifact, &reversed_select, &[-2.0, -1.0]);
        let (reversed_class_1, _, reversed_p1_1, _) =
            infer(&reversed_artifact, &reversed_select, &[2.0, 1.0]);
        assert_eq!(reversed_class_0, 0);
        assert_eq!(reversed_class_1, 1);
        assert!((p1_0 - reversed_p1_0).abs() < 1e-4);
        assert!((p1_1 - reversed_p1_1).abs() < 1e-4);
    }

    #[test]
    fn classification_constant_columns_have_zero_contribution() {
        let rows = 32;
        let labels: Vec<i64> = (0..rows).map(|index| (index % 2) as i64).collect();
        let constant_feature = vec![5.0; rows];
        let signal: Vec<f64> = labels
            .iter()
            .map(|&label| if label == 0 { -2.0 } else { 2.0 })
            .collect();
        let (artifact, select, _) = train_dataset(&[constant_feature, signal], &labels);
        assert_eq!(artifact.std_devs[0], 0.0);
        assert_eq!(artifact.coefficients[0], 0.0);
        let (_, _, p1_a, importances) = infer(&artifact, &select, &[1000.0, -2.0]);
        let (_, _, p1_b, _) = infer(&artifact, &select, &[5.0, -2.0]);
        assert_eq!(importances[0], 0.0);
        assert!((importances.iter().sum::<f64>() - 1.0).abs() < 1e-12);
        assert!((p1_a - p1_b).abs() < 1e-12);

        let all_constant = vec![vec![3.0; rows], vec![-4.0; rows]];
        let (flat_artifact, flat_select, _) = train_dataset(&all_constant, &labels);
        assert_eq!(flat_artifact.coefficients, vec![0.0, 0.0]);
        assert!(flat_artifact.intercept.is_finite());
        let (class, p0, p1, importances) = infer(&flat_artifact, &flat_select, &[7.0, 9.0]);
        assert_eq!(importances, vec![0.0, 0.0]);
        assert!((p0 + p1 - 1.0).abs() < 1e-12);
        assert!(p0.is_finite() && p1.is_finite() && (0.0..=1.0).contains(&p0));
        assert_eq!(class, i64::from(p1 >= 0.5));
    }

    #[test]
    fn classification_tiny_feature_scale_is_not_treated_as_constant() {
        let mut tiny = Vec::with_capacity(16);
        let mut labels = Vec::with_capacity(16);
        for _ in 0..8 {
            tiny.push(-1e-200);
            labels.push(0);
        }
        for _ in 0..8 {
            tiny.push(1e-200);
            labels.push(1);
        }
        let (artifact, select, _) = train_dataset(&[tiny], &labels);
        assert!(artifact.std_devs[0] > 0.0);
        assert!(artifact.std_devs[0].is_finite());
        assert!(artifact.coefficients[0] > 0.0);
        let (class_0, p0_0, p1_0, importances_0) = infer(&artifact, &select, &[-1e-200]);
        let (class_1, p0_1, p1_1, importances_1) = infer(&artifact, &select, &[1e-200]);
        assert_eq!(class_0, 0);
        assert_eq!(class_1, 1);
        assert!((p1_0 - 0.123).abs() < 0.02, "unexpected P1 {p1_0}");
        assert!((p1_1 - 0.877).abs() < 0.02, "unexpected P1 {p1_1}");
        assert!((p0_0 + p1_0 - 1.0).abs() < 1e-12);
        assert!((p0_1 + p1_1 - 1.0).abs() < 1e-12);
        assert_eq!(importances_0, vec![1.0]);
        assert_eq!(importances_1, vec![1.0]);

        let min_subnormal = f64::from_bits(1);
        let mut unrepresentable = Vec::with_capacity(16);
        let mut unrepresentable_labels = Vec::with_capacity(16);
        for index in 0..16 {
            if index % 2 == 0 {
                unrepresentable.push(0.0);
                unrepresentable_labels.push(0);
            } else {
                unrepresentable.push(min_subnormal);
                unrepresentable_labels.push(1);
            }
        }
        let select = with_pins(classification_result(
            &[unrepresentable],
            &unrepresentable_labels,
        ));
        let data = extract_classification(&select).unwrap();
        let (pins, mappings) = crate::ml::current_versions(&select);
        assert_eq!(
            train_artifact(data, pins, mappings).unwrap_err().code,
            ErrorCode::NumericValueOutOfRange
        );
    }

    #[test]
    fn classification_input_validation_rejects_invalid_data_and_bounds() {
        let fields_one = vec![Field::new("F0", DataType::Float64, true)];
        let one_column = statement_result(
            fields_one,
            vec![Arc::new(Float64Array::from(vec![1.0; 16]))],
        );
        assert_eq!(
            extract_classification(&one_column).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );

        let mut seventeen_features = vec![vec![1.0; 16]; 17];
        seventeen_features[0][0] = 2.0;
        let too_many_columns = classification_result(
            &seventeen_features,
            &[0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1],
        );
        assert_eq!(
            extract_classification(&too_many_columns).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );

        let labels_16: Vec<i64> = (0..16).map(|index| (index % 2) as i64).collect();
        let too_few_rows = classification_result(&[vec![1.0; 15]], &labels_16[..15]);
        assert_eq!(
            extract_classification(&too_few_rows).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );

        let rows_4097 = 4097usize;
        let labels_4097: Vec<i64> = (0..rows_4097).map(|index| (index % 2) as i64).collect();
        let features_4097: Vec<f64> = labels_4097
            .iter()
            .map(|&label| if label == 0 { -1.0 } else { 1.0 })
            .collect();
        let too_many_rows = classification_result(&[features_4097], &labels_4097);
        assert_eq!(
            extract_classification(&too_many_rows).unwrap_err().code,
            ErrorCode::ResourceLimitExceeded
        );

        let rows_4096 = 4096usize;
        let labels_4096: Vec<i64> = (0..rows_4096).map(|index| (index % 2) as i64).collect();
        let features_4096: Vec<f64> = labels_4096
            .iter()
            .map(|&label| if label == 0 { -1.0 } else { 1.0 })
            .collect();
        let max_rows = with_pins(classification_result(&[features_4096], &labels_4096));
        let (pins, mappings) = crate::ml::current_versions(&max_rows);
        let data = extract_classification(&max_rows).unwrap();
        let bytes = train_artifact(data, pins, mappings).unwrap();
        assert!(!bytes.is_empty() && bytes.len() <= MAX_ARTIFACT_BYTES);

        let mut features = vec![vec![1.0; 16], vec![-1.0; 16]];
        let labels = labels_16.clone();
        let schema = Arc::new(Schema::new(vec![
            Field::new("F0", DataType::Float64, true),
            Field::new("F1", DataType::Float64, true),
            Field::new("LABEL", DataType::Int64, true),
        ]));
        let mut null_feature_values = vec![Some(1.0); 16];
        null_feature_values[5] = None;
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Float64Array::from(null_feature_values)) as ArrayRef,
                Arc::new(Float64Array::from(vec![-1.0; 16])) as ArrayRef,
                Arc::new(Int64Array::from(labels.clone())) as ArrayRef,
            ],
        )
        .unwrap();
        let mut null_feature = classification_result(&features, &labels);
        null_feature.schema = Arc::clone(&schema);
        null_feature.batches = vec![batch];
        assert_eq!(
            extract_classification(&null_feature).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );

        let mut null_label_values: Vec<Option<i64>> =
            labels.iter().map(|&label| Some(label)).collect();
        null_label_values[4] = None;
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Float64Array::from(vec![1.0; 16])) as ArrayRef,
                Arc::new(Float64Array::from(vec![-1.0; 16])) as ArrayRef,
                Arc::new(Int64Array::from(null_label_values)) as ArrayRef,
            ],
        )
        .unwrap();
        let mut null_label = classification_result(&features, &labels);
        null_label.schema = schema;
        null_label.batches = vec![batch];
        assert_eq!(
            extract_classification(&null_label).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );

        let string_feature = statement_result(
            vec![
                Field::new("F0", DataType::Utf8, true),
                Field::new("LABEL", DataType::Int64, true),
            ],
            vec![
                Arc::new(StringArray::from(vec!["1.0"; 16])) as ArrayRef,
                Arc::new(Int64Array::from(labels.clone())) as ArrayRef,
            ],
        );
        assert_eq!(
            extract_classification(&string_feature).unwrap_err().code,
            ErrorCode::InvalidValueForType
        );

        let float_label = statement_result(
            vec![
                Field::new("F0", DataType::Float64, true),
                Field::new("LABEL", DataType::Float64, true),
            ],
            vec![
                Arc::new(Float64Array::from(features[0].clone())) as ArrayRef,
                Arc::new(Float64Array::from(
                    labels.iter().map(|&label| label as f64).collect::<Vec<_>>(),
                )) as ArrayRef,
            ],
        );
        assert_eq!(
            extract_classification(&float_label).unwrap_err().code,
            ErrorCode::InvalidValueForType
        );

        let mut non_finite = features.clone();
        non_finite[0][3] = f64::NAN;
        assert_eq!(
            extract_classification(&classification_result(&non_finite, &labels))
                .unwrap_err()
                .code,
            ErrorCode::NumericValueOutOfRange
        );

        let mut bad_labels = labels.clone();
        bad_labels[2] = 2;
        assert_eq!(
            extract_classification(&classification_result(&features, &bad_labels))
                .unwrap_err()
                .code,
            ErrorCode::InvalidParameterValue
        );

        let single_class = vec![0_i64; 16];
        assert_eq!(
            extract_classification(&classification_result(&features, &single_class))
                .unwrap_err()
                .code,
            ErrorCode::InvalidParameterValue
        );
        let single_class = vec![1_i64; 16];
        assert_eq!(
            extract_classification(&classification_result(&features, &single_class))
                .unwrap_err()
                .code,
            ErrorCode::InvalidParameterValue
        );

        features[0][2] = f64::INFINITY;
        assert_eq!(
            extract_classification(&classification_result(&features, &labels))
                .unwrap_err()
                .code,
            ErrorCode::NumericValueOutOfRange
        );
    }

    #[test]
    fn classification_decimal_and_integer_labels_follow_the_strict_type_range() {
        let features = [(0..16)
            .map(|index| if index % 2 == 0 { -1.0 } else { 1.0 })
            .collect::<Vec<f64>>()];
        let labels: Vec<Option<i128>> = (0..16).map(|index| Some((index % 2) as i128)).collect();
        let build = |labels: Vec<Option<i128>>, precision: u8, scale: i8| {
            let decimal = Decimal128Array::from(labels)
                .with_precision_and_scale(precision, scale)
                .unwrap();
            with_pins(statement_result(
                vec![
                    Field::new("F0", DataType::Float64, true),
                    Field::new("LABEL", DataType::Decimal128(precision, scale), true),
                ],
                vec![
                    Arc::new(Float64Array::from(features[0].clone())) as ArrayRef,
                    Arc::new(decimal) as ArrayRef,
                ],
            ))
        };
        let valid = build(labels.clone(), 38, 0);
        let (pins, mappings) = crate::ml::current_versions(&valid);
        let data = extract_classification(&valid).unwrap();
        let bytes = train_artifact(data, pins, mappings).unwrap();
        assert!(!bytes.is_empty());
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        assert!(decode_artifact(&encoded).is_ok());

        let fractional = build(labels.clone(), 38, 2);
        assert_eq!(
            extract_classification(&fractional).unwrap_err().code,
            ErrorCode::InvalidValueForType
        );

        let mut out_of_range = labels.clone();
        out_of_range[3] = Some(i128::from(i64::MAX) + 1);
        let overflow = build(out_of_range, 38, 0);
        assert_eq!(
            extract_classification(&overflow).unwrap_err().code,
            ErrorCode::NumericValueOutOfRange
        );

        let int32_labels = statement_result(
            vec![
                Field::new("F0", DataType::Float64, true),
                Field::new("LABEL", DataType::Int32, true),
            ],
            vec![
                Arc::new(Float64Array::from(features[0].clone())) as ArrayRef,
                Arc::new(datafusion::arrow::array::Int32Array::from(
                    (0..16).map(|i| i % 2).collect::<Vec<_>>(),
                )) as ArrayRef,
            ],
        );
        assert!(extract_classification(&int32_labels).is_ok());
    }

    #[test]
    fn classification_artifact_decode_rejects_broken_versions_dims_and_values() {
        for encoded in [
            "",
            "%%%",
            "e30",
            "AAAA",
            &base64::engine::general_purpose::STANDARD.encode(vec![b'x'; MAX_ARTIFACT_BYTES + 1]),
        ] {
            assert_eq!(
                decode_artifact(encoded).unwrap_err().code,
                ErrorCode::InvalidParameterValue
            );
        }
        let (columns, labels) = binary_dataset(40);
        let (valid, _, _) = train_dataset(&columns, &labels);
        let encode = |artifact: &ClassificationArtifact| {
            base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(artifact).unwrap())
        };

        let mut artifact = valid.clone();
        artifact.format = "other".into();
        assert_eq!(
            decode_artifact(&encode(&artifact)).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );
        let mut artifact = valid.clone();
        artifact.version = 2;
        assert_eq!(
            decode_artifact(&encode(&artifact)).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );
        let mut artifact = valid.clone();
        artifact.season_length = 2;
        assert_eq!(
            decode_artifact(&encode(&artifact)).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );
        let mut artifact = valid.clone();
        artifact.means.pop();
        assert_eq!(
            decode_artifact(&encode(&artifact)).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );
        let mut artifact = valid.clone();
        artifact.std_devs[0] = -1.0;
        assert_eq!(
            decode_artifact(&encode(&artifact)).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );
        let mut artifact = valid.clone();
        artifact.std_devs[0] = 0.0;
        artifact.coefficients[0] = 1.0;
        assert_eq!(
            decode_artifact(&encode(&artifact)).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );
        let mut artifact = valid.clone();
        artifact.coefficients[0] = f64::INFINITY;
        assert_eq!(
            decode_artifact(&encode(&artifact)).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );
        let mut artifact = valid.clone();
        artifact.intercept = f64::NAN;
        assert_eq!(
            decode_artifact(&encode(&artifact)).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );
        let mut artifact = valid.clone();
        artifact.pinned.clear();
        assert_eq!(
            decode_artifact(&encode(&artifact)).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );
        let mut artifact = valid.clone();
        artifact.pinned[0].table_uuid.clear();
        assert_eq!(
            decode_artifact(&encode(&artifact)).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );
        let mut artifact = valid.clone();
        artifact.mapping_pins[0].namespace.clear();
        assert_eq!(
            decode_artifact(&encode(&artifact)).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );
        let mut value = serde_json::to_value(&valid).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .insert("rows".into(), serde_json::json!([]));
        let unknown_field =
            base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&value).unwrap());
        assert_eq!(
            decode_artifact(&unknown_field).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );
    }

    #[test]
    fn classification_pins_and_feature_dimensions_must_match() {
        let (columns, labels) = binary_dataset(40);
        let (artifact, select, _) = train_dataset(&columns, &labels);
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

        assert_eq!(
            build_result(&artifact, &[1.0], &select).unwrap_err().code,
            ErrorCode::InvalidParameterValue
        );
        assert_eq!(
            build_result(&artifact, &[1.0, 2.0, 3.0], &select)
                .unwrap_err()
                .code,
            ErrorCode::InvalidParameterValue
        );
        assert_eq!(
            build_result(&artifact, &[1.0, f64::NAN], &select)
                .unwrap_err()
                .code,
            ErrorCode::NumericValueOutOfRange
        );
    }

    #[test]
    fn classification_numerical_stability_handles_offsets_and_rejects_overflow() {
        let rows = 40usize;
        let mut feature_0 = Vec::with_capacity(rows);
        let mut feature_1 = Vec::with_capacity(rows);
        let labels: Vec<i64> = (0..rows).map(|index| (index % 2) as i64).collect();
        for (index, &label) in labels.iter().enumerate() {
            let sign = if label == 0 { -1.0 } else { 1.0 };
            feature_0.push(1e12 + 2.0 * sign + 0.05 * (index as f64 * 0.73).sin());
            feature_1.push(1e-6 * 3.0 * sign + 1e-8 * (index as f64 * 0.37).cos());
        }
        let (artifact, select, _) = train_dataset(&[feature_0, feature_1], &labels);
        assert!(artifact.means[0] > 1e11);
        assert!(
            artifact
                .std_devs
                .iter()
                .all(|value| value.is_finite() && *value > 0.0)
        );
        assert!(artifact.coefficients.iter().all(|value| value.is_finite()));
        let (_, p0_pos, p1_pos, importances) = infer(&artifact, &select, &[1e12 + 2.0, 3e-6]);
        let (class_neg, _, p1_neg, _) = infer(&artifact, &select, &[1e12 - 2.0, -3e-6]);
        assert!(p0_pos.is_finite() && p1_pos.is_finite());
        assert!((p0_pos + p1_pos - 1.0).abs() < 1e-12);
        assert!(p1_pos > 0.5 && p1_neg < 0.5);
        assert_eq!(class_neg, 0);
        assert_eq!(importances.len(), 2);
        assert!((importances.iter().sum::<f64>() - 1.0).abs() < 1e-12);

        let mut overflow_features = vec![vec![0.0; 32], vec![1.0; 32]];
        for (index, value) in overflow_features[0].iter_mut().enumerate() {
            *value = if index % 2 == 0 { f64::MAX } else { -f64::MAX };
        }
        let overflow_labels: Vec<i64> = (0..32).map(|index| (index % 2) as i64).collect();
        let overflow_select =
            with_pins(classification_result(&overflow_features, &overflow_labels));
        let data = extract_classification(&overflow_select).unwrap();
        let (pins, mappings) = crate::ml::current_versions(&overflow_select);
        assert_eq!(
            train_artifact(data, pins, mappings).unwrap_err().code,
            ErrorCode::NumericValueOutOfRange
        );

        let mut overflow_artifact = artifact.clone();
        overflow_artifact.means[0] = f64::MAX;
        overflow_artifact.std_devs[0] = 1.0;
        overflow_artifact.coefficients[0] = 1.0;
        assert_eq!(
            build_result(&overflow_artifact, &[-f64::MAX, 0.0], &select)
                .unwrap_err()
                .code,
            ErrorCode::NumericValueOutOfRange
        );
    }

    #[test]
    fn classification_preserves_feature_order_and_importances() {
        let (columns, labels) = feature_order_dataset(48);
        let (artifact, select, _) = train_dataset(&columns, &labels);
        assert!(artifact.means[0] > 5.0);
        assert!(artifact.means[1] < -1.0);
        assert_eq!(artifact.coefficients.len(), 2);
        let (class_1, p0_1, p1_1, importances) = infer(&artifact, &select, &[12.0, -5.0]);
        let (class_0, _, p1_0, _) = infer(&artifact, &select, &[8.0, -5.0]);
        assert_eq!(class_1, 1);
        assert_eq!(class_0, 0);
        assert!(p1_1 > 0.5 && p1_0 < 0.5);
        assert!((p0_1 + p1_1 - 1.0).abs() < 1e-12);
        assert_eq!(importances.len(), 2);
        assert!(importances[0] > importances[1] * 5.0);
        assert!((importances.iter().sum::<f64>() - 1.0).abs() < 1e-12);
        assert!((0..artifact.coefficients.len()).all(|index| {
            let expected = artifact.coefficients[index].abs()
                / artifact
                    .coefficients
                    .iter()
                    .map(|value| value.abs())
                    .sum::<f64>();
            (importances[index] - expected).abs() < 1e-12
        }));
    }

    #[test]
    fn classification_supports_sixteen_features_and_rejects_more() {
        let rows = 32usize;
        let labels: Vec<i64> = (0..rows).map(|index| (index % 2) as i64).collect();
        let mut columns = Vec::with_capacity(16);
        for feature in 0..15 {
            let mut column = Vec::with_capacity(rows);
            for index in 0..rows {
                let sign = if (index + feature * 3) % 4 < 2 {
                    1.0
                } else {
                    -1.0
                };
                column.push(sign + 0.01 * feature as f64);
            }
            columns.push(column);
        }
        columns.push(
            labels
                .iter()
                .map(|&label| if label == 0 { -2.0 } else { 2.0 })
                .collect(),
        );
        let (artifact, select, _) = train_dataset(&columns, &labels);
        assert_eq!(artifact.coefficients.len(), 16);
        assert_eq!(artifact.means.len(), 16);
        assert_eq!(artifact.std_devs.len(), 16);
        let features: Vec<f64> = (0..16)
            .map(|feature| if feature == 15 { 2.0 } else { 0.5 })
            .collect();
        let (class, p0, p1, importances) = infer(&artifact, &select, &features);
        assert_eq!(importances.len(), 16);
        assert!(
            importances
                .iter()
                .all(|value| value.is_finite() && *value >= 0.0)
        );
        assert!((importances.iter().sum::<f64>() - 1.0).abs() < 1e-12);
        assert_eq!(class, i64::from(p1 >= 0.5));
        assert!((p0 + p1 - 1.0).abs() < 1e-12);
    }

    #[test]
    fn classification_two_hundred_row_holdout_regression_meets_acceptance() {
        let EvaluationDataset {
            train_columns,
            train_labels,
            evaluation_rows: eval_rows,
            evaluation_labels: eval_labels,
        } = evaluation_dataset();
        assert_eq!(train_labels.len(), 800);
        assert_eq!(eval_rows.len(), 200);
        let (artifact, select, _) = train_dataset(&train_columns, &train_labels);

        for (feature, column) in train_columns.iter().enumerate() {
            let (mean, std) = feature_mean_std(column);
            assert!(
                (artifact.means[feature] - mean).abs() < 1e-9,
                "mean must be computed from the 800 training rows only"
            );
            assert!(
                (artifact.std_devs[feature] - std).abs() < 1e-9,
                "std must be computed from the 800 training rows only"
            );
        }

        let mut correct = 0usize;
        let mut class_one = 0usize;
        for (row, label) in eval_rows.iter().zip(&eval_labels) {
            let (predicted, p0, p1, importances) = infer(&artifact, &select, row);
            assert!((p0 + p1 - 1.0).abs() <= 1e-6);
            assert!((0.0..=1.0).contains(&p0) && (0.0..=1.0).contains(&p1));
            assert_eq!(predicted, i64::from(p1 >= 0.5));
            assert_eq!(importances.len(), 2);
            assert!(
                importances
                    .iter()
                    .all(|value| value.is_finite() && (0.0..=1.0).contains(value))
            );
            if predicted == *label {
                correct += 1;
            }
            if *label == 1 {
                class_one += 1;
            }
        }
        let accuracy = correct as f64 / eval_labels.len() as f64;
        let majority =
            class_one.max(eval_labels.len() - class_one) as f64 / eval_labels.len() as f64;
        println!(
            "classification holdout accuracy={correct}/{} ({accuracy:.3}), majority={majority:.3}",
            eval_labels.len()
        );
        assert!(accuracy >= 0.85, "accuracy {accuracy} < 0.85");
        assert!(majority > 0.5 - 1e-12);
        assert!(accuracy > majority);
    }
}
