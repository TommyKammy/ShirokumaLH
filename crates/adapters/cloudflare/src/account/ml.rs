//! ML モデルの計画・成果物の非公開永続化・再学習（仕様書 2-26、ml-timeseries.md）。

use std::collections::{BTreeMap, BTreeSet};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value as Json, json};
use shirokuma_contracts::command::Command;
use shirokuma_contracts::result::ResultSet;
use shirokuma_contracts::scope::{
    ResultCacheInfo, ResultCacheTable, TableBinding, WarehouseRequest,
};
use shirokuma_core::catalog::{Catalog, Detail, GrantTarget, MlModelState, NewObject};
use shirokuma_core::error::{Error, ErrorCode, Result};
use shirokuma_core::id::ObjectId;
use shirokuma_core::ident::{Ident, ObjectName};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::ml::{MlModelDetail, MlModelKind, VisibilityScope};
use shirokuma_core::privilege::Privilege;
use shirokuma_sql::ml::{
    self as sql_ml, ClassificationTrainingSelect, InferencePlan, ML_SELECT_LIMIT,
};

use super::{Account, Applied, U128};

const MAX_ARTIFACT_BYTES: usize = 32_768;
const DEFAULT_SEASON_LENGTH: u16 = 7;
const ML_CACHE_TABLES_KEY: &str = "__INTERNAL_ML_RESULT_CACHE_TABLES__";

#[derive(Clone)]
pub(super) struct MlPublishRecord {
    session: String,
    sql: String,
    proof: String,
    artifact: String,
    reply: Json,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PlanMode {
    Create,
    Retrain,
    Infer,
}

pub(super) struct MlPlan {
    pub select_sql: String,
    pub proof: String,
    pub ml: Json,
    pub scope: VisibilityScope,
    pub kind: MlModelKind,
    pub season_length: u16,
    pub definition: String,
    pub input_table: ObjectId,
    pub target: Option<ObjectName>,
    pub model_id: Option<ObjectId>,
    pub mode: PlanMode,
}

enum ParsedTraining {
    TimeSeries,
    Classification { features: usize },
}

impl MlPlan {
    fn response(&self) -> Json {
        json!({
            "select_sql": self.select_sql,
            "proof": self.proof,
            "ml": self.ml,
        })
    }
}

fn internal(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::InternalError, message)
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::InvalidParameterValue, message)
}

fn incomplete() -> Error {
    Error::new(
        ErrorCode::InvalidState,
        "The ML authorization proof is incomplete.",
    )
}

fn not_found() -> Error {
    Error::new(ErrorCode::ObjectNotFound, "ML MODEL")
}

