//! 監査表の内部プロファイルを、履歴を読む時点の実行者に開示できる形にする（§8.5）。
//! 2 引数目は制御プレーンが束縛した境界 ID と所有ロール ID の組。履歴の実行者名や当時の権限は使わない。

use std::collections::BTreeSet;
use std::sync::Arc;

use datafusion::arrow::array::{ArrayRef, AsArray, Int64Array, StringArray};
use datafusion::arrow::datatypes::DataType;
use datafusion::common::{Result, ScalarValue, exec_err};
use datafusion::logical_expr::{ColumnarValue, Volatility, create_udf};
use datafusion::prelude::SessionContext;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
enum Profile {
    Plan {
        nodes: Vec<Node>,
        #[serde(skip_serializing)]
        truncated: bool,
    },
    Legacy {
        route: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        operation_state: Option<String>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Node {
    op: String,
    depth: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    rows: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<u64>,
    // 欠落はパースエラー。所有者なしを意味するのは明示した [] だけ。
    #[serde(skip_serializing)]
    owners: Vec<String>,
    #[serde(skip_serializing)]
    elapsed_ns: Option<u64>,
    #[serde(skip_serializing)]
    spill_bytes: Option<u64>,
}

fn valid_id(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

type Roles<'a> = BTreeSet<&'a str>;

fn role_ids(csv: &str) -> Option<Roles<'_>> {
    if csv.is_empty() {
        return Some(BTreeSet::new());
    }
    csv.split(',').map(|s| valid_id(s).then_some(s)).collect()
}

// 失敗時は元の JSON に戻さない。可視性が証明できない行だけを NULL にする。
fn visible(raw: &str, roles: &Roles<'_>) -> Option<(Profile, Option<i64>)> {
    let mut profile = serde_json::from_str::<Profile>(raw).ok()?;
    let total = match &mut profile {
        Profile::Legacy {
            route,
            operation_state,
        } => {
            match (route.as_str(), operation_state.as_deref()) {
                ("control" | "warehouse", None) => {}
                (
                    "control",
                    Some(
                        "RUNNING"
                        | "PUBLISH_PENDING"
                        | "CHANGED_UNPUBLISHED"
                        | "COMMITTED"
                        | "FAILED"
                        | "ENDED_UNPUBLISHED"
                        | "UNKNOWN",
                    ),
                ) => {}
                _ => return None,
            }
            None
        }
        Profile::Plan { nodes, truncated } => {
            let mut complete = !*truncated;
            let mut hidden = None;
            let mut previous = 0;
            let mut measured = false;
            let mut sum = Some(0_i64);
            // 保存順は深さ優先。隠した境界の配下では、子の owners だけを信頼しない。
            for mut node in std::mem::take(nodes) {
                if node.depth > previous + 1 || !node.owners.iter().all(|o| valid_id(o)) {
                    return None;
                }
                previous = node.depth;
                if hidden.is_some_and(|depth| node.depth > depth) {
                    continue;
                }
                if !node.owners.iter().all(|o| roles.contains(o.as_str())) {
                    hidden = Some(node.depth);
                    complete = false;
                    continue;
                }
                hidden = None;
                node.op = crate::profile::operator(&node.op).to_owned();
                if let Some(bytes) = node.bytes {
                    measured = true;
                    sum = sum.and_then(|n| n.checked_add(i64::try_from(bytes).ok()?));
                }
                nodes.push(node);
            }
            if complete && measured { sum } else { None }
        }
    };
    Some((profile, total))
}

pub(crate) fn operator_stats(
    raw: &str,
    owners: &shirokuma_contracts::result::ResultSet,
    id: &str,
) -> Option<shirokuma_contracts::result::ResultSet> {
    use shirokuma_contracts::result::{
        ColumnType::{Int, Text},
        ResultSet, Value,
    };
    let roles = owners
        .rows
        .iter()
        .filter_map(|row| match row.first() {
            Some(Value::Text(key)) => Some(key.as_str()),
            _ => None,
        })
        .collect();
    let (Profile::Plan { nodes, .. }, _) = visible(raw, &roles)? else {
        return None;
    };
    let mut result = ResultSet::new(&[
        ("QUERY_ID", Text),
        ("STEP_ID", Int),
        ("OPERATOR_ID", Int),
        ("PARENT_ID", Int),
        ("OPERATOR_TYPE", Text),
        ("OUTPUT_ROWS", Int),
        ("BYTES_SCANNED", Int),
        ("ELAPSED_NS", Int),
        ("SPILL_BYTES", Int),
        ("OPERATOR_STATISTICS", Text),
    ]);
    let mut parents = Vec::new();
    let number = |n: Option<u64>| {
        n.and_then(|x| i64::try_from(x).ok())
            .map_or(Value::Null, Value::Int)
    };
    for (i, node) in nodes.into_iter().enumerate() {
        parents.truncate(node.depth as usize);
        let at = i as i64;
        let stats = serde_json::json!({"output_rows":node.rows,"bytes_scanned":node.bytes,"elapsed_ns":node.elapsed_ns,"spill_bytes":node.spill_bytes});
        result.push(vec![
            id.into(),
            1i64.into(),
            at.into(),
            parents.last().copied().map_or(Value::Null, Value::Int),
            node.op.into(),
            number(node.rows),
            number(node.bytes),
            number(node.elapsed_ns),
            number(node.spill_bytes),
            stats.to_string().into(),
        ]);
        parents.push(at);
    }
    Some(result)
}

const REDACTED: &str = "An error occurred while evaluating a protected object.";
const PROTECTED: &str = "Protected query failed.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProtectedError {
    error_owners: Vec<String>,
}

fn error_text(raw: &str, roles: Option<&Roles<'_>>) -> Option<&'static str> {
    // 成功時のプロファイルと旧形式は、呼び出し元で error_code にフォールバックする。
    let has_key = match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(value) => value.get("error_owners").is_some(),
        Err(_) => raw.contains(r#""error_owners""#),
    };
    if !has_key {
        return None;
    }
    // 重複キーや余分な値を含め、所有権を証明できない場合は必ず伏せる。
    let allowed = roles.is_some_and(|ids| {
        serde_json::from_str::<ProtectedError>(raw).is_ok_and(|e| {
            !e.error_owners.is_empty() && e.error_owners.iter().all(|s| ids.contains(s.as_str()))
        })
    });
    Some(if allowed { PROTECTED } else { REDACTED })
}

#[derive(Clone, Copy)]
enum Output {
    Profile,
    Plan,
    Bytes,
    Error,
}

fn text(raw: &str, roles: Option<&Roles<'_>>, output: Output) -> Option<String> {
    if matches!(output, Output::Error) {
        return error_text(raw, roles).map(str::to_owned);
    }
    let (mut profile, _) = visible(raw, roles?)?;
    if matches!(output, Output::Plan) {
        let Profile::Plan { nodes, .. } = &mut profile else {
            return None;
        };
        for node in nodes {
            node.rows = None;
            node.bytes = None;
        }
    }
    serde_json::to_string(&profile).ok()
}

fn invoke(args: &[ColumnarValue], output: Output) -> Result<ColumnarValue> {
    let [profiles, roles] = args else {
        return exec_err!("Expected a profile and role IDs");
    };
    // 同じロール集合を全行に適用する。列による行ごとのロール指定は受け付けない。
    let roles = match roles {
        ColumnarValue::Scalar(
            ScalarValue::Utf8(Some(s))
            | ScalarValue::Utf8View(Some(s))
            | ScalarValue::LargeUtf8(Some(s)),
        ) => role_ids(s),
        _ => None,
    };
    let array = profiles.to_array(1)?;
    let Some(input) = array.as_string_opt::<i32>() else {
        return exec_err!("Expected a text profile");
    };
    let result: ArrayRef = if matches!(output, Output::Bytes) {
        Arc::new(Int64Array::from_iter(
            input.iter().map(|raw| visible(raw?, roles.as_ref()?)?.1),
        ))
    } else {
        Arc::new(StringArray::from_iter(
            input.iter().map(|raw| text(raw?, roles.as_ref(), output)),
        ))
    };
    if matches!(profiles, ColumnarValue::Scalar(_)) {
        Ok(ColumnarValue::Scalar(ScalarValue::try_from_array(
            &result, 0,
        )?))
    } else {
        Ok(ColumnarValue::Array(result))
    }
}

pub fn register(ctx: &SessionContext) {
    for (name, ty, output) in [
        ("__shirokuma_profile", DataType::Utf8, Output::Profile),
        ("__shirokuma_plan", DataType::Utf8, Output::Plan),
        ("__shirokuma_bytes", DataType::Int64, Output::Bytes),
        ("__shirokuma_error", DataType::Utf8, Output::Error),
    ] {
        ctx.register_udf(create_udf(
            name,
            vec![DataType::Utf8, DataType::Utf8],
            ty,
            Volatility::Immutable,
            Arc::new(move |args| invoke(args, output)),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use datafusion::arrow::array::{Array, RecordBatch};
    use datafusion::arrow::datatypes::Int64Type;
    use serde_json::{Value, json};

    const OUTER: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const INNER: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    const OTHER: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";

    fn read(raw: &Value, roles: &str) -> Option<(Value, Option<i64>)> {
        let (p, bytes) = visible(&raw.to_string(), &role_ids(roles)?)?;
        Some((serde_json::to_value(p).unwrap(), bytes))
    }

    #[test]
    fn each_boundary_requires_all_current_owners() {
        let mut plan = json!({"nodes":[
            {"op":"ProjectionExec","depth":0,"rows":2,"owners":[]},
            {"op":"FilterExec","depth":1,"rows":3,"owners":[OUTER]},
            {"op":"IcebergTableScan","depth":2,"rows":41,"bytes":72,"owners":[OUTER,INNER]},
            {"op":"DataSourceExec","depth":1,"bytes":5,"owners":[]}
        ],"truncated":false});
        let public = json!({"nodes":[
            {"op":"ProjectionExec","depth":0,"rows":2},
            {"op":"DataSourceExec","depth":1,"bytes":5}
        ]});
        let nonowner = read(&plan, OTHER).unwrap();
        assert_eq!(nonowner, (public.clone(), None));
        assert_eq!(read(&plan, INNER).unwrap(), nonowner);
        let (outer, total) = read(&plan, OUTER).unwrap();
        assert_eq!(outer["nodes"].as_array().unwrap().len(), 3);
        assert_eq!(total, None);
        let both = format!("{INNER},{OUTER}");
        let (all, total) = read(&plan, &both).unwrap();
        assert_eq!(
            all["nodes"][2],
            json!({"op":"IcebergTableScan","depth":2,"rows":41,"bytes":72})
        );
        assert_eq!(total, Some(77));
        assert!(!all.to_string().contains("owners"));
        plan["truncated"] = json!(true);
        assert_eq!(read(&plan, &both).unwrap(), (all, None));
        plan["nodes"][2]["owners"] = json!([]);
        assert_eq!(read(&plan, OTHER).unwrap(), (public, None));
    }

    #[test]
    fn legacy_and_malformed_data_never_return_raw_text() {
        for safe in [
            json!({"route":"control","operation_state":"COMMITTED"}),
            json!({"route":"control"}),
            json!({"route":"warehouse"}),
        ] {
            assert_eq!(read(&safe, OUTER).unwrap(), (safe, None));
        }
        for invalid in [
            json!({"route":"control","operation_state":"PRIVATE"}),
            json!({"route":"control","sql":"secret"}),
            json!({"nodes":[{"op":"FilterExec","depth":0}],"truncated":false}),
            json!({"nodes":[{"op":"FilterExec","owners":[""],"depth":0}],"truncated":false}),
            json!({"nodes":[{"op":"FilterExec","owners":[],"depth":5}],"truncated":false}),
            json!({"nodes":[]}),
            json!("raw SQL"),
        ] {
            assert!(read(&invalid, OUTER).is_none());
        }
        for malformed in [
            "ADMIN",
            "0123456789ABCDEF0123456789ABCDEF",
            &format!("{INNER},"),
        ] {
            assert!(role_ids(malformed).is_none());
        }
        let value =
            json!({"nodes":[{"op":"secret_table","depth":0,"owners":[]}],"truncated":false});
        assert_eq!(
            read(&value, OTHER).unwrap(),
            (json!({"nodes":[{"op":"OtherExec","depth":0}]}), None)
        );
    }

    #[test]
    fn errors_require_a_nonempty_proof_for_every_owner() {
        let roles = role_ids(OUTER).unwrap();
        let id_list = format!("{OUTER},{INNER}");
        let full = role_ids(&id_list).unwrap();
        let proof = json!({"error_owners":[OUTER, INNER]}).to_string();
        assert_eq!(error_text(&proof, Some(&full)), Some(PROTECTED));
        assert_eq!(error_text(&proof, Some(&roles)), Some(REDACTED));
        assert_eq!(error_text(&proof, None), Some(REDACTED));
        assert!(text(&proof, Some(&full), Output::Profile).is_none());
        assert!(text(r#"{"route":"control"}"#, Some(&full), Output::Plan).is_none());
        assert!(error_text(r#"{"route":"control"}"#, Some(&full)).is_none());
        for invalid in [
            r#"{"error_owners":[]}"#,
            r#"{"error_owners":null}"#,
            r#"{"error_owners":["invalid"]}"#,
            r#"{"error_owners":"private"}"#,
            r#"{"error_owners":["#,
            &format!(r#"{{"error_owners":[],"error_owners":["{OUTER}"]}}"#),
        ] {
            assert_eq!(error_text(invalid, Some(&full)), Some(REDACTED));
        }
    }

    #[tokio::test]
    async fn registered_udfs_preserve_zero_nulls_and_invalid_rows() {
        let ctx = SessionContext::new();
        register(&ctx);
        let data = json!({"nodes":[{"op":"IcebergTableScan","depth":0,"bytes":0,"owners":[OUTER]}],"truncated":false}).to_string();
        let error = json!({"error_owners":[INNER,OUTER]}).to_string();
        let column = StringArray::from(vec![
            Some(data.as_str()),
            None,
            Some("bad json"),
            Some(&error),
        ]);
        let batch =
            RecordBatch::try_from_iter([("profile", Arc::new(column) as ArrayRef)]).unwrap();
        ctx.register_batch("history", batch).unwrap();
        let sql = format!(
            "SELECT __shirokuma_profile(profile,'{OUTER}'), __shirokuma_bytes(profile,'{OUTER}'),
             __shirokuma_plan(profile,'{OUTER}'), __shirokuma_error(profile,'{OUTER}') FROM history"
        );
        let batches = ctx.sql(&sql).await.unwrap().collect().await.unwrap();
        let output = &batches[0];
        let profiles = output.column(0).as_string::<i32>();
        let bytes = output.column(1).as_primitive::<Int64Type>();
        assert!(!profiles.value(0).contains(OUTER));
        assert_eq!(profiles.null_count(), 3);
        assert_eq!(
            bytes.iter().collect::<Vec<_>>(),
            vec![Some(0), None, None, None]
        );
        let plans = output.column(2).as_string::<i32>();
        assert_eq!(
            serde_json::from_str::<Value>(plans.value(0)).unwrap(),
            json!({"nodes":[{"op":"IcebergTableScan","depth":0}]})
        );
        assert_eq!(plans.null_count(), 3);
        let errors = output.column(3).as_string::<i32>();
        assert_eq!(errors.null_count(), 3);
        assert_eq!(errors.value(3), REDACTED);
    }
}
