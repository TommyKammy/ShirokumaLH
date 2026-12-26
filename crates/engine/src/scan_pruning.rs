//! Icebergのスキャンで、条件に対応しないファイル・行グループを読まないための境界（計画3C-05）。
//!
//! 非保護のテーブルでは、DataFusionが押し下げた条件をIcebergの述語に渡し、マニフェストの統計と
//! Parquetの行グループ統計で読み込みを減らす。ポリシーで保護したテーブルでは、その最適化を
//! 無効にする（ADR-0001 §8）。生のマスク列の統計をプルーニングに使わないため、ポリシーを
//! 適用する生のプロバイダをこの包みで遮る。

use std::sync::Arc;

use async_trait::async_trait;
use datafusion::arrow::datatypes::SchemaRef;
use datafusion::catalog::{Session, TableProvider};
use datafusion::datasource::TableType;
use datafusion::error::Result as DFResult;
use datafusion::logical_expr::{Expr, TableProviderFilterPushDown};
use datafusion::physical_plan::ExecutionPlan;

/// 条件の押し下げを受け付けない包み。scanへ条件を渡さず、内側で統計による省略を起こさせない。
#[derive(Debug)]
struct NoFilterPushdown {
    inner: Arc<dyn TableProvider>,
}

/// ポリシーで保護する生のテーブルを、フィルタ押し下げなしで登録するための包みを作る。
pub(crate) fn no_filter_pushdown(inner: Arc<dyn TableProvider>) -> Arc<dyn TableProvider> {
    Arc::new(NoFilterPushdown { inner })
}

#[async_trait]
impl TableProvider for NoFilterPushdown {
    fn schema(&self) -> SchemaRef {
        self.inner.schema()
    }

    fn table_type(&self) -> TableType {
        self.inner.table_type()
    }

    fn supports_filters_pushdown(
        &self,
        filters: &[&Expr],
    ) -> DFResult<Vec<TableProviderFilterPushDown>> {
        Ok(vec![
            TableProviderFilterPushDown::Unsupported;
            filters.len()
        ])
    }

    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&Vec<usize>>,
        _filters: &[Expr],
        limit: Option<usize>,
    ) -> DFResult<Arc<dyn ExecutionPlan>> {
        // Inexactの条件を外側のFilterExecで必ず再評価させるため、ここでは条件を渡さない。
        self.inner.scan(state, projection, &[], limit).await
    }
}