fn b64_encode(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

fn b64_decode(text: &str) -> Result<Vec<u8>> {
    if text.is_empty() || text.len() > MAX_ARTIFACT_BYTES.div_ceil(3) * 4 {
        return Err(invalid(
            "The ML model artifact must be between 1 and 32768 bytes.",
        ));
    }
    let bytes = STANDARD
        .decode(text)
        .map_err(|_| invalid("The ML model artifact is not standard base64."))?;
    if bytes.is_empty() || bytes.len() > MAX_ARTIFACT_BYTES {
        return Err(invalid(
            "The ML model artifact must be between 1 and 32768 bytes.",
        ));
    }
    Ok(bytes)
}

fn fnv64(parts: &[&[u8]]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for part in parts {
        for byte in *part {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn parse_object_id(text: &str) -> Option<ObjectId> {
    if text.len() != 32 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u128::from_str_radix(text, 16).ok().map(ObjectId)
}

fn physical_table_id(table: &str) -> Option<ObjectId> {
    table.strip_prefix("t_").and_then(parse_object_id)
}

fn qualified_parts(catalog: &Catalog, id: ObjectId) -> Result<Vec<String>> {
    let object = catalog
        .object(id)
        .ok_or_else(|| internal("missing object"))?;
    let schema_id = object.parent.ok_or_else(|| internal("missing schema"))?;
    let schema = catalog
        .object(schema_id)
        .ok_or_else(|| internal("missing schema"))?;
    let database_id = schema.parent.ok_or_else(|| internal("missing database"))?;
    let database = catalog
        .object(database_id)
        .ok_or_else(|| internal("missing database"))?;
    Ok(vec![
        database.name.as_str().to_string(),
        schema.name.as_str().to_string(),
        object.name.as_str().to_string(),
    ])
}

fn canonical_select(table_parts: &[String], time: &str, value: &str, limit: bool) -> String {
    let quoted_table = table_parts
        .iter()
        .map(|part| sql_ml::quote_ident(part))
        .collect::<Vec<_>>()
        .join(".");
    let columns = format!(
        "{}, {}",
        sql_ml::quote_ident(time),
        sql_ml::quote_ident(value)
    );
    if limit {
        format!("SELECT {columns} FROM {quoted_table} LIMIT {ML_SELECT_LIMIT}")
    } else {
        format!("SELECT {columns} FROM {quoted_table}")
    }
}

fn is_integer_type(logical_type: &str) -> bool {
    let upper = logical_type.trim().to_ascii_uppercase();
    let base = upper.split('(').next().unwrap_or("").trim();
    match base {
        "BIGINT" | "INT" | "INTEGER" | "SMALLINT" | "TINYINT" | "BYTEINT" => true,
        "NUMBER" | "DECIMAL" | "NUMERIC" => {
            let Some(rest) = upper.split_once('(').map(|(_, r)| r) else {
                return true;
            };
            let Some(args) = rest.strip_suffix(')') else {
                return false;
            };
            match args
                .split(',')
                .map(str::trim)
                .collect::<Vec<_>>()
                .as_slice()
            {
                [_] => true,
                [_, scale] => *scale == "0",
                _ => false,
            }
        }
        _ => false,
    }
}

fn is_numeric_type(logical_type: &str) -> bool {
    let upper = logical_type.trim().to_ascii_uppercase();
    let base = upper.split('(').next().unwrap_or("").trim();
    is_integer_type(logical_type)
        || matches!(
            base,
            "NUMBER"
                | "DECIMAL"
                | "NUMERIC"
                | "FLOAT"
                | "FLOAT4"
                | "FLOAT8"
                | "DOUBLE"
                | "DOUBLE PRECISION"
                | "REAL"
        )
}

fn validate_input_table(
    catalog: &Catalog,
    table_id: ObjectId,
    time: &str,
    value: &str,
) -> Result<()> {
    let object = catalog
        .object(table_id)
        .filter(|o| o.kind == ObjectKind::Table && catalog.is_live(table_id))
        .ok_or_else(not_found)?;
    let columns = object.detail.columns().unwrap_or_default();
    let time_col = columns
        .iter()
        .find(|c| c.name.as_str() == time)
        .ok_or_else(|| invalid(format!("ML time column '{time}' does not exist.")))?;
    if !is_integer_type(&time_col.logical_type) {
        return Err(invalid(
            "The ML time column must have an integer logical type.",
        ));
    }
    let value_col = columns
        .iter()
        .find(|c| c.name.as_str() == value)
        .ok_or_else(|| invalid(format!("ML value column '{value}' does not exist.")))?;
    if !is_numeric_type(&value_col.logical_type) {
        return Err(invalid(
            "The ML value column must have a numeric logical type.",
        ));
    }
    Ok(())
}

fn validate_classification_input_table(
    catalog: &Catalog,
    table_id: ObjectId,
    parsed: &ClassificationTrainingSelect,
) -> Result<()> {
    let object = catalog
        .object(table_id)
        .filter(|o| o.kind == ObjectKind::Table && catalog.is_live(table_id))
        .ok_or_else(not_found)?;
    let columns = object.detail.columns().unwrap_or_default();
    if parsed.features.is_empty() || parsed.features.len() > 16 {
        return Err(invalid(
            "ML classification requires between 1 and 16 feature columns.",
        ));
    }
    let mut seen = BTreeSet::new();
    for feature in &parsed.features {
        if !seen.insert(feature.as_str()) {
            return Err(invalid(
                "ML classification requires distinct feature and label columns.",
            ));
        }
        let column = columns
            .iter()
            .find(|c| c.name.as_str() == feature)
            .ok_or_else(|| {
                invalid(format!(
                    "ML classification feature column '{feature}' does not exist."
                ))
            })?;
        if !is_numeric_type(&column.logical_type) {
            return Err(invalid(
                "ML classification feature columns must have a numeric logical type.",
            ));
        }
    }
    if !seen.insert(parsed.label.as_str()) {
        return Err(invalid(
            "ML classification requires distinct feature and label columns.",
        ));
    }
    let label = columns
        .iter()
        .find(|c| c.name.as_str() == parsed.label)
        .ok_or_else(|| {
            invalid(format!(
                "ML classification label column '{}' does not exist.",
                parsed.label
            ))
        })?;
    if !is_integer_type(&label.logical_type) {
        return Err(invalid(
            "ML classification label column must have an integer logical type.",
        ));
    }
    Ok(())
}

fn require_primary_select(
    catalog: &Catalog,
    roles: &shirokuma_core::catalog::RoleSet,
    table: ObjectId,
) -> Result<()> {
    let primary = roles.primary_closure();
    let name = catalog.qualified_name(table);
    if !catalog.is_visible(primary, table) {
        return Err(Error::new(ErrorCode::ObjectNotFound, name));
    }
    if !catalog.holds(primary, GrantTarget::Object(table), Privilege::Select) {
        return Err(Error::new(
            ErrorCode::InsufficientPrivileges,
            format!("Insufficient privileges to operate on {name}."),
        ));
    }
    Ok(())
}

fn resolve_training_table(
    catalog: &Catalog,
    principal: &shirokuma_core::catalog::Principal,
    ctx: shirokuma_core::catalog::NameContext,
    table: &[String],
    for_create: bool,
) -> Result<ObjectId> {
    let name = ObjectName::new(
        table
            .iter()
            .map(|part| Ident::quoted(part, false))
            .collect::<Result<Vec<_>>>()?,
    )?;
    match catalog.resolve(principal, ObjectKind::Table, ctx, &name) {
        Ok(id) => Ok(id),
        Err(error) if error.code == ErrorCode::ObjectNotFound => {
            if catalog
                .resolve(principal, ObjectKind::View, ctx, &name)
                .is_ok()
            {
                return Err(if for_create {
                    invalid("ML training input must be a persistent base table.")
                } else {
                    not_found()
                });
            }
            Err(if for_create { error } else { not_found() })
        }
        Err(error) => Err(error),
    }
}

fn collect_bindings<'a>(binding: &'a TableBinding, out: &mut Vec<&'a TableBinding>) {
    out.push(binding);
    if let Some(policies) = &binding.policies {
        for mapping in &policies.mapping {
            collect_bindings(mapping, out);
        }
    }
}

fn validate_cache_tables(
    catalog: &Catalog,
    bindings: &[&TableBinding],
    cache: &ResultCacheInfo,
    deps: &BTreeMap<ObjectId, u64>,
) -> Result<Vec<ResultCacheTable>> {
    if !cache.eligible || cache.tables.is_empty() {
        return Err(incomplete());
    }
    let mut pins = BTreeMap::new();
    for pin in &cache.tables {
        if pin.namespace.is_empty() || pin.table.is_empty() || pin.table_uuid.is_empty() {
            return Err(incomplete());
        }
        let key = (pin.namespace.clone(), pin.table.clone());
        if pins.insert(key, pin).is_some() {
            return Err(incomplete());
        }
        let id = physical_table_id(&pin.table).ok_or_else(incomplete)?;
        if !deps.contains_key(&id) {
            return Err(incomplete());
        }
    }
    let mut binding_keys = BTreeSet::new();
    for binding in bindings {
        if binding.namespace.is_empty() || binding.table.is_empty() {
            return Err(incomplete());
        }
        let key = (binding.namespace.clone(), binding.table.clone());
        if !binding_keys.insert(key.clone()) {
            continue;
        }
        let pin = pins.get(&key).copied().ok_or_else(incomplete)?;
        let id = physical_table_id(&binding.table).ok_or_else(incomplete)?;
        let object = catalog
            .object(id)
            .filter(|o| o.kind == ObjectKind::Table && catalog.is_live(id))
            .ok_or_else(incomplete)?;
        if deps.get(&id).copied() != Some(object.version) {
            return Err(incomplete());
        }
        let stored = catalog.table_data_pin(id).ok_or_else(incomplete)?;
        if stored.table_uuid != pin.table_uuid
            || stored.snapshot_id != pin.snapshot_id
            || stored.generation != pin.generation
        {
            return Err(incomplete());
        }
        let database = catalog.table_database(id).ok_or_else(incomplete)?;
        if pin.namespace != shirokuma_sql::control::physical_namespace(database) {
            return Err(incomplete());
        }
    }
    if binding_keys.len() != pins.len() {
        return Err(incomplete());
    }
    let mut tables = cache.tables.clone();
    tables.sort_by(|a, b| {
        (
            &a.namespace,
            &a.table,
            &a.table_uuid,
            a.snapshot_id,
            a.generation,
        )
            .cmp(&(
                &b.namespace,
                &b.table,
                &b.table_uuid,
                b.snapshot_id,
                b.generation,
            ))
    });
    Ok(tables)
}

fn session_values(
    catalog: &Catalog,
    session: &shirokuma_core::session::Session,
    request: &WarehouseRequest,
    user: ObjectId,
    roles: &shirokuma_core::catalog::RoleSet,
) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    values.insert(
        "ACCOUNT".into(),
        catalog.account_name().as_str().to_string(),
    );
    values.insert("USER_ID".into(), format!("{:032x}", user.0));
    values.insert("USER".into(), request.security.user.clone());
    values.insert(
        "PRIMARY_ROLE_ID".into(),
        format!("{:032x}", roles.primary().0),
    );
    values.insert("PRIMARY_ROLE".into(), request.security.role.clone());
    values.insert(
        "ACTIVE_ROLE_IDS".into(),
        roles
            .all()
            .iter()
            .map(|id| format!("{:032x}", id.0))
            .collect::<Vec<_>>()
            .join(","),
    );
    values.insert("ACTIVE_ROLES".into(), request.security.roles.join(","));
    let name = |id: Option<ObjectId>| {
        id.and_then(|id| catalog.object(id))
            .map(|o| o.name.as_str().to_string())
            .unwrap_or_default()
    };
    let id = |id: Option<ObjectId>| id.map(|id| format!("{:032x}", id.0)).unwrap_or_default();
    values.insert("DATABASE_ID".into(), id(session.database));
    values.insert("DATABASE".into(), name(session.database));
    values.insert("SCHEMA_ID".into(), id(session.schema));
    values.insert("SCHEMA".into(), name(session.schema));
    values.insert("WAREHOUSE_ID".into(), id(session.warehouse));
    values.insert("WAREHOUSE".into(), name(session.warehouse));
    if let Some(cache) = &request.result_cache {
        for (key, value) in &cache.params {
            values.insert(format!("PARAM.{key}"), value.clone());
        }
    }
    for (key, value) in &request.security.formats {
        values.insert(format!("FORMAT.{key}"), value.clone());
    }
    values
}

impl Account {
    fn ml_scope(&self, session_key: &str, request: &WarehouseRequest) -> Result<VisibilityScope> {
        let catalog = self.catalog()?;
        let session = self.session(session_key)?;
        if session.role_only {
            return Err(not_found());
        }
        let principal = catalog.principal(session);
        let user = principal.user.ok_or_else(incomplete)?;
        let roles = catalog.role_set(&principal)?;
        if request.operation_id.is_some()
            || !request.stages.is_empty()
            || !request.streams.is_empty()
            || !request.views.is_empty()
        {
            return Err(incomplete());
        }
        if request.bindings.len() != 1 {
            return Err(incomplete());
        }
        let authorization = request
            .result_authorization
            .as_deref()
            .ok_or_else(incomplete)?;
        if authorization.time_dependent_policy {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "ML models cannot use time-dependent policies.",
            ));
        }
        if !request.security.sequences.is_empty() {
            return Err(incomplete());
        }
        let mut deps = BTreeMap::new();
        for (id, version) in &authorization.object_versions {
            let id = parse_object_id(id).ok_or_else(incomplete)?;
            if deps.insert(id, *version).is_some() {
                return Err(incomplete());
            }
        }
        let cache = request.result_cache.as_deref().ok_or_else(incomplete)?;
        let mut bindings = Vec::new();
        for binding in &request.bindings {
            collect_bindings(binding, &mut bindings);
        }
        let tables = validate_cache_tables(catalog, &bindings, cache, &deps)?;
        if !deps.contains_key(&request.bindings[0].physical_id()?) {
            return Err(incomplete());
        }
        let mut values = session_values(catalog, session, request, user, &roles);
        values.insert(
            ML_CACHE_TABLES_KEY.into(),
            serde_json::to_string(&tables).map_err(|_| incomplete())?,
        );
        let scope = VisibilityScope::new(user, roles.primary(), roles.all().clone(), values, deps);
        if !scope.has_all_fields() {
            return Err(incomplete());
        }
        Ok(scope)
    }

    fn ml_binding(
        &self,
        session_key: &str,
        select_sql: &str,
    ) -> Result<(WarehouseRequest, VisibilityScope)> {
        let bound = self.bind_at_stage(session_key, select_sql, U128(0), None, None, None)?;
        if bound.get("kind").and_then(Json::as_str) != Some("request") {
            return Err(incomplete());
        }
        let request: WarehouseRequest =
            serde_json::from_value(bound.get("request").cloned().ok_or_else(incomplete)?)
                .map_err(|_| incomplete())?;
        let scope = self.ml_scope(session_key, &request)?;
        Ok((request, scope))
    }

    fn ml_proof(
        &self,
        mode: PlanMode,
        select_sql: &str,
        request: &WarehouseRequest,
        scope: &VisibilityScope,
        extra: Json,
    ) -> Result<String> {
        let cache = request.result_cache.as_deref();
        let binding = json!({
            "sql": request.sql,
            "bindings": request.bindings,
            "views": request.views,
            "security": request.security,
            "result_authorization": request.result_authorization,
            "result_cache": {
                "tables": cache.map(|c| &c.tables),
                "params": cache.map(|c| &c.params),
                "database_id": cache.and_then(|c| c.database_id.as_deref()),
                "schema_id": cache.and_then(|c| c.schema_id.as_deref()),
            },
        });
        let op = match mode {
            PlanMode::Create => "create",
            PlanMode::Retrain => "retrain",
            PlanMode::Infer => "infer",
        };
        let scope_json = json!({
            "user": scope.user.map(|id| format!("{:032x}", id.0)),
            "primary_role": scope.primary_role.map(|id| format!("{:032x}", id.0)),
            "active_roles": scope.active_roles.as_ref().map(|roles| {
                roles.iter().map(|id| format!("{:032x}", id.0)).collect::<Vec<_>>()
            }),
            "session_values": scope.session_values,
            "auth_dependencies": scope.auth_dependencies.as_ref().map(|deps| {
                deps.iter().map(|(id, v)| (format!("{:032x}", id.0), v)).collect::<BTreeMap<_, _>>()
            }),
            "time_dependent": scope.time_dependent,
            "unknown": scope.unknown,
        });
        let payload = json!({
            "version": 1,
            "op": op,
            "select_sql": select_sql,
            "binding": binding,
            "scope": scope_json,
            "extra": extra,
        });
        Ok(format!(
            "ml1:{}",
            serde_json::to_string(&payload).map_err(|_| internal("invalid ML proof"))?
        ))
    }

    fn model_detail_and_state(
        catalog: &Catalog,
        id: ObjectId,
    ) -> Result<(MlModelDetail, MlModelState)> {
        let object = catalog
            .object(id)
            .filter(|o| o.kind == ObjectKind::MlModel && catalog.is_live(id))
            .ok_or_else(not_found)?;
        let Detail::MlModel(detail) = &object.detail else {
            return Err(not_found());
        };
        let state = catalog.ml_model_state(id).cloned().ok_or_else(not_found)?;
        Ok((detail.clone(), state))
    }

    fn canonical_from_detail(
        catalog: &Catalog,
        _principal: &shirokuma_core::catalog::Principal,
        _ctx: shirokuma_core::catalog::NameContext,
        detail: &MlModelDetail,
        map_missing: bool,
    ) -> Result<(ObjectId, ParsedTraining, String, String)> {
        enum ParsedDefinition {
            TimeSeries(sql_ml::TrainingSelect),
            Classification(ClassificationTrainingSelect),
        }
        let parsed = match detail.kind {
            MlModelKind::Classification => ParsedDefinition::Classification(
                sql_ml::classification_training_select(&detail.definition)
                    .map_err(|e| if map_missing { not_found() } else { e })?,
            ),
            _ => ParsedDefinition::TimeSeries(
                sql_ml::training_select(&detail.definition)
                    .map_err(|e| if map_missing { not_found() } else { e })?,
            ),
        };
        // 定義の名前を再解決せず、作成時に固定した入力 ID をそのまま認可する
        // （同名で作られた別の表へ差し替えない）。
        if detail.referenced.len() != 1 {
            return Err(if map_missing {
                not_found()
            } else {
                Error::new(
                    ErrorCode::ObjectNotFound,
                    "The ML model input table no longer matches its definition.",
                )
            });
        }
        let table_id = detail.referenced[0];
        let live_table = catalog
            .object(table_id)
            .is_some_and(|o| o.kind == ObjectKind::Table)
            && catalog.is_live(table_id);
        if !live_table {
            return Err(if map_missing {
                not_found()
            } else {
                Error::new(
                    ErrorCode::ObjectNotFound,
                    "The ML model input table no longer exists.",
                )
            });
        }
        match parsed {
            ParsedDefinition::Classification(parsed) => {
                validate_classification_input_table(catalog, table_id, &parsed)?;
                let parts = qualified_parts(catalog, table_id)?;
                let columns = parsed.columns();
                let definition = sql_ml::classification_select_sql(&parts, &columns, None);
                let select_sql =
                    sql_ml::classification_select_sql(&parts, &columns, Some(ML_SELECT_LIMIT));
                Ok((
                    table_id,
                    ParsedTraining::Classification {
                        features: parsed.features.len(),
                    },
                    definition,
                    select_sql,
                ))
            }
            ParsedDefinition::TimeSeries(parsed) => {
                validate_input_table(catalog, table_id, &parsed.time_column, &parsed.value_column)?;
                let parts = qualified_parts(catalog, table_id)?;
                let definition =
                    canonical_select(&parts, &parsed.time_column, &parsed.value_column, false);
                let select_sql =
                    canonical_select(&parts, &parsed.time_column, &parsed.value_column, true);
                Ok((table_id, ParsedTraining::TimeSeries, definition, select_sql))
            }
        }
    }

    fn plan_create(
        &self,
        session_key: &str,
        name: &shirokuma_contracts::command::Name,
        kind_name: &str,
        season_length: Option<u16>,
        definition: &str,
    ) -> Result<MlPlan> {
        let catalog = self.catalog()?;
        let session = self.session(session_key)?;
        if session.role_only {
            return Err(not_found());
        }
        let principal = catalog.principal(session);
        let roles = catalog.role_set(&principal)?;
        let ctx = session.name_context();
        let kind = MlModelKind::from_name(kind_name)
            .ok_or_else(|| invalid(format!("Unknown ML model type {kind_name}.")))?;
        let season_length = if kind == MlModelKind::Classification {
            if season_length.is_some() {
                return Err(invalid(
                    "SEASON_LENGTH is not supported for CLASSIFICATION.",
                ));
            }
            DEFAULT_SEASON_LENGTH
        } else {
            let season_length = season_length.unwrap_or(DEFAULT_SEASON_LENGTH);
            if !(2..=64).contains(&season_length) {
                return Err(invalid("ML SEASON_LENGTH must be between 2 and 64."));
            }
            season_length
        };
        let target = shirokuma_sql::names::object_name(name)?;
        catalog.ml_create_target(&principal, ctx, &target)?;
        let (table_id, canonical_definition, select_sql) = match kind {
            MlModelKind::Classification => {
                let parsed = sql_ml::classification_training_select(definition)?;
                let table_id =
                    resolve_training_table(catalog, &principal, ctx, &parsed.table, true)?;
                require_primary_select(catalog, &roles, table_id)?;
                validate_classification_input_table(catalog, table_id, &parsed)?;
                let parts = qualified_parts(catalog, table_id)?;
                let columns = parsed.columns();
                (
                    table_id,
                    sql_ml::classification_select_sql(&parts, &columns, None),
                    sql_ml::classification_select_sql(&parts, &columns, Some(ML_SELECT_LIMIT)),
                )
            }
            _ => {
                let parsed = sql_ml::training_select(definition)?;
                let table_id =
                    resolve_training_table(catalog, &principal, ctx, &parsed.table, true)?;
                require_primary_select(catalog, &roles, table_id)?;
                validate_input_table(catalog, table_id, &parsed.time_column, &parsed.value_column)?;
                let parts = qualified_parts(catalog, table_id)?;
                (
                    table_id,
                    canonical_select(&parts, &parsed.time_column, &parsed.value_column, false),
                    canonical_select(&parts, &parsed.time_column, &parsed.value_column, true),
                )
            }
        };
        let (request, scope) = self.ml_binding(session_key, &select_sql)?;
        let _ = MlModelDetail::new(
            kind,
            canonical_definition.clone(),
            vec![table_id],
            scope.clone(),
        )?;
        let ml = if kind == MlModelKind::Classification {
            json!({"action": "train_classification"})
        } else {
            json!({"action": "train", "season_length": season_length})
        };
        let extra = json!({
            "name": &name.0,
            "kind": kind.name(),
            "season_length": season_length,
            "definition": &canonical_definition,
            "input_table": format!("{:032x}", table_id.0),
            "ml": &ml,
        });
        let proof = self.ml_proof(PlanMode::Create, &select_sql, &request, &scope, extra)?;
        Ok(MlPlan {
            select_sql,
            proof,
            ml,
            scope,
            kind,
            season_length,
            definition: canonical_definition,
            input_table: table_id,
            target: Some(target),
            model_id: None,
            mode: PlanMode::Create,
        })
    }

    fn plan_retrain(
        &self,
        session_key: &str,
        name: &shirokuma_contracts::command::Name,
    ) -> Result<MlPlan> {
        let catalog = self.catalog()?;
        let session = self.session(session_key)?;
        if session.role_only {
            return Err(not_found());
        }
        let principal = catalog.principal(session);
        let roles = catalog.role_set(&principal)?;
        let ctx = session.name_context();
        let target = shirokuma_sql::names::object_name(name)?;
        let (model_id, detail, state) = catalog.ml_retrain_target(&principal, ctx, &target)?;
        let season_length = if detail.kind == MlModelKind::Classification {
            if state.season_length != DEFAULT_SEASON_LENGTH {
                return Err(invalid(
                    "ML classification season_length must be 7 for compatibility.",
                ));
            }
            DEFAULT_SEASON_LENGTH
        } else {
            if !(2..=64).contains(&state.season_length) {
                return Err(invalid("ML SEASON_LENGTH must be between 2 and 64."));
            }
            state.season_length
        };
        let (table_id, _parsed, _definition, select_sql) =
            Self::canonical_from_detail(catalog, &principal, ctx, &detail, false)?;
        require_primary_select(catalog, &roles, table_id)?;
        let (request, scope) = self.ml_binding(session_key, &select_sql)?;
        let _ = MlModelDetail::new(
            detail.kind,
            detail.definition.clone(),
            vec![table_id],
            scope.clone(),
        )?;
        let version = catalog
            .object(model_id)
            .map(|o| o.version)
            .ok_or_else(not_found)?;
        let ml = if detail.kind == MlModelKind::Classification {
            json!({"action": "train_classification"})
        } else {
            json!({"action": "train", "season_length": season_length})
        };
        let extra = json!({
            "name": &name.0,
            "model_id": format!("{:032x}", model_id.0),
            "model_version": version,
            "kind": detail.kind.name(),
            "season_length": season_length,
            "definition": &detail.definition,
            "input_table": format!("{:032x}", table_id.0),
            "artifact_fingerprint": format!("{:016x}", fnv64(&[&state.artifact])),
            "ml": &ml,
        });
        let proof = self.ml_proof(PlanMode::Retrain, &select_sql, &request, &scope, extra)?;
        Ok(MlPlan {
            select_sql,
            proof,
            ml,
            scope,
            kind: detail.kind,
            season_length,
            definition: detail.definition,
            input_table: table_id,
            target: Some(target),
            model_id: Some(model_id),
            mode: PlanMode::Retrain,
        })
    }

    fn plan_inference(&self, session_key: &str, inference: InferencePlan) -> Result<MlPlan> {
        let catalog = self.catalog()?;
        let session = self.session(session_key)?;
        if session.role_only {
            return Err(not_found());
        }
        let principal = catalog.principal(session);
        let ctx = session.name_context();
        let model_name = ObjectName::new(
            inference
                .model
                .iter()
                .map(|part| Ident::quoted(part, false))
                .collect::<Result<Vec<_>>>()?,
        )?;
        let model_id = catalog
            .resolve(&principal, ObjectKind::MlModel, ctx, &model_name)
            .map_err(|_| not_found())?;
        let (detail, state) = Self::model_detail_and_state(catalog, model_id)?;
        if detail.kind != inference.kind {
            return Err(invalid("The ML model type does not match the ML function."));
        }
        detail.validate().map_err(|_| not_found())?;
        if state.artifact.is_empty() || state.artifact.len() > MAX_ARTIFACT_BYTES {
            return Err(not_found());
        }
        let season_length = if detail.kind == MlModelKind::Classification {
            if state.season_length != DEFAULT_SEASON_LENGTH {
                return Err(not_found());
            }
            DEFAULT_SEASON_LENGTH
        } else {
            if !(2..=64).contains(&state.season_length) {
                return Err(not_found());
            }
            state.season_length
        };
        let (table_id, parsed, _definition, select_sql) =
            Self::canonical_from_detail(catalog, &principal, ctx, &detail, true)
                .map_err(|_| not_found())?;
        let (request, scope) = self.ml_binding(session_key, &select_sql).map_err(|e| {
            if e.code == ErrorCode::NoCurrentWarehouse {
                e
            } else {
                not_found()
            }
        })?;
        catalog
            .authorize_ml_inference(&principal, model_id, &scope)
            .map_err(|_| not_found())?;
        let artifact = b64_encode(&state.artifact);
        let (ml, extra_ml) = match inference.kind {
            MlModelKind::Forecast => {
                let periods = inference
                    .periods
                    .ok_or_else(|| invalid("Missing ML periods."))?;
                (
                    json!({"action": "forecast", "artifact": artifact, "periods": periods}),
                    json!({"action": "forecast", "periods": periods}),
                )
            }
            MlModelKind::AnomalyDetection => {
                let timestamp = inference
                    .timestamp
                    .clone()
                    .ok_or_else(|| invalid("Missing ML timestamp."))?;
                let value = inference
                    .value
                    .ok_or_else(|| invalid("Missing ML value."))?;
                (
                    json!({"action": "anomaly", "artifact": artifact, "timestamp": timestamp, "value": value}),
                    json!({"action": "anomaly", "timestamp": timestamp, "value": value}),
                )
            }
            MlModelKind::Classification => {
                let features = inference
                    .features
                    .clone()
                    .ok_or_else(|| invalid("Missing ML classification features."))?;
                let ParsedTraining::Classification {
                    features: model_features,
                } = parsed
                else {
                    return Err(internal(
                        "ML classification model has a non-classification definition.",
                    ));
                };
                if features.len() != model_features {
                    return Err(invalid(
                        "CLASSIFICATION requires the same number of features as the trained model.",
                    ));
                }
                (
                    json!({"action": "classification", "artifact": artifact, "features": features}),
                    json!({"action": "classification", "features": features}),
                )
            }
        };
        let version = catalog
            .object(model_id)
            .map(|o| o.version)
            .ok_or_else(not_found)?;
        let extra = json!({
            "model_id": format!("{:032x}", model_id.0),
            "model_version": version,
            "kind": detail.kind.name(),
            "season_length": season_length,
            "definition": &detail.definition,
            "input_table": format!("{:032x}", table_id.0),
            "artifact_fingerprint": format!("{:016x}", fnv64(&[&state.artifact])),
            "ml": &extra_ml,
        });
        let proof = self.ml_proof(PlanMode::Infer, &select_sql, &request, &scope, extra)?;
        Ok(MlPlan {
            select_sql,
            proof,
            ml,
            scope,
            kind: detail.kind,
            season_length,
            definition: detail.definition,
            input_table: table_id,
            target: None,
            model_id: Some(model_id),
            mode: PlanMode::Infer,
        })
    }

    pub(super) fn ml_plan_internal(&self, session_key: &str, sql: &str) -> Result<MlPlan> {
        let analysis = shirokuma_sql::parse(sql)?;
        match &analysis.statement {
            shirokuma_sql::Statement::Command(Command::CreateMlModel {
                name,
                kind,
                season_length,
                definition,
            }) => self.plan_create(session_key, name, kind, *season_length, definition),
            shirokuma_sql::Statement::Command(Command::AlterMlModel { name }) => {
                self.plan_retrain(session_key, name)
            }
            shirokuma_sql::Statement::Query(stmt) => {
                if let Some(inference) = sql_ml::inference_statement(stmt)? {
                    self.plan_inference(session_key, inference)
                } else {
                    Err(Error::new(
                        ErrorCode::FeatureNotSupported,
                        "The statement is not an ML operation.",
                    ))
                }
            }
            _ => Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "The statement is not an ML operation.",
            )),
        }
    }

    /// `CoreRequest { op: "ml_plan" }`。認可済みの学習・推論計画を決定的に返す。
    pub fn ml_plan(&self, session_key: &str, sql: &str) -> Result<Json> {
        Ok(self.ml_plan_internal(session_key, sql)?.response())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn publish_ml(
        &mut self,
        session_key: &str,
        sql: &str,
        proof: &str,
        artifact: &str,
        operation: u128,
        seed: u128,
        now: i64,
    ) -> Result<Applied> {
        if let Some(record) = self.ml_publish.get(&operation) {
            if record.session == session_key
                && record.sql == sql
                && record.proof == proof
                && record.artifact == artifact
            {
                return Ok(Applied {
                    changed: false,
                    reply: record.reply.clone(),
                });
            }
            return Err(Error::new(
                ErrorCode::OperationIdConflict,
                "The operation ID was already used for a different ML publication.",
            ));
        }
        let bytes = b64_decode(artifact)?;
        let planned = self.ml_plan_internal(session_key, sql)?;
        if planned.mode == PlanMode::Infer {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "ML inference cannot publish a model.",
            ));
        }
        if planned.proof != proof {
            return Err(Error::new(
                ErrorCode::CatalogVersionChanged,
                "The ML model authorization changed before publication.",
            ));
        }
        let (principal, ctx) = {
            let catalog = self.catalog()?;
            let session = self.session(session_key)?;
            (catalog.principal(session), session.name_context())
        };
        let at = self.time(now);
        let display = planned
            .target
            .as_ref()
            .map(|n| n.name().as_str().to_string())
            .unwrap_or_default();
        let reply = match planned.mode {
            PlanMode::Create => {
                let target = planned.target.clone().ok_or_else(incomplete)?;
                let detail = MlModelDetail::new(
                    planned.kind,
                    planned.definition.clone(),
                    vec![planned.input_table],
                    planned.scope.clone(),
                )?;
                let new = NewObject::new(ObjectKind::MlModel, target, Detail::MlModel(detail));
                let id = ObjectId(seed);
                let outcome = self
                    .catalog
                    .as_mut()
                    .ok_or_else(|| internal("the account is not bootstrapped"))?
                    .create_ml_model(&principal, ctx, id, new, planned.season_length, bytes, at)?;
                if !matches!(outcome, shirokuma_core::catalog::CreateOutcome::Created(_)) {
                    return Err(Error::new(
                        ErrorCode::ObjectAlreadyExists,
                        format!("ML MODEL {display} already exists."),
                    ));
                }
                json!({
                    "kind": "rows",
                    "rows": ResultSet::status(format!("ML model {display} successfully created.")),
                })
            }
            PlanMode::Retrain => {
                let model_id = planned.model_id.ok_or_else(incomplete)?;
                self.catalog
                    .as_mut()
                    .ok_or_else(|| internal("the account is not bootstrapped"))?
                    .retrain_ml_model(&principal, model_id, planned.scope.clone(), bytes, at)?;
                json!({
                    "kind": "rows",
                    "rows": ResultSet::status(format!("ML model {display} successfully retrained.")),
                })
            }
            PlanMode::Infer => unreachable!(),
        };
        self.ml_publish.insert(
            operation,
            MlPublishRecord {
                session: session_key.to_string(),
                sql: sql.to_string(),
                proof: proof.to_string(),
                artifact: artifact.to_string(),
                reply: reply.clone(),
            },
        );
        Ok(Applied {
            changed: true,
            reply,
        })
    }
}

