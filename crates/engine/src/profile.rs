//! 履歴に保存する物理プラン。説明文・式・オブジェクト名・メトリクスのラベルは記録しない。
//! 所有者の照合は読むたびに行う。実行時の BarrierExec.visible で開示を固定しない。
use std::collections::BTreeMap;
use std::sync::Arc;

use datafusion::physical_plan::{ExecutionPlan, metrics::MetricValue};
use serde::Serialize;

use crate::barrier::BarrierExec;
use crate::cancel;

// base64 にしてもヘッダー 8 KiB に収まるよう、外枠と区切りの分も引く。
const MAX_JSON: usize = 6 * 1024;
const OWNER_BYTES: usize = 67; // 引用符 + 64 桁 + カンマ
const ENVELOPE: usize = r#"{"nodes":[],"truncated":false}"#.len();

#[derive(Serialize)]
struct Node<'a> {
    op: &'a str,
    depth: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    rows: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    elapsed_ns: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    spill_bytes: Option<usize>,
    owners: &'a [String],
}

// 拡張演算子の name() は任意の文字列を返せる。未知の名前は形が似ていても保存しない。
pub(crate) fn operator(name: &str) -> &str {
    match name {
        "Protected"
        | "AggregateExec"
        | "AnalyzeExec"
        | "BoundedWindowAggExec"
        | "BufferExec"
        | "CoalesceBatchesExec"
        | "CoalescePartitionsExec"
        | "CooperativeExec"
        | "CrossJoinExec"
        | "DataSinkExec"
        | "DataSourceExec"
        | "EmptyExec"
        | "ExplainExec"
        | "FilterExec"
        | "GlobalLimitExec"
        | "HashJoinExec"
        | "HotCountExec"
        | "IcebergCommitExec"
        | "IcebergMetadataScan"
        | "IcebergTableScan"
        | "ParallelIcebergScan"
        | "IcebergWriteExec"
        | "InterleaveExec"
        | "LazyMemoryExec"
        | "LocalLimitExec"
        | "NestedLoopJoinExec"
        | "PartialSortExec"
        | "PartitionedTopKExec"
        | "PiecewiseMergeJoinExec"
        | "PlaceholderRowExec"
        | "ProjectionExec"
        | "RecursiveQueryExec"
        | "RepartitionExec"
        | "ScalarSubqueryExec"
        | "SortExec"
        | "SortMergeJoinExec"
        | "SortPreservingMergeExec"
        | "StreamingTableExec"
        | "SymmetricHashJoinExec"
        | "UnionExec"
        | "UnnestExec"
        | "WindowAggExec"
        | "WorkTableExec" => name,
        "SortExec(TopK)" => "SortExec",
        _ => "OtherExec",
    }
}

fn measurements(
    plan: &Arc<dyn ExecutionPlan>,
    scan: Option<(u64, u64)>,
) -> (Option<u64>, Option<u64>) {
    // Iceberg では実際に読み出した Arrow バッチの行数とメモリ量。ファイルサイズで代用しない。
    if let Some((rows, bytes)) = scan {
        return (Some(rows), Some(bytes));
    }
    let Some(metrics) = plan.metrics() else {
        return (None, None);
    };
    let bytes = metrics
        .sum(|m| matches!(m.value(), MetricValue::Count { name, .. } if name == "bytes_scanned"));
    (
        metrics.output_rows().map(|v| v as u64),
        bytes.map(|v| v.as_usize() as u64),
    )
}

