//! security barrier（ADR-0001 §8）。
//!
//! ポリシーで包んだ表とSecure Viewの出力を、専用の論理ノード [`Barrier`] と物理ノード [`BarrierExec`] で区切る。
//!
//! - 論理: DataFusionの `PushDownFilter` は、拡張ノードの既定（すべての列で押し下げを止める）に従い、
//!   利用者の条件をbarrierの下へ押し下げない。入力によってエラーを出しうる条件（ゼロ除算、キャスト）が、
//!   行アクセスポリシーで見えない行やマスク前の値に対して評価されることがない。
//! - 物理: [`BarrierExec`] は入力をそのまま流す。物理段階のフィルタの押し下げ（動的フィルタを含む）を通さず、
//!   統計も伝えない（行数などを外に出さず、統計によるプルーニングにも使わせない）。
//! - 表示: 境界の内側を見てよいのは、その境界の所有者だけ（仕様書 §8.5）。`visible` が偽なら、EXPLAIN と
//!   プロファイルで内側を伏せる（[`crate::explain`]）。

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use datafusion::common::{DFSchemaRef, Result, Statistics};
use datafusion::execution::context::{QueryPlanner, SessionState};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::logical_expr::{
    Expr, Extension, LogicalPlan, UserDefinedLogicalNode, UserDefinedLogicalNodeCore,
};
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{DisplayAs, DisplayFormatType, ExecutionPlan, PlanProperties};
use datafusion::physical_planner::{DefaultPhysicalPlanner, ExtensionPlanner, PhysicalPlanner};
use futures::StreamExt;

/// 境界の種類。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BarrierKind {
    /// 行アクセスポリシー・マスキングポリシーで包んだ表。
    Policy,
    /// Secure View。
    SecureView,
}

impl fmt::Display for BarrierKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BarrierKind::Policy => f.write_str("policy"),
            BarrierKind::SecureView => f.write_str("secure view"),
        }
    }
}

/// barrierの論理ノード。
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd)]
pub struct Barrier {
    pub input: LogicalPlan,
    pub kind: BarrierKind,
    /// 所有者に見せる名前（ポリシー名・ビュー名）。
    pub label: String,
    /// 実行者が境界の内側を見てよいか（境界の所有者か）。
    pub visible: bool,
}

impl Barrier {
    /// プランをbarrierで包む。
    pub fn wrap(
        input: LogicalPlan,
        kind: BarrierKind,
        label: impl Into<String>,
        visible: bool,
    ) -> LogicalPlan {
        LogicalPlan::Extension(Extension {
            node: Arc::new(Barrier {
                input,
                kind,
                label: label.into(),
                visible,
            }),
        })
    }

    /// 論理プランの拡張ノードがbarrierなら返す。
    pub fn of(plan: &LogicalPlan) -> Option<&Barrier> {
        match plan {
            LogicalPlan::Extension(e) => e.node.as_any().downcast_ref::<Barrier>(),
            _ => None,
        }
    }

    /// 表示用の1行（内側を見てよくなければ名前も伏せる）。
    pub fn describe(&self) -> String {
        if self.visible {
            format!("PolicyBarrier: {} {}", self.kind, self.label)
        } else {
            "PolicyBarrier: policy applied".to_string()
        }
    }
}

impl UserDefinedLogicalNodeCore for Barrier {
    fn name(&self) -> &str {
        "PolicyBarrier"
    }

    fn inputs(&self) -> Vec<&LogicalPlan> {
        vec![&self.input]
    }

    fn schema(&self) -> &DFSchemaRef {
        self.input.schema()
    }

    fn expressions(&self) -> Vec<Expr> {
        vec![]
    }

    // prevent_predicate_push_down_columns は既定（すべての列）のまま: 利用者の条件を押し下げない。

    fn fmt_for_explain(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.describe())
    }

    fn with_exprs_and_inputs(
        &self,
        _exprs: Vec<Expr>,
        mut inputs: Vec<LogicalPlan>,
    ) -> Result<Self> {
        Ok(Barrier {
            input: inputs.swap_remove(0),
            kind: self.kind,
            label: self.label.clone(),
            visible: self.visible,
        })
    }

    /// 列の刈り込みは通してよい（出力と入力のスキーマは同じ）。
    fn necessary_children_exprs(&self, output_columns: &[usize]) -> Option<Vec<Vec<usize>>> {
        Some(vec![output_columns.to_vec()])
    }
}

