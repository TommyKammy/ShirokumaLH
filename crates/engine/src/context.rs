//! 実行者の文脈を返すコンテキスト関数（仕様書 §5.1）。値は文の開始時に確定し、制御プレーンから受け取る。
//!
//! ポリシー本体は、ビューやマッピングテーブルの中で評価されても、常に元の実行者の文脈で評価する
//! （invoker。仕様書 §4.3の11・12）。同じ文のすべてのセッション（利用者・ポリシー・ビューの定義）に、
//! 同じ値の関数を登録することで、入れ子になっても実行者が変わらない。

use std::collections::BTreeSet;
use std::sync::Arc;

use datafusion::arrow::array::{Array, ArrayRef, BooleanArray, StringArray};
use datafusion::arrow::compute::cast;
use datafusion::arrow::datatypes::DataType;
use datafusion::common::{Result, ScalarValue};
use datafusion::logical_expr::{
    ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, TypeSignature,
    Volatility,
};
use datafusion::prelude::SessionContext;
use serde::{Deserialize, Serialize};

/// 文の実行者の文脈。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityContext {
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub functions: std::collections::BTreeMap<String, shirokuma_contracts::scope::SqlFunction>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub ranges: std::collections::BTreeMap<String, SequenceBlock>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub sequences: std::collections::BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub protected_function: bool,
    #[serde(default)]
    pub formats: std::collections::BTreeMap<String, String>,
    pub user: String,
    /// 主ロール（`CURRENT_ROLE()`）。
    pub role: String,
    /// 有効なロールの集合（継承を含む）。`IS_ROLE_IN_SESSION()` に使う。
    #[serde(default)]
    pub roles: Vec<String>,
}