pub(crate) fn capture(
    plan: &Arc<dyn ExecutionPlan>,
    owners: &BTreeMap<String, Vec<String>>,
) -> Option<String> {
    let mut profile = Capture {
        owners,
        truncated: false,
    };
    let nodes = profile.layer(plan, 0, &[], MAX_JSON - ENVELOPE).ok()?;
    let truncated = profile.truncated;
    Some(format!(r#"{{"nodes":[{nodes}],"truncated":{truncated}}}"#))
}

struct Capture<'a> {
    owners: &'a BTreeMap<String, Vec<String>>,
    truncated: bool,
}

impl Capture<'_> {
    // まず同じ開示条件の部分を境界まで集め、余りを境界に等分する。大きな保護対象のために
    // 外側や別の境界の情報が押し出されない。記録順は通常の先行順（親、子、次の兄弟）。
    fn layer(
        &mut self,
        root: &Arc<dyn ExecutionPlan>,
        depth: usize,
        required: &[String],
        mut remaining: usize,
    ) -> serde_json::Result<String> {
        let mut stack = vec![(root, depth)];
        let mut nodes = Vec::new();
        let mut boundaries = Vec::new();
        while let Some((wrapped, depth)) = stack.pop() {
            let scan = cancel::scan_stats(wrapped);
            let plan = cancel::unwrap(wrapped);
            let barrier = plan.downcast_ref::<BarrierExec>();
            let (op, rows, bytes) = if barrier.is_some() {
                ("Protected", None, None)
            } else {
                let (rows, bytes) = measurements(plan, scan);
                (operator(plan.name()), rows, bytes)
            };
            let metrics = if barrier.is_none() {
                plan.metrics()
            } else {
                None
            };
            let node = serde_json::to_string(&Node {
                elapsed_ns: metrics.as_ref().and_then(|m| m.elapsed_compute()),
                spill_bytes: metrics.as_ref().and_then(|m| m.spilled_bytes()),
                op,
                depth,
                rows,
                bytes,
                owners: required,
            })?;
            if node.len() + 1 > remaining {
                self.truncated = true;
                break;
            }
            remaining -= node.len() + 1;
            if let Some(boundary) = barrier {
                if let Some(child) = plan.children().first() {
                    // 同名のポリシーの所有者に内部履歴ビューを開示しない。
                    let prefix = match boundary.kind {
                        crate::barrier::BarrierKind::SecureView => "view",
                        crate::barrier::BarrierKind::Policy => "policy",
                    };
                    let key = format!("{prefix}:{}", boundary.label);
                    boundaries.push((nodes.len(), key, *child, depth + 1));
                }
            } else {
                stack.extend(
                    plan.children()
                        .into_iter()
                        .rev()
                        .map(|child| (child, depth + 1)),
                );
            }
            nodes.push(node);
        }

        let share = remaining / boundaries.len().max(1);
        'boundary: for (index, label, child, depth) in boundaries {
            let Some(owners) = self.owners.get(&label) else {
                self.truncated = true;
                continue;
            };
            if owners.is_empty()
                || owners.iter().any(|id| {
                    id.len() != 64
                        || !id
                            .bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                })
            {
                self.truncated = true;
                continue;
            }
            let mut path = required.to_vec();
            for owner in owners {
                if !path.contains(owner) {
                    path.push(owner.clone());
                    if path.len() * OWNER_BYTES > share {
                        self.truncated = true;
                        continue 'boundary;
                    }
                }
            }
            let children = self.layer(child, depth, &path, share)?;
            if !children.is_empty() {
                nodes[index].push(',');
                nodes[index].push_str(&children);
            }
        }
        Ok(nodes.join(","))
    }
}

// 実行中のクエリに閉じた記録。SQL と束縛、所有者の対応表はヘッダーに載せない。
tokio::task_local! {
    static REPORT: (BTreeMap<String,Vec<String>>,std::cell::OnceCell<String>);
}

pub async fn scope<T, E>(
    owners: BTreeMap<String, Vec<String>>,
    operation: impl std::future::Future<Output = Result<T, E>>,
) -> Result<(T, Option<String>), E> {
    REPORT
        .scope((owners, std::cell::OnceCell::new()), async {
            let result = operation.await?;
            let profile = REPORT.with(|(_, slot)| slot.get().cloned());
            Ok((result, profile))
        })
        .await
}

