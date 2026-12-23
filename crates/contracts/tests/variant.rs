use shirokuma_contracts::scope::{TableBinding, WarehouseRequest};

fn binding(variant_columns: Vec<(String, String)>) -> TableBinding {
    TableBinding {
        history: None,
        string_limits: vec![],
        timestamp_zones: vec![],
        variant_columns,
        column_types: vec![],
        name: "DB.S.EVENTS".into(),
        namespace: "ns".into(),
        table: "t".into(),
        snapshot_id: None,
        schema_id: None,
        policies: None,
    }
}

#[test]
fn variant_bindings_serialize_round_trip_and_default_to_empty() {
    let request = WarehouseRequest {
        profile_owners: Default::default(),
        sql: "SELECT \"PAYLOAD\" FROM \"DB\".\"S\".\"EVENTS\"".into(),
        bindings: vec![binding(vec![
            ("PAYLOAD".into(), "VARIANT".into()),
            ("OBJ".into(), "OBJECT".into()),
        ])],
        streams: vec![],
        stages: vec![],
        views: vec![],
        security: Box::default(),
        operation_id: None,
        child_id: 0,
        rows_per_resultset: 0,
        result_authorization: None,
        result_cache: None,
    };
    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(
        json["bindings"][0]["variant_columns"][0],
        serde_json::json!(["PAYLOAD", "VARIANT"])
    );
    assert_eq!(
        serde_json::from_value::<WarehouseRequest>(json).unwrap(),
        request
    );
    let mut plain = serde_json::to_value(binding(vec![])).unwrap();
    assert!(plain.get("variant_columns").is_none());
    plain.as_object_mut().unwrap().remove("variant_columns");
    assert_eq!(
        serde_json::from_value::<TableBinding>(plain).unwrap(),
        binding(vec![])
    );
}