/// barrierの物理ノード。入力をそのまま流す。
#[derive(Debug)]
pub struct BarrierExec {
    input: Arc<dyn ExecutionPlan>,
    pub kind: BarrierKind,
    pub label: String,
    pub visible: bool,
    properties: Arc<PlanProperties>,
}

impl BarrierExec {
    pub fn new(
        input: Arc<dyn ExecutionPlan>,
        kind: BarrierKind,
        label: String,
        visible: bool,
    ) -> Self {
        let properties = Arc::new(input.properties().as_ref().clone());
        BarrierExec {
            input,
            kind,
            label,
            visible,
            properties,
        }
    }

    pub fn describe(&self) -> String {
        if self.visible {
            format!("PolicyBarrierExec: {} {}", self.kind, self.label)
        } else {
            "PolicyBarrierExec: policy applied".to_string()
        }
    }
}

impl DisplayAs for BarrierExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.describe())
    }
}

impl ExecutionPlan for BarrierExec {
    fn name(&self) -> &str {
        "PolicyBarrierExec"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        vec![&self.input]
    }

    fn maintains_input_order(&self) -> Vec<bool> {
        vec![true]
    }

    fn with_new_children(
        self: Arc<Self>,
        mut children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(BarrierExec::new(
            children.swap_remove(0),
            self.kind,
            self.label.clone(),
            self.visible,
        )))
    }

    /// 所有者でなければ、境界の内側で起きたエラーの中身を伏せる（エラーのメッセージにマスク前の値や
    /// 見えない行の値が含まれうるため。仕様書 §8.5）。
    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        if self.visible {
            return self.input.execute(partition, context);
        }
        let stream = self
            .input
            .execute(partition, context)
            .map_err(|_| redacted())?;
        let schema = stream.schema();
        Ok(Box::pin(RecordBatchStreamAdapter::new(
            schema,
            stream.map(|r| r.map_err(|_| redacted())),
        )))
    }

    /// 統計を外に出さない（行数などを見せず、プルーニングにも使わせない）。
    fn partition_statistics(&self, _partition: Option<usize>) -> Result<Arc<Statistics>> {
        Ok(Arc::new(Statistics::new_unknown(&self.schema())))
    }

    // gather_filters_for_pushdown は既定（すべて押し下げない）のまま。
}

/// 境界の内側のエラーの代わりに返すエラー。中身（値・式・オブジェクト名）を含めない。
pub const REDACTED_ERROR: &str = "An error occurred while evaluating a protected object.";

fn redacted() -> datafusion::error::DataFusionError {
    datafusion::error::DataFusionError::Execution(REDACTED_ERROR.to_string())
}

/// [`Barrier`] を [`BarrierExec`] にする。
#[derive(Debug, Default)]
pub struct BarrierPlanner;

#[async_trait]
impl ExtensionPlanner for BarrierPlanner {
    async fn plan_extension(
        &self,
        _planner: &dyn PhysicalPlanner,
        node: &dyn UserDefinedLogicalNode,
        _logical_inputs: &[&LogicalPlan],
        physical_inputs: &[Arc<dyn ExecutionPlan>],
        _session_state: &SessionState,
    ) -> Result<Option<Arc<dyn ExecutionPlan>>> {
        if let Some(plan) = crate::hot_count::plan(node, physical_inputs) {
            return Ok(Some(plan));
        }
        Ok(node.as_any().downcast_ref::<Barrier>().map(|b| {
            Arc::new(BarrierExec::new(
                Arc::clone(&physical_inputs[0]),
                b.kind,
                b.label.clone(),
                b.visible,
            )) as Arc<dyn ExecutionPlan>
        }))
    }
}

/// barrierを知っている物理プランナー。
#[derive(Debug, Default)]
pub struct ShirokumaQueryPlanner;

#[async_trait]
impl QueryPlanner for ShirokumaQueryPlanner {
    async fn create_physical_plan(
        &self,
        logical_plan: &LogicalPlan,
        session_state: &SessionState,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let optimized = crate::early_aggregate::optimize(logical_plan.clone())?;
        let plan = DefaultPhysicalPlanner::with_extension_planners(vec![Arc::new(BarrierPlanner)])
            .create_physical_plan(&optimized, session_state)
            .await?;
        // 文の中断（計画1A-03のステップ2）。crate::cancel::scope の中で実行する文だけを包む。
        crate::cancel::wrap(plan)
    }
}