impl Default for SecurityContext {
    fn default() -> Self {
        SecurityContext {
            ranges: Default::default(),
            sequences: Default::default(),
            functions: Default::default(),
            protected_function: false,
            formats: Default::default(),
            user: String::new(),
            role: "PUBLIC".into(),
            roles: vec!["PUBLIC".into()],
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct ConstString {
    name: &'static str,
    aliases: Vec<String>,
    value: String,
    signature: Signature,
}

impl ScalarUDFImpl for ConstString {
    fn name(&self) -> &str {
        self.name
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(DataType::Utf8)
    }

    fn invoke_with_args(&self, _args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        Ok(ColumnarValue::Scalar(ScalarValue::Utf8(Some(
            self.value.clone(),
        ))))
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct RoleInSession {
    aliases: Vec<String>,
    roles: BTreeSet<String>,
    signature: Signature,
}

impl ScalarUDFImpl for RoleInSession {
    fn name(&self) -> &str {
        "is_role_in_session"
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(DataType::Boolean)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        match &args.args[0] {
            ColumnarValue::Scalar(v) => {
                let name = match v {
                    ScalarValue::Utf8(s) | ScalarValue::LargeUtf8(s) | ScalarValue::Utf8View(s) => {
                        s.clone()
                    }
                    _ => None,
                };
                Ok(ColumnarValue::Scalar(ScalarValue::Boolean(
                    name.map(|n| self.roles.contains(&n)),
                )))
            }
            ColumnarValue::Array(a) => {
                let strings: ArrayRef = cast(a, &DataType::Utf8)?;
                let strings = strings
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| {
                        datafusion::error::DataFusionError::Internal("expected strings".into())
                    })?;
                let out: BooleanArray = (0..strings.len())
                    .map(|i| (!strings.is_null(i)).then(|| self.roles.contains(strings.value(i))))
                    .collect();
                Ok(ColumnarValue::Array(Arc::new(out)))
            }
        }
    }
}

fn const_string(name: &'static str, value: &str) -> ScalarUDF {
    ScalarUDF::new_from_impl(ConstString {
        name,
        aliases: vec![name.to_ascii_uppercase()],
        value: value.to_string(),
        signature: Signature::new(TypeSignature::Nullary, Volatility::Stable),
    })
}

/// セッションにコンテキスト関数を登録する。
pub fn register(ctx: &SessionContext, security: &SecurityContext) {
    crate::formats::register(ctx, &security.formats);
    for id in security.sequences.keys() {
        ctx.register_udf(ScalarUDF::new_from_impl(NextVal {
            name: format!("__lh_next_{id}"),
            block: security.ranges.get(id).cloned(),
            signature: Signature::exact(vec![DataType::Int64], Volatility::Volatile),
        }));
    }
    ctx.register_udf(const_string("current_role", &security.role));
    ctx.register_udf(const_string("current_user", &security.user));
    let mut roles: BTreeSet<String> = security.roles.iter().cloned().collect();
    roles.insert(security.role.clone());
    ctx.register_udf(ScalarUDF::new_from_impl(RoleInSession {
        aliases: vec!["IS_ROLE_IN_SESSION".into()],
        roles,
        signature: Signature::string(1, Volatility::Stable),
    }));
}

/// The cursor belongs to the execution, shared by all sessions for its views and policies.
/// Durable plans contain only sequence identities. A fresh range is attached at execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SequenceBlock(
    String,
    String,
    u32,
    #[serde(skip)] Arc<std::sync::atomic::AtomicU32>,
);

impl SequenceBlock {
    pub fn new(first: i64, step: i64, count: u32) -> Self {
        Self(
            first.to_string(),
            step.to_string(),
            count,
            Default::default(),
        )
    }
}

impl PartialEq for SequenceBlock {
    fn eq(&self, other: &Self) -> bool {
        (&self.0, &self.1, self.2) == (&other.0, &other.1, other.2)
    }
}
impl Eq for SequenceBlock {}
impl std::hash::Hash for SequenceBlock {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (&self.0, &self.1, self.2).hash(state);
    }
}

const SEQUENCE_EXHAUSTED_MESSAGE: &str = "The sequence is exhausted.";

fn sequence_exhausted() -> datafusion::common::DataFusionError {
    datafusion::common::DataFusionError::External(Box::new(crate::error::EngineError::new(
        crate::error::ErrorCode::SequenceExhausted,
        SEQUENCE_EXHAUSTED_MESSAGE,
    )))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct NextVal {
    name: String,
    block: Option<SequenceBlock>,
    signature: Signature,
}

impl ScalarUDFImpl for NextVal {
    fn name(&self) -> &str {
        &self.name
    }
    fn signature(&self) -> &Signature {
        &self.signature
    }
    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Int64)
    }
    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        use std::sync::atomic::Ordering::Relaxed;
        let exhausted = || sequence_exhausted();
        let SequenceBlock(first, step, count, cursor) =
            self.block.as_ref().ok_or_else(exhausted)?;
        let n = u32::try_from(args.number_rows).map_err(|_| exhausted())?;
        let offset = cursor
            .try_update(Relaxed, Relaxed, |i| {
                i.checked_add(n).filter(|end| end <= count)
            })
            .map_err(|_| exhausted())?;
        let first = first.parse::<i64>().map_err(|_| exhausted())?;
        let step = step.parse::<i64>().map_err(|_| exhausted())?;
        let values = (offset..offset + n)
            .map(|i| {
                i64::try_from(i128::from(first) + i128::from(step) * i128::from(i))
                    .map_err(|_| exhausted())
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(ColumnarValue::Array(Arc::new(
            datafusion::arrow::array::Int64Array::from(values),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{EngineError, ErrorCode};
    use datafusion::arrow::datatypes::Field;
    use datafusion::config::ConfigOptions;

    fn next(block: Option<SequenceBlock>) -> NextVal {
        NextVal {
            name: "__lh_next_test".into(),
            block,
            signature: Signature::exact(vec![DataType::Int64], Volatility::Volatile),
        }
    }

    fn args(rows: usize) -> ScalarFunctionArgs {
        let field = Arc::new(Field::new("value", DataType::Int64, true));
        ScalarFunctionArgs {
            args: vec![ColumnarValue::Scalar(ScalarValue::Int64(Some(0)))],
            arg_fields: vec![Arc::clone(&field)],
            number_rows: rows,
            return_field: field,
            config_options: Arc::new(ConfigOptions::default()),
        }
    }

    fn exhausted(error: datafusion::common::DataFusionError) -> EngineError {
        assert!(matches!(
            error,
            datafusion::common::DataFusionError::External(_)
        ));
        let error = EngineError::from(error);
        assert_eq!(error.code, ErrorCode::SequenceExhausted);
        assert_eq!(error.message, SEQUENCE_EXHAUSTED_MESSAGE);
        error
    }

    #[test]
    fn shortage_is_reported_and_does_not_consume_partial_values() {
        let next = next(Some(SequenceBlock::new(9223372036854775806, 1, 2)));
        exhausted(next.invoke_with_args(args(3)).unwrap_err());

        let ColumnarValue::Array(values) = next.invoke_with_args(args(2)).unwrap() else {
            panic!("expected an array");
        };
        let values = values
            .as_any()
            .downcast_ref::<datafusion::arrow::array::Int64Array>()
            .unwrap();
        assert_eq!(values.values(), &[9223372036854775806, 9223372036854775807]);
        exhausted(next.invoke_with_args(args(1)).unwrap_err());
    }

    #[test]
    fn missing_allocation_is_reported_as_sequence_exhaustion() {
        let next = next(None);
        exhausted(next.invoke_with_args(args(1)).unwrap_err());
    }
}
