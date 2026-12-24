//! Parquetファイルの一括の取り込み（段階0の計画06c。TPC-Hのデータを入れるため）。
//!
//! ファイルの列を、位置の順にテーブルの現在のスキーマの列へ割り当て、型をテーブルの型に変換して
//! 新しいデータファイルに書き、1回のコミットで追加する。分割したテーブルには入れない（段階0の書き込みと同じ）。

use std::sync::Arc;

use datafusion::arrow::array::{ArrayRef, RecordBatch};
use datafusion::arrow::compute::{CastOptions, cast_with_options};
use datafusion::arrow::datatypes::DataType;
use datafusion::parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use iceberg::arrow::schema_to_arrow_schema;
use iceberg::spec::DataFileFormat;
use iceberg::writer::base_writer::data_file_writer::DataFileWriterBuilder;
use iceberg::writer::file_writer::ParquetWriterBuilder;
use iceberg::writer::file_writer::location_generator::{
    DefaultFileNameGenerator, DefaultLocationGenerator,
};
use iceberg::writer::file_writer::rolling_writer::RollingFileWriterBuilder;
use iceberg::writer::{IcebergWriter, IcebergWriterBuilder};

use crate::engine::Engine;
use crate::error::{EngineError, Result};
use crate::physical::Evidence;

/// 取り込みの結果。
#[derive(Clone, Debug, Default)]
pub struct LoadReport {
    pub rows: u64,
    pub data_files: usize,
    /// コミットしたスナップショット。
    pub snapshot_id: i64,
}

impl Engine {
    /// ローカルのParquetファイルを、テーブルに追加する。列は位置で対応させ、型はテーブルの型に変換する
    /// （変換できない値はエラー）。
    pub async fn load_parquet(
        &self,
        namespace: &str,
        table: &str,
        path: &std::path::Path,
        evidence: Evidence,
    ) -> Result<LoadReport> {
        let t = self.load(namespace, table).await?;
        let tm = t.metadata();
        crate::row_identity::require_legacy_write(tm)?;
        if !tm.default_partition_spec().is_unpartitioned() {
            return Err(EngineError::unsupported(
                "loading into a partitioned table is not supported yet",
            ));
        }
        let schema = tm.current_schema().clone();
        let arrow = Arc::new(schema_to_arrow_schema(&schema)?);
        let file = std::fs::File::open(path)
            .map_err(|e| EngineError::internal(format!("open {}: {e}", path.display())))?;
        let parquet_err = |e: datafusion::parquet::errors::ParquetError| {
            EngineError::internal(format!("read {}: {e}", path.display()))
        };
        let reader = ParquetRecordBatchReaderBuilder::try_new(file)
            .map_err(parquet_err)?
            .with_batch_size(64 * 1024)
            .build()
            .map_err(parquet_err)?;

        let parquet = ParquetWriterBuilder::new(Default::default(), schema.clone());
        let rolling = RollingFileWriterBuilder::new_with_default_file_size(
            parquet,
            t.file_io().clone(),
            DefaultLocationGenerator::new(tm)?,
            DefaultFileNameGenerator::new(
                // 取り込みごとに新しい名前にする（同じ操作IDの再送や子要求で、既存のファイルを上書きしない）。
                format!(
                    "{}-load-{}",
                    crate::snapshot::operation_tag(&evidence),
                    uuid::Uuid::now_v7()
                ),
                None,
                DataFileFormat::Parquet,
            ),
        );
        let mut writer = DataFileWriterBuilder::new(rolling).build(None).await?;
        let options = CastOptions {
            safe: false,
            ..Default::default()
        };
        let mut rows = 0u64;
        for batch in reader {
            let batch = batch?;
            if batch.num_columns() != arrow.fields().len() {
                return Err(EngineError::internal(format!(
                    "{} has {} columns but the table has {}",
                    path.display(),
                    batch.num_columns(),
                    arrow.fields().len()
                )));
            }
            let cols: Vec<ArrayRef> = batch
                .columns()
                .iter()
                .zip(arrow.fields())
                .map(|(c, f)| {
                    if matches!(f.data_type(), DataType::List(child) if child.data_type() == &DataType::Float32 && !child.is_nullable())
                    {
                        crate::vector_storage::to_storage_list(c, f, None)
                    } else {
                        cast_with_options(c, f.data_type(), &options).map_err(Into::into)
                    }
                })
                .collect::<Result<_>>()?;
            rows += batch.num_rows() as u64;
            writer
                .write(RecordBatch::try_new(arrow.clone(), cols)?)
                .await?;
        }
        let files = writer.close().await?;
        let data_files = files.len();
        let spec_id = tm.default_partition_spec_id();
        let snapshot_id = self
            .append_data_files(
                namespace,
                table,
                files.into_iter().map(|f| (spec_id, f)).collect(),
                evidence,
            )
            .await?;
        Ok(LoadReport {
            rows,
            data_files,
            snapshot_id,
        })
    }
}
