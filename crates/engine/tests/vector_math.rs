//! `VECTOR(FLOAT, n)` のキャストと演算の回帰テスト（docs/spec/vector-search.md）。

use std::sync::Arc;

use datafusion::arrow::array::{
    Array, FixedSizeListArray, Float32Array, Float32Builder, Float64Array, LargeListBuilder,
    ListBuilder, RecordBatch, StringArray,
};
use datafusion::arrow::buffer::NullBuffer;
use datafusion::arrow::datatypes::{DataType, Field, Schema};
use datafusion::datasource::MemTable;
use datafusion::prelude::{SessionConfig, SessionContext};
use shirokuma_engine::error::{EngineError, ErrorCode};
use shirokuma_engine::vector;

fn new_session() -> SessionContext {
    let mut config = SessionConfig::new().with_information_schema(false);
    config.options_mut().sql_parser.enable_ident_normalization = false;
    let ctx = SessionContext::new_with_config(config);
    vector::register(&ctx);
    ctx
}

async fn run(ctx: &SessionContext, sql: &str) -> Result<Vec<RecordBatch>, EngineError> {
    let df = ctx.sql(sql).await.map_err(EngineError::from)?;
    df.collect().await.map_err(EngineError::from)
}

async fn scalar_float(ctx: &SessionContext, sql: &str) -> Result<Option<f64>, EngineError> {
    let batches = run(ctx, sql).await?;
    let column = batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Float64Array>()
        .unwrap();
    Ok((!column.is_null(0)).then(|| column.value(0)))
}

async fn column_floats(ctx: &SessionContext, sql: &str) -> Result<Vec<Option<f64>>, EngineError> {
    let batches = run(ctx, sql).await?;
    let mut out = Vec::new();
    for batch in &batches {
        let column = batch
            .column(0)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        for i in 0..column.len() {
            out.push((!column.is_null(i)).then(|| column.value(i)));
        }
    }
    Ok(out)
}

#[tokio::test]
async fn cast_udf_produces_fixed_size_list_float32() {
    let ctx = new_session();
    for cast_sql in [
        "SELECT __lh_vector_cast('[1,0.5,-2]', 3)",
        "SELECT __lh_vector_cast('[1,0.5,-2]', 3) AS V",
    ] {
        let batches = run(&ctx, cast_sql).await.unwrap();
        let column = batches[0].column(0);
        let DataType::FixedSizeList(field, size) = column.data_type() else {
            panic!("expected FixedSizeList, got {}", column.data_type());
        };
        assert_eq!(*size, 3);
        assert_eq!(field.data_type(), &DataType::Float32);
        assert!(!field.is_nullable());
        let array = column
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .unwrap();
        assert_eq!(array.len(), 1);
        assert!(!array.is_null(0));
        let values = array
            .values()
            .as_any()
            .downcast_ref::<Float32Array>()
            .unwrap();
        assert_eq!(values.values(), &[1.0, 0.5, -2.0]);
    }
}

