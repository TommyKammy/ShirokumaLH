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
