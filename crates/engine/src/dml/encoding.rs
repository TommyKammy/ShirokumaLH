use super::*;
use datafusion::parquet::arrow::{ArrowWriter, arrow_reader::ParquetRecordBatchReaderBuilder};
use datafusion::parquet::basic::Compression;
use iceberg::spec::{NestedField, PrimitiveType, Type};

fn schema() -> Schema {
    Schema::builder()
        .with_fields(
            [
                NestedField::optional(
                    1,
                    "SHIROKUMA_ROW_ID",
                    Type::Primitive(PrimitiveType::String),
                ),
                NestedField::required(
                    2,
                    "SHIROKUMA_ROW_ID_",
                    Type::Primitive(PrimitiveType::String),
                ),
                NestedField::required(3, "ID", Type::Primitive(PrimitiveType::Long)),
            ]
            .map(Arc::new),
        )
        .build()
        .unwrap()
}

fn batch(n: i64) -> RecordBatch {
    let schema = iceberg::arrow::schema_to_arrow_schema(&schema()).unwrap();
    RecordBatch::try_new(
        Arc::new(schema),
        vec![
            Arc::new(StringArray::from_iter(
                (0..n).map(|i| [Some("食品"), None, Some("Home")][i as usize % 3]),
            )),
            Arc::new(StringArray::from_iter_values(
                (0..n).map(|_| uuid::Uuid::now_v7().to_string()),
            )),
            Arc::new(Int64Array::from_iter_values(0..n)),
        ],
    )
    .unwrap()
}

fn encode(data: &RecordBatch, props: WriterProperties) -> Vec<u8> {
    let mut writer = ArrowWriter::try_new(Vec::new(), data.schema(), Some(props)).unwrap();
    writer.write(data).unwrap();
    writer.into_inner().unwrap()
}

#[test]
fn only_the_physical_uuid_skips_dictionary_encoding() {
    let data = batch(4096);
    for id in [None, Some(2)] {
        let props = parquet_properties(&schema(), id);
        let bytes = encode(&data, props);
        let reader = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes)).unwrap();
        let group = reader.metadata().row_group(0);
        assert!(group.column(0).dictionary_page_offset().is_some());
        assert_eq!(
            group.column(1).dictionary_page_offset().is_some(),
            id.is_none()
        );
        assert!(group.column(2).dictionary_page_offset().is_some());
        let out = reader
            .with_batch_size(4096)
            .build()
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(out.columns(), data.columns());
    }
}

#[test]
#[ignore = "local Parquet encoding timings, no storage or catalog"]
fn measure_encoding() {
    let data = batch(50_000);
    let schema = schema();
    for round in 0..7 {
        for (name, props) in [
            ("default", WriterProperties::default()),
            ("plain_uuid", parquet_properties(&schema, Some(2))),
            (
                "snappy_uuid",
                parquet_properties(&schema, Some(2))
                    .into_builder()
                    .set_compression(Compression::SNAPPY)
                    .build(),
            ),
        ] {
            let start = std::time::Instant::now();
            let bytes = encode(&data, props);
            println!(
                "encode {round} {name} {} {}",
                start.elapsed().as_micros(),
                bytes.len()
            );
        }
    }
}

#[test]
fn high_cardinality_sample_preserves_values() {
    let data = batch(4096);
    let props = sampled_properties(
        parquet_properties(&schema(), Some(2)),
        std::slice::from_ref(&data),
    );
    let bytes = encode(&data, props);
    let reader = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes)).unwrap();
    let group = reader.metadata().row_group(0);
    assert!(group.column(0).dictionary_page_offset().is_some());
    assert!(group.column(2).dictionary_page_offset().is_none());
    assert!(group.column(2).compressed_size() < 4096);
    let decoded = reader
        .with_batch_size(data.num_rows())
        .build()
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(decoded.columns(), data.columns());
}

#[test]
fn clustered_sample_does_not_assume_the_tail_is_sorted() {
    let base = batch(4096);
    let mut columns = base.columns().to_vec();
    columns[2] = Arc::new(Int64Array::from_iter_values((0..4096).map(|i| match i {
        1024 => i64::MAX,
        1025 => i64::MIN,
        _ => i,
    })));
    let data = RecordBatch::try_new(base.schema(), columns).unwrap();
    let props = sampled_properties(
        parquet_properties(&schema(), Some(2)),
        std::slice::from_ref(&data),
    );
    let reader =
        ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(encode(&data, props))).unwrap();
    let decoded = reader
        .with_batch_size(data.num_rows())
        .build()
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(decoded.columns(), data.columns());
}