#[tokio::test]
async fn cast_column_preserves_nulls_and_values() {
    let ctx = new_session();
    let schema = Arc::new(Schema::new(vec![
        Field::new("ID", DataType::Int64, false),
        Field::new("S", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(datafusion::arrow::array::Int64Array::from(vec![1, 2, 3])),
            Arc::new(StringArray::from(vec![
                Some("[1,0,0]"),
                None,
                Some("[0,1,0]"),
            ])),
        ],
    )
    .unwrap();
    ctx.register_table(
        datafusion::sql::TableReference::bare("S"),
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
    )
    .unwrap();
    let batches = run(&ctx, "SELECT __lh_vector_cast(S, 3) FROM S ORDER BY ID")
        .await
        .unwrap();
    let column = batches[0].column(0);
    let DataType::FixedSizeList(_, size) = column.data_type() else {
        panic!("expected FixedSizeList");
    };
    assert_eq!(*size, 3);
    let array = column
        .as_any()
        .downcast_ref::<FixedSizeListArray>()
        .unwrap();
    assert_eq!(array.len(), 3);
    assert!(!array.is_null(0));
    assert!(array.is_null(1));
    assert!(!array.is_null(2));
    let values = array
        .values()
        .as_any()
        .downcast_ref::<Float32Array>()
        .unwrap();
    assert_eq!(values.values()[0..3], [1.0, 0.0, 0.0]);
    assert_eq!(values.values()[6..9], [0.0, 1.0, 0.0]);
}

#[tokio::test]
async fn cast_udf_null_and_invalid_values_keep_error_codes() {
    let ctx = new_session();
    let batches = run(&ctx, "SELECT __lh_vector_cast(NULL, 3)").await.unwrap();
    let column = batches[0].column(0);
    assert!(matches!(column.data_type(), DataType::FixedSizeList(_, 3)));
    assert!(column.is_null(0));

    let dimensions = run(&ctx, "SELECT __lh_vector_cast('[1,0]', 3)")
        .await
        .unwrap_err();
    assert_eq!(dimensions.code, ErrorCode::VectorDimensionMismatch);
    let too_long = run(&ctx, "SELECT __lh_vector_cast('[1,0,0,0]', 3)")
        .await
        .unwrap_err();
    assert_eq!(too_long.code, ErrorCode::VectorDimensionMismatch);

    for sql in [
        "SELECT __lh_vector_cast('not json', 3)",
        "SELECT __lh_vector_cast('{\"a\":1}', 3)",
        "SELECT __lh_vector_cast('[1,\"x\",0]', 3)",
        "SELECT __lh_vector_cast('[1,null,0]', 3)",
        "SELECT __lh_vector_cast('[1e39,0,0]', 3)",
        "SELECT __lh_vector_cast('[true,0,0]', 3)",
    ] {
        let err = run(&ctx, sql).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidValueForType, "{sql}: {err}");
    }
}

fn vector_fixture() -> SessionContext {
    let ctx = new_session();
    let mut list_builder = ListBuilder::new(Float32Builder::new());
    let mut large_builder = LargeListBuilder::new(Float32Builder::new());
    type VectorRow = (Option<[f32; 3]>, Option<[f32; 3]>);
    let rows: [VectorRow; 4] = [
        (Some([1.0, 0.0, 0.0]), Some([1.0, 0.0, 0.0])),
        (Some([0.0, 1.0, 0.0]), Some([0.0, 1.0, 0.0])),
        (None, None),
        (Some([1.0, 2.0, 3.0]), Some([1.0, 0.0, 0.0])),
    ];
    for (list, large) in rows {
        match list {
            Some(values) => {
                for value in values {
                    list_builder.values().append_value(value);
                }
                list_builder.append(true);
            }
            None => list_builder.append(false),
        }
        match large {
            Some(values) => {
                for value in values {
                    large_builder.values().append_value(value);
                }
                large_builder.append(true);
            }
            None => large_builder.append(false),
        }
    }
    let list_array = list_builder.finish();
    let large_array = large_builder.finish();
    let fixed_field = Arc::new(Field::new("item", DataType::Float32, false));
    let fixed_array = FixedSizeListArray::try_new(
        Arc::clone(&fixed_field),
        3,
        Arc::new(Float32Array::from(vec![
            1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 2.0, 3.0,
        ])),
        Some(NullBuffer::from(vec![true, true, false, true])),
    )
    .unwrap();
    let schema = Arc::new(Schema::new(vec![
        Field::new("ID", DataType::Int64, false),
        Field::new("LIST", list_array.data_type().clone(), true),
        Field::new("LARGE", large_array.data_type().clone(), true),
        Field::new("FIXED", DataType::FixedSizeList(fixed_field, 3), true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(datafusion::arrow::array::Int64Array::from(vec![1, 2, 3, 4])),
            Arc::new(list_array),
            Arc::new(large_array),
            Arc::new(fixed_array),
        ],
    )
    .unwrap();
    ctx.register_table(
        datafusion::sql::TableReference::bare("T"),
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
    )
    .unwrap();
    ctx
}

#[tokio::test]
async fn vector_metrics_work_for_scalars_and_mixed_list_types() {
    let ctx = vector_fixture();
    assert_eq!(
        scalar_float(
            &ctx,
            "SELECT VECTOR_INNER_PRODUCT(__lh_vector_cast('[1,0,0]', 3), __lh_vector_cast('[0.5,-1,2]', 3))"
        )
        .await
        .unwrap(),
        Some(0.5)
    );
    assert_eq!(
        scalar_float(
            &ctx,
            "SELECT VECTOR_L2_DISTANCE(__lh_vector_cast('[0,0,0]', 3), __lh_vector_cast('[3,4,0]', 3))"
        )
        .await
        .unwrap(),
        Some(5.0)
    );
    assert_eq!(
        scalar_float(
            &ctx,
            "SELECT VECTOR_COSINE_SIMILARITY(__lh_vector_cast('[1,0,0]', 3), __lh_vector_cast('[2,0,0]', 3))"
        )
        .await
        .unwrap(),
        Some(1.0)
    );
    let batches = run(
        &ctx,
        "SELECT VECTOR_INNER_PRODUCT(__lh_vector_cast('[1,2,3]', 3), __lh_vector_cast('[1,0,-1]', 3))",
    )
    .await
    .unwrap();
    assert_eq!(batches[0].column(0).data_type(), &DataType::Float64);

    let inner = column_floats(
        &ctx,
        "SELECT VECTOR_INNER_PRODUCT(LIST, FIXED) FROM T ORDER BY ID",
    )
    .await
    .unwrap();
    assert_eq!(inner, vec![Some(1.0), Some(1.0), None, Some(14.0)]);

    let l2 = column_floats(
        &ctx,
        "SELECT VECTOR_L2_DISTANCE(LIST, LARGE) FROM T ORDER BY ID",
    )
    .await
    .unwrap();
    let expected = 13.0f64.sqrt();
    assert_eq!(l2[0], Some(0.0));
    assert_eq!(l2[1], Some(0.0));
    assert_eq!(l2[2], None);
    assert!((l2[3].unwrap() - expected).abs() < 1e-12);

    let cosine = column_floats(
        &ctx,
        "SELECT VECTOR_COSINE_SIMILARITY(LARGE, FIXED) FROM T ORDER BY ID",
    )
    .await
    .unwrap();
    assert_eq!(cosine[0], Some(1.0));
    assert_eq!(cosine[1], Some(1.0));
    assert_eq!(cosine[2], None);
    assert!((cosine[3].unwrap() - 1.0 / 14.0f64.sqrt()).abs() < 1e-12);

    let scalar_broadcast = column_floats(
        &ctx,
        "SELECT VECTOR_INNER_PRODUCT(LARGE, __lh_vector_cast('[1,0,0]', 3)) FROM T ORDER BY ID",
    )
    .await
    .unwrap();
    assert_eq!(
        scalar_broadcast,
        vec![Some(1.0), Some(0.0), None, Some(1.0)]
    );

    let scalar_reverse = column_floats(
        &ctx,
        "SELECT VECTOR_INNER_PRODUCT(__lh_vector_cast('[1,2,3]', 3), FIXED) FROM T ORDER BY ID",
    )
    .await
    .unwrap();
    assert_eq!(scalar_reverse, vec![Some(1.0), Some(2.0), None, Some(14.0)]);
}

#[tokio::test]
async fn vector_metrics_propagate_null_vectors() {
    let ctx = vector_fixture();
    let values = column_floats(
        &ctx,
        "SELECT VECTOR_INNER_PRODUCT(LIST, __lh_vector_cast(NULL, 3)) FROM T ORDER BY ID",
    )
    .await
    .unwrap();
    assert_eq!(values, vec![None, None, None, None]);
    assert_eq!(
        scalar_float(
            &ctx,
            "SELECT VECTOR_L2_DISTANCE(__lh_vector_cast(NULL, 3), __lh_vector_cast('[1,0,0]', 3))"
        )
        .await
        .unwrap(),
        None
    );
    let values = column_floats(
        &ctx,
        "SELECT VECTOR_INNER_PRODUCT(FIXED, NULL) FROM T ORDER BY ID",
    )
    .await
    .unwrap();
    assert_eq!(values, vec![None, None, None, None]);
}

#[tokio::test]
async fn vector_metrics_reject_dimension_mismatch_and_zero_norm() {
    let ctx = vector_fixture();
    let err = run(
        &ctx,
        "SELECT VECTOR_INNER_PRODUCT(__lh_vector_cast('[1,0,0]', 3), __lh_vector_cast('[1,0]', 2))",
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::VectorDimensionMismatch);

    let err = run(
        &ctx,
        "SELECT VECTOR_INNER_PRODUCT(LIST, __lh_vector_cast('[1,0]', 2)) FROM T",
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::VectorDimensionMismatch);

    let err = run(
        &ctx,
        "SELECT VECTOR_COSINE_SIMILARITY(__lh_vector_cast('[0,0,0]', 3), __lh_vector_cast('[1,0,0]', 3))",
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidValueForType);

    let err = run(
        &ctx,
        "SELECT VECTOR_COSINE_SIMILARITY(__lh_vector_cast('[1,0,0]', 3), __lh_vector_cast('[0,0,0]', 3))",
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidValueForType);
}

async fn bad_list_result(element: f32) -> Result<Vec<RecordBatch>, EngineError> {
    let ctx = new_session();
    let mut builder = ListBuilder::new(Float32Builder::new());
    builder.values().append_value(element);
    builder.values().append_value(0.0);
    builder.values().append_value(0.0);
    builder.append(true);
    let array = builder.finish();
    let schema = Arc::new(Schema::new(vec![Field::new(
        "V",
        array.data_type().clone(),
        false,
    )]));
    let batch = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(array)]).unwrap();
    ctx.register_table(
        datafusion::sql::TableReference::bare("BAD"),
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
    )
    .unwrap();
    run(
        &ctx,
        "SELECT VECTOR_INNER_PRODUCT(V, __lh_vector_cast('[1,0,0]', 3)) FROM BAD",
    )
    .await
}

#[tokio::test]
async fn vector_metrics_reject_non_finite_or_null_elements() {
    for element in [f32::NAN, f32::INFINITY] {
        let err = bad_list_result(element).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidValueForType);
    }
}