trait PhysicalId {
    fn physical_id(&self) -> Result<ObjectId>;
}

impl PhysicalId for TableBinding {
    fn physical_id(&self) -> Result<ObjectId> {
        physical_table_id(&self.table).ok_or_else(incomplete)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_base64_accepts_padding_0_1_and_2() {
        for (bytes, encoded) in [
            (&[1u8, 2, 3][..], "AQID"),
            (&[1u8, 2][..], "AQI="),
            (&[1u8][..], "AQ=="),
        ] {
            assert_eq!(b64_encode(bytes), encoded);
            assert_eq!(b64_decode(encoded).unwrap(), bytes);
        }
    }

    #[test]
    fn artifact_base64_rejects_invalid_shapes_and_lengths() {
        for bad in [
            "",
            "A",
            "AQ",
            "AQ=",
            "AQ===",
            "A===",
            "====",
            "AQ=A",
            "not base64!",
            "AQ==\n",
            "AR==",
            "AQL=",
        ] {
            assert!(b64_decode(bad).is_err(), "accepted {bad:?}");
        }
        let max = vec![0u8; MAX_ARTIFACT_BYTES];
        let encoded = b64_encode(&max);
        assert_eq!(b64_decode(&encoded).unwrap().len(), MAX_ARTIFACT_BYTES);
        let too_big = vec![0u8; MAX_ARTIFACT_BYTES + 1];
        assert!(b64_decode(&b64_encode(&too_big)).is_err());
        let oversized_text = "A".repeat(MAX_ARTIFACT_BYTES.div_ceil(3) * 4 + 4);
        assert!(b64_decode(&oversized_text).is_err());
    }
}