pub(crate) fn record(plan: &Arc<dyn ExecutionPlan>) {
    let _ = REPORT.try_with(|(owners, slot)| {
        if let Some(profile) = capture(plan, owners) {
            let _ = slot.set(profile);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::barrier::BarrierKind;
    use datafusion::arrow::datatypes::Schema;
    use datafusion::physical_plan::{empty::EmptyExec, union::UnionExec};
    use serde_json::{Value, json};

    fn leaf() -> Arc<dyn ExecutionPlan> {
        Arc::new(EmptyExec::new(Arc::new(Schema::empty())))
    }

    fn protected(label: &str, child: Arc<dyn ExecutionPlan>) -> Arc<dyn ExecutionPlan> {
        Arc::new(BarrierExec::new(
            child,
            BarrierKind::SecureView,
            label.into(),
            false,
        ))
    }

    #[test]
    fn nested_owners_apply_only_to_descendants() {
        let plan = UnionExec::try_new(vec![
            protected("secret", protected("inner", leaf())),
            leaf(),
        ])
        .unwrap();
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let owners = BTreeMap::from([
            ("view:secret".into(), vec![a.clone()]),
            ("view:inner".into(), vec![b.clone(), a.clone()]),
        ]);
        let raw = capture(&plan, &owners).unwrap();
        assert!(!raw.contains("secret") && !raw.contains("inner"));
        let result: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            result,
            json!({"nodes": [
                {"op": "UnionExec", "depth": 0, "owners":[]},
                {"op": "Protected", "depth": 1, "owners":[]},
                {"op": "Protected", "depth": 2, "owners":[a]},
                {"op": "EmptyExec", "depth": 3, "owners":[a, b]},
                {"op": "EmptyExec", "depth": 1, "owners":[]}
            ], "truncated": false})
        );
    }

    #[test]
    fn unknown_or_invalid_owner_never_opens_a_boundary() {
        let plan = protected("secret", leaf());
        for owners in [
            BTreeMap::new(),
            BTreeMap::from([("policy:secret".into(), vec!["a".repeat(64)])]),
            BTreeMap::from([("view:secret".into(), vec![])]),
            BTreeMap::from([("view:secret".into(), vec!["b".repeat(64), "F".repeat(64)])]),
        ] {
            let raw = capture(&plan, &owners).unwrap();
            let result: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(result["truncated"], true);
            assert_eq!(
                result["nodes"],
                json!([{"op":"Protected","depth":0,"owners":[]}])
            );
        }
        assert_eq!(operator("MyPrivateTableExec"), "OtherExec");
    }

    #[test]
    fn bounded_private_subtree_does_not_displace_public_siblings() {
        let large = UnionExec::try_new(vec![leaf(); 256]).unwrap();
        let plan = UnionExec::try_new(vec![protected("secret", large), leaf()]).unwrap();
        let owners = BTreeMap::from([("view:secret".into(), vec!["a".repeat(64)])]);
        let raw = capture(&plan, &owners).unwrap();
        assert!(raw.len() <= MAX_JSON);
        let result: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(result["truncated"], true);
        assert_eq!(
            result["nodes"].as_array().unwrap().last().unwrap(),
            &json!({"op":"EmptyExec","depth":1,"owners":[]})
        );
    }

    #[test]
    fn keeps_measured_scan_bytes_including_zero() {
        assert_eq!(measurements(&leaf(), None), (None, None));
        assert_eq!(measurements(&leaf(), Some((3, 88))), (Some(3), Some(88)));
        assert_eq!(measurements(&leaf(), Some((0, 0))), (Some(0), Some(0)));
    }

    #[tokio::test]
    async fn records_measured_rows_but_no_literals_or_column_names() {
        use datafusion::{physical_plan::collect, prelude::SessionContext};
        let ctx = SessionContext::new();
        let plan = ctx
            .sql("SELECT x + 1 AS private_name FROM (VALUES (123456789), (2)) AS t(x)")
            .await
            .unwrap()
            .create_physical_plan()
            .await
            .unwrap();
        collect(Arc::clone(&plan), ctx.task_ctx()).await.unwrap();
        let raw = capture(&plan, &BTreeMap::new()).unwrap();
        assert!(!raw.contains("private_name") && !raw.contains("123456789"));
        let result: Value = serde_json::from_str(&raw).unwrap();
        assert!(
            result["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n["rows"] == 2)
        );
    }
}
