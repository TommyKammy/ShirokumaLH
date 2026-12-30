//! Logical type resolution and scope-aware analysis for semi-structured values.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::ControlFlow;

use datafusion::sql::parser::Statement as DFStatement;
use datafusion::sql::sqlparser::ast::{
    self, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, ObjectName, ObjectNamePart,
    Query, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, TableAlias, TableFactor,
    TableWithJoins, VisitMut, VisitorMut, WildcardAdditionalOptions,
};

use crate::engine::{
    Binding as EngineBinding, StreamBinding as EngineStreamBinding,
    ViewBinding as EngineViewBinding,
};
use crate::error::{EngineError, Result};
use crate::policy::{ResolvedTable, ResolvedView};

use super::rewrite::{
    CastTarget, cast_function_name, cast_is_try, function_parts, is_flatten, make_call,
    parse_cast_target, single_function_arg, type_preserving_function_arg, unnamed_function_arg,
    unnamed_projection_alias,
};

// ---- Logical type resolution ----

#[derive(Clone, Debug)]
pub(crate) struct ColumnInfo {
    pub name: String,
    pub logical_type: String,
}

pub(crate) fn variant_kind_of(ty: &str) -> Option<&'static str> {
    let upper = ty.trim().to_ascii_uppercase();
    if upper.contains('(') {
        return None;
    }
    match upper.as_str() {
        "VARIANT" => Some("VARIANT"),
        "OBJECT" => Some("OBJECT"),
        "ARRAY" => Some("ARRAY"),
        _ => None,
    }
}

fn arrow_logical_name(ty: &datafusion::arrow::datatypes::DataType) -> &'static str {
    use datafusion::arrow::datatypes::DataType;
    match ty {
        DataType::Boolean => "BOOLEAN",
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::UInt8
        | DataType::UInt16
        | DataType::UInt32
        | DataType::UInt64 => "BIGINT",
        DataType::Float32 | DataType::Float64 => "DOUBLE",
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => "VARCHAR",
        DataType::Date32 | DataType::Date64 => "DATE",
        DataType::Time32(_) | DataType::Time64(_) => "TIME",
        DataType::Timestamp(_, Some(_)) => "TIMESTAMP_TZ",
        DataType::Timestamp(_, None) => "TIMESTAMP_NTZ",
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => "BINARY",
        _ => "UNKNOWN",
    }
}

fn temporal_type_of(ty: &str) -> Option<&'static str> {
    let base = ty
        .split('(')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    Some(match base.as_str() {
        "DATE" => "date",
        "TIMESTAMP" | "TIMESTAMP_NTZ" | "DATETIME" => "timestamp_ntz",
        "TIMESTAMP_LTZ" => "timestamp_ltz",
        "TIMESTAMP_TZ" => "timestamp_tz",
        _ => return None,
    })
}

fn date_part_from_expr(expr: &Expr) -> Option<&'static str> {
    let text = match expr {
        Expr::Identifier(i) => i.value.as_str(),
        Expr::Value(v) => match &v.value {
            ast::Value::SingleQuotedString(s) => s.as_str(),
            _ => return None,
        },
        _ => return None,
    };
    let lower = text.to_ascii_lowercase();
    Some(match lower.as_str() {
        "year" | "y" | "yy" | "yyyy" => "year",
        "quarter" | "q" | "qtr" | "qq" => "quarter",
        "month" | "mon" | "mm" | "m" => "month",
        "week" | "w" | "wk" | "ww" => "week",
        "day" | "d" | "dd" | "dayofmonth" => "day",
        "hour" | "h" | "hh" | "hr" => "hour",
        "minute" | "mi" | "min" => "minute",
        "second" | "s" | "sec" | "ss" => "second",
        "millisecond" | "ms" => "millisecond",
        "microsecond" | "us" => "microsecond",
        "nanosecond" | "ns" => "nanosecond",
        _ => return None,
    })
}

fn dateadd_logical_type(part: &str, input: &str) -> String {
    let subday = matches!(
        part,
        "hour" | "minute" | "second" | "millisecond" | "microsecond" | "nanosecond"
    );
    match temporal_type_of(input) {
        Some("date") if subday => "TIMESTAMP_NTZ".into(),
        Some("date") => "DATE".into(),
        Some("timestamp_ntz") => "TIMESTAMP_NTZ".into(),
        Some("timestamp_ltz") => "TIMESTAMP_LTZ".into(),
        Some("timestamp_tz") => "TIMESTAMP_TZ".into(),
        _ => "UNKNOWN".into(),
    }
}

pub(crate) fn binding_columns(binding: &EngineBinding) -> Vec<ColumnInfo> {
    if !binding.column_types.is_empty() {
        return binding
            .column_types
            .iter()
            .map(|(name, ty)| ColumnInfo {
                name: name.clone(),
                logical_type: ty.clone(),
            })
            .collect();
    }
    binding
        .variant_columns
        .iter()
        .map(|(name, ty)| ColumnInfo {
            name: name.clone(),
            logical_type: ty.clone(),
        })
        .collect()
}

const STREAM_METADATA_COLUMNS: [(&str, &str); 3] = [
    ("METADATA$ACTION", "VARCHAR"),
    ("METADATA$ISUPDATE", "BOOLEAN"),
    ("METADATA$ROW_ID", "VARCHAR"),
];

fn stream_columns(stream: &EngineStreamBinding) -> Vec<ColumnInfo> {
    let mut columns = binding_columns(&stream.source);
    for (name, logical_type) in STREAM_METADATA_COLUMNS {
        columns.push(ColumnInfo {
            name: name.to_string(),
            logical_type: logical_type.to_string(),
        });
    }
    columns
}

fn view_columns(view: &EngineViewBinding) -> Vec<ColumnInfo> {
    view.column_types
        .iter()
        .map(|(name, ty)| ColumnInfo {
            name: name.clone(),
            logical_type: ty.clone(),
        })
        .collect()
}

fn merge_view_columns(
    mut columns: Vec<ColumnInfo>,
    inferred: Option<Vec<ColumnInfo>>,
) -> Vec<ColumnInfo> {
    let Some(inferred) = inferred else {
        return columns;
    };
    if columns.is_empty() {
        return inferred;
    }
    if columns.len() == inferred.len() {
        for (stored, inferred) in columns.iter_mut().zip(inferred) {
            if stored.logical_type.is_empty() || stored.logical_type.eq_ignore_ascii_case("UNKNOWN")
            {
                stored.logical_type = inferred.logical_type;
            }
        }
    }
    columns
}

pub(crate) fn view_column_types(
    sql: &str,
    stored: &[(String, String)],
    catalog: &TypeCatalog,
) -> Vec<(String, String)> {
    let columns = stored
        .iter()
        .map(|(name, ty)| ColumnInfo {
            name: name.clone(),
            logical_type: ty.clone(),
        })
        .collect();
    let inferred = if sql.trim().is_empty() {
        None
    } else {
        infer_query_columns(sql, catalog)
    };
    merge_view_columns(columns, inferred)
        .into_iter()
        .map(|c| (c.name, c.logical_type))
        .collect()
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TypeCatalog {
    pub(super) tables: BTreeMap<String, Vec<ColumnInfo>>,
    pub(super) views: BTreeMap<String, Vec<ColumnInfo>>,
    streams: BTreeMap<String, Vec<ColumnInfo>>,
    ai_semi: bool,
}

impl TypeCatalog {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn from_scope(bindings: &[EngineBinding], views: &[EngineViewBinding]) -> Self {
        Self::from_scope_with_streams(bindings, views, &[])
    }

    pub fn from_scope_with_streams(
        bindings: &[EngineBinding],
        views: &[EngineViewBinding],
        streams: &[EngineStreamBinding],
    ) -> Self {
        Self::from_scope_with_streams_mode(bindings, views, streams, false)
    }

    pub(crate) fn from_scope_with_streams_ai(
        bindings: &[EngineBinding],
        views: &[EngineViewBinding],
        streams: &[EngineStreamBinding],
    ) -> Self {
        Self::from_scope_with_streams_mode(bindings, views, streams, true)
    }

    /// Build a logical type catalog from the engine's resolved runtime
    /// tables and views. Used when planning view definitions and EXPLAIN so
    /// declared VARIANT/OBJECT/ARRAY and temporal types survive rewriting.
    pub(crate) fn from_resolved(tables: &[ResolvedTable], views: &[ResolvedView]) -> Self {
        let mut catalog = Self::default();
        catalog.collect_resolved(tables, views);
        catalog
    }

    fn collect_resolved(&mut self, tables: &[ResolvedTable], views: &[ResolvedView]) {
        for table in tables {
            let mut columns: Vec<ColumnInfo> = table
                .policies
                .column_types
                .iter()
                .map(|(name, ty)| ColumnInfo {
                    name: name.clone(),
                    logical_type: ty.clone(),
                })
                .collect();
            if columns.is_empty() {
                columns = table
                    .provider
                    .schema()
                    .fields()
                    .iter()
                    .map(|field| ColumnInfo {
                        name: field.name().clone(),
                        logical_type: field
                            .metadata()
                            .get("shirokuma.logical_type")
                            .cloned()
                            .unwrap_or_else(|| arrow_logical_name(field.data_type()).to_string()),
                    })
                    .collect();
            }
            if !columns.is_empty() && !table.name.is_empty() {
                self.tables.insert(table.name.clone(), columns);
            }
        }
        for view in views {
            self.collect_resolved(&view.tables, &view.views);
            let columns: Vec<ColumnInfo> = view
                .column_types
                .iter()
                .map(|(name, ty)| ColumnInfo {
                    name: name.clone(),
                    logical_type: ty.clone(),
                })
                .collect();
            let inferred = if view.sql.trim().is_empty() {
                None
            } else {
                infer_query_columns(&view.sql, self)
            };
            let columns = merge_view_columns(columns, inferred);
            if !columns.is_empty() {
                self.views.insert(view.name.clone(), columns);
            }
        }
    }

    fn from_scope_with_streams_mode(
        bindings: &[EngineBinding],
        views: &[EngineViewBinding],
        streams: &[EngineStreamBinding],
        ai_semi: bool,
    ) -> Self {
        let mut catalog = Self {
            ai_semi,
            ..Self::default()
        };
        catalog.collect(bindings, views);
        for stream in streams {
            catalog
                .streams
                .insert(stream.name.clone(), stream_columns(stream));
        }
        catalog
    }

    fn collect(&mut self, bindings: &[EngineBinding], views: &[EngineViewBinding]) {
        for binding in bindings {
            let columns = binding_columns(binding);
            if !columns.is_empty() {
                self.tables.insert(binding.name.clone(), columns);
            }
            if let Some(p) = &binding.policies {
                self.collect(&p.mapping, &[]);
            }
        }
        for view in views {
            self.collect(&view.bindings, &view.views);
            self.collect(&view.row_access_mapping, &[]);
            let columns = view_columns(view);
            let inferred = if view.sql.trim().is_empty() {
                None
            } else {
                infer_query_columns(&view.sql, self)
            };
            let columns = merge_view_columns(columns, inferred);
            if !columns.is_empty() {
                self.views.insert(view.name.clone(), columns);
            }
        }
    }

    pub(super) fn lookup(&self, parts: &[String]) -> Option<Vec<ColumnInfo>> {
        if parts.is_empty() {
            return None;
        }
        let maps = [&self.tables, &self.views, &self.streams];
        let joined = parts.join(".");
        if let Some(cols) = maps.iter().find_map(|map| map.get(&joined)).or_else(|| {
            maps.iter().find_map(|map| {
                map.iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(&joined))
                    .map(|(_, cols)| cols)
            })
        }) {
            return Some(cols.clone());
        }
        if parts.len() == 1 {
            let mut hits = Vec::new();
            for map in maps {
                for (name, cols) in map {
                    if name
                        .rsplit('.')
                        .next()
                        .is_some_and(|last| last.eq_ignore_ascii_case(&parts[0]))
                    {
                        hits.push(cols.clone());
                    }
                }
            }
            if hits.len() == 1 {
                return hits.pop();
            }
        }
        None
    }
}

fn infer_query_columns(sql: &str, catalog: &TypeCatalog) -> Option<Vec<ColumnInfo>> {
    let statement = crate::engine::parse_one(sql).ok()?;
    let DFStatement::Statement(inner) = statement else {
        return None;
    };
    let ast::Statement::Query(mut query) = *inner else {
        return None;
    };
    query_columns(&mut query, catalog).ok()
}

#[derive(Clone)]
pub(super) struct RelationSchema {
    pub(super) qualifier: Vec<String>,
    pub(super) columns: Vec<ColumnInfo>,
}

fn qualifier_matches(relation: &[String], wanted: &[String]) -> bool {
    if wanted.is_empty() {
        return true;
    }
    relation.len() >= wanted.len()
        && relation[relation.len() - wanted.len()..]
            .iter()
            .zip(wanted)
            .all(|(a, b)| a == b)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct QualifiedColumnName {
    qualifier: Vec<String>,
    name: String,
}

impl QualifiedColumnName {
    fn cmp_wildcard(&self, other: &Self) -> std::cmp::Ordering {
        self.qualifier
            .len()
            .cmp(&other.qualifier.len())
            .then_with(|| self.qualifier.cmp(&other.qualifier))
            .then_with(|| self.name.cmp(&other.name))
    }
}

#[derive(Clone)]
struct QualifiedColumn {
    qualifier: Vec<String>,
    info: ColumnInfo,
}

#[derive(Default)]
struct FactorInfo {
    relations: Vec<RelationSchema>,
    schema: Vec<QualifiedColumn>,
    using_groups: Vec<Vec<QualifiedColumnName>>,
}

impl FactorInfo {
    fn from_relation(relation: RelationSchema) -> Self {
        let qualifier = relation.qualifier.clone();
        let schema = relation
            .columns
            .iter()
            .cloned()
            .map(|info| QualifiedColumn {
                qualifier: qualifier.clone(),
                info,
            })
            .collect();
        Self {
            relations: vec![relation],
            schema,
            using_groups: Vec::new(),
        }
    }
}

struct FromInfo {
    relations: Vec<RelationSchema>,
    star: Vec<ColumnInfo>,
}

fn wildcard_output(
    schema: &[QualifiedColumn],
    using_groups: &[Vec<QualifiedColumnName>],
) -> Vec<ColumnInfo> {
    let output_keys: HashSet<(Vec<String>, String)> = schema
        .iter()
        .map(|c| (c.qualifier.clone(), c.info.name.clone()))
        .collect();
    let mut excluded: HashSet<(Vec<String>, String)> = HashSet::new();
    for group in using_groups {
        let mut keys: Vec<QualifiedColumnName> = group
            .iter()
            .filter(|k| output_keys.contains(&(k.qualifier.clone(), k.name.clone())))
            .cloned()
            .collect();
        keys.sort_by(QualifiedColumnName::cmp_wildcard);
        keys.dedup();
        let mut seen_names = HashSet::new();
        for key in keys {
            if !seen_names.insert(key.name.clone()) {
                excluded.insert((key.qualifier, key.name));
            }
        }
    }
    schema
        .iter()
        .filter(|c| !excluded.contains(&(c.qualifier.clone(), c.info.name.clone())))
        .map(|c| c.info.clone())
        .collect()
}

#[derive(Clone, Default)]
pub(super) struct ScopeStack<'a> {
    /// Relation scopes from innermost to outermost.
    levels: Vec<&'a [RelationSchema]>,
}

impl<'a> ScopeStack<'a> {
    pub(super) fn from_relations(relations: &'a [RelationSchema], outer: &ScopeStack<'a>) -> Self {
        let mut levels = Vec::with_capacity(outer.levels.len() + 1);
        levels.push(relations);
        levels.extend_from_slice(&outer.levels);
        Self { levels }
    }

    fn find_column(&self, qualifier: Option<&[String]>, name: &str) -> Option<ColumnInfo> {
        for level in &self.levels {
            let mut hit: Option<ColumnInfo> = None;
            let mut count = 0usize;
            let mut matched_qualifier = qualifier.is_none();
            for relation in *level {
                if qualifier.is_some_and(|q| !qualifier_matches(&relation.qualifier, q)) {
                    continue;
                }
                if qualifier.is_some() {
                    matched_qualifier = true;
                }
                for column in &relation.columns {
                    if column.name == name {
                        hit = Some(column.clone());
                        count += 1;
                    }
                }
            }
            if qualifier.is_some() && !matched_qualifier {
                continue;
            }
            match count {
                0 if qualifier.is_none() => continue,
                1 => return hit,
                _ => return None,
            }
        }
        None
    }
}

pub(super) fn object_name_parts(name: &ObjectName) -> Vec<String> {
    name.0
        .iter()
        .filter_map(|p| match p {
            ObjectNamePart::Identifier(i) => Some(i.value.clone()),
            ObjectNamePart::Function(_) => None,
        })
        .collect()
}

fn cast_type_name(text: &str) -> String {
    let upper = text.trim().to_ascii_uppercase();
    let base = upper.split('(').next().unwrap_or("").trim();
    match base {
        "VARIANT" | "OBJECT" | "ARRAY" => base.to_string(),
        "VARCHAR" | "STRING" | "TEXT" | "CHAR" | "CHARACTER" | "CHAR VARYING"
        | "CHARACTER VARYING" => "VARCHAR".into(),
        "BIGINT" | "INT" | "INTEGER" | "SMALLINT" | "TINYINT" | "BYTEINT" => "BIGINT".into(),
        _ => upper,
    }
}

fn is_semi_structured_type(ty: &str) -> bool {
    matches!(
        ty.trim().to_ascii_uppercase().as_str(),
        "VARIANT" | "OBJECT" | "ARRAY"
    )
}

/// The common logical type of result candidates (CASE) or COALESCE arguments.
/// SQL NULL is neutral; every other branch must agree, so mixed VARCHAR and
/// semi-structured branches stay UNKNOWN rather than being misclassified.
fn common_logical_type(types: impl IntoIterator<Item = String>) -> String {
    let mut common: Option<String> = None;
    let mut saw_null = false;
    for ty in types {
        if ty.is_empty() || ty.eq_ignore_ascii_case("NULL") {
            saw_null = true;
            continue;
        }
        if ty.eq_ignore_ascii_case("UNKNOWN") {
            return "UNKNOWN".into();
        }
        match &common {
            None => common = Some(ty),
            Some(existing) if existing.eq_ignore_ascii_case(&ty) => {}
            Some(_) => return "UNKNOWN".into(),
        }
    }
    common.unwrap_or_else(|| {
        if saw_null {
            "NULL".into()
        } else {
            "UNKNOWN".into()
        }
    })
}

fn common_logical_type_ai(types: impl IntoIterator<Item = String>) -> String {
    let all: Vec<String> = types.into_iter().collect();
    let mut semi: Option<&'static str> = None;
    for ty in &all {
        if let Some(kind) = variant_kind_of(ty) {
            semi = Some(match semi {
                None => kind,
                Some(existing) if existing == kind => existing,
                Some(_) => "VARIANT",
            });
        }
    }
    if let Some(kind) = semi {
        return kind.to_string();
    }
    common_logical_type(all)
}

fn merge_logical_types(types: impl IntoIterator<Item = String>, ai_semi: bool) -> String {
    if ai_semi {
        common_logical_type_ai(types)
    } else {
        common_logical_type(types)
    }
}

pub(super) struct ScopeCastPass<'a> {
    scopes: ScopeStack<'a>,
    ctes: &'a BTreeMap<String, Vec<ColumnInfo>>,
    catalog: &'a TypeCatalog,
    skip_query_depth: usize,
    subquery_types: HashMap<String, String>,
}

impl<'a> ScopeCastPass<'a> {
    pub(super) fn new(
        scopes: ScopeStack<'a>,
        ctes: &'a BTreeMap<String, Vec<ColumnInfo>>,
        catalog: &'a TypeCatalog,
    ) -> Self {
        Self {
            scopes,
            ctes,
            catalog,
            skip_query_depth: 0,
            subquery_types: HashMap::new(),
        }
    }

    fn rewrite_expr(&mut self, expr: &mut Expr) -> Result<()> {
        match expr.visit(self) {
            ControlFlow::Continue(()) => Ok(()),
            ControlFlow::Break(e) => Err(e),
        }
    }

    fn rewrite_values(&mut self, values: &mut ast::Values) -> Result<Vec<ColumnInfo>> {
        let mut types: Vec<Option<String>> = Vec::new();
        for row in &mut values.rows {
            for (index, expr) in row.content.iter_mut().enumerate() {
                self.rewrite_expr(expr)?;
                let (ty, _) = self.expr_type(expr);
                if types.len() <= index {
                    types.resize_with(index + 1, || None);
                }
                types[index] = Some(match types[index].take() {
                    Some(existing) => merge_logical_types([existing, ty], self.catalog.ai_semi),
                    None => ty,
                });
            }
        }
        Ok(types
            .into_iter()
            .map(|ty| ColumnInfo {
                name: String::new(),
                logical_type: ty.unwrap_or_default(),
            })
            .collect())
    }

    fn rewrite(&self, expr: &mut Expr) -> Result<()> {
        match expr {
            Expr::Cast {
                kind,
                expr: inner,
                data_type,
                ..
            } => {
                let target = parse_cast_target(data_type)?;
                let try_cast = cast_is_try(kind);
                let replacement = match &target {
                    CastTarget::Variant(_) => cast_function_name(&target, try_cast),
                    CastTarget::Varchar | CastTarget::Bigint => matches!(
                        self.expr_type(inner).0.as_str(),
                        "VARIANT" | "OBJECT" | "ARRAY"
                    )
                    .then(|| cast_function_name(&target, try_cast))
                    .flatten(),
                    CastTarget::Other => None,
                };
                if let Some(name) = replacement {
                    let call = make_call(&name, std::slice::from_ref(inner))?;
                    *expr = call;
                }
                Ok(())
            }
            Expr::Function(f) => {
                if let Some(parts) = function_parts(&f.name)
                    && let [name] = parts.as_slice()
                    && matches!(
                        name.as_str(),
                        "OBJECT_CONSTRUCT"
                            | "OBJECT_CONSTRUCT_KEEP_NULL"
                            | "ARRAY_CONSTRUCT_COMPACT"
                            | "OBJECT_DELETE"
                            | "ARRAY_CAT"
                            | "STRIP_NULL_VALUE"
                    )
                {
                    let FunctionArguments::List(list) = &f.args else {
                        return Err(EngineError::syntax("Expected function arguments"));
                    };
                    if list.duplicate_treatment.is_some()
                        || !list.clauses.is_empty()
                        || f.over.is_some()
                        || f.filter.is_some()
                    {
                        return Err(EngineError::syntax("Unexpected function modifier"));
                    }
                    let n = list.args.len();
                    let valid = match name.as_str() {
                        "ARRAY_CAT" => n == 2,
                        "OBJECT_DELETE" => n >= 2,
                        "STRIP_NULL_VALUE" => n == 1,
                        "ARRAY_CONSTRUCT_COMPACT" => true,
                        _ => n.is_multiple_of(2),
                    };
                    if !valid {
                        return Err(EngineError::syntax(format!("Invalid arguments for {name}")));
                    }
                    let mut args = vec![];
                    for (i, a) in list.args.iter().enumerate() {
                        let v = unnamed_function_arg(a).ok_or_else(|| {
                            EngineError::unsupported("Expected positional expressions")
                        })?;
                        let ty = self.expr_type(v).0;
                        let semi = is_semi_structured_type(&ty);
                        let scalar = name == "ARRAY_CONSTRUCT_COMPACT"
                            || (name.starts_with("OBJECT_CONSTRUCT") && i % 2 == 1);
                        let key = (name.starts_with("OBJECT_CONSTRUCT") && i % 2 == 0)
                            || (name == "OBJECT_DELETE" && i > 0);
                        if key && semi {
                            args.push(make_call(
                                "__lh_variant_cast_varchar",
                                std::slice::from_ref(v),
                            )?);
                        } else if scalar && !semi {
                            args.push(make_call("TO_JSON", std::slice::from_ref(v))?);
                        } else {
                            if (name == "ARRAY_CAT"
                                || name == "STRIP_NULL_VALUE"
                                || (name == "OBJECT_DELETE" && i == 0))
                                && !semi
                                && ty != "NULL"
                            {
                                return Err(EngineError::new(
                                    crate::error::ErrorCode::InvalidValueForType,
                                    format!("{name} expects semi-structured input"),
                                ));
                            }
                            args.push(v.clone());
                        }
                    }
                    if args.is_empty() {
                        let null = Expr::Value(ast::Value::Null.into());
                        args.push(null.clone());
                        if name.starts_with("OBJECT") {
                            args.push(null);
                        }
                    }
                    *expr = make_call(&format!("__lh_{}", name.to_ascii_lowercase()), &args)?;
                    return Ok(());
                }
                if let Some(parts) = function_parts(&f.name)
                    && let [name] = parts.as_slice()
                    && matches!(
                        name.as_str(),
                        "IS_ARRAY"
                            | "IS_OBJECT"
                            | "ARRAY_SIZE"
                            | "ARRAY_COMPACT"
                            | "ARRAY_REVERSE"
                            | "OBJECT_KEYS"
                    )
                {
                    let arg = single_function_arg(f).ok_or_else(|| {
                        EngineError::syntax(format!("{name} expects one argument"))
                    })?;
                    let ty = self.expr_type(arg).0;
                    if ty != "NULL" && !is_semi_structured_type(&ty) {
                        return Err(EngineError::new(
                            crate::error::ErrorCode::InvalidValueForType,
                            format!("{name} requires a semi-structured argument"),
                        ));
                    }
                    *expr = make_call(
                        &format!("__lh_{}", name.to_ascii_lowercase()),
                        std::slice::from_ref(arg),
                    )?;
                    return Ok(());
                }
                if function_parts(&f.name).is_some_and(|parts| parts == ["IS_NULL_VALUE"])
                    && let Some(arg) = single_function_arg(f)
                {
                    if !is_semi_structured_type(&self.expr_type(arg).0) {
                        let arg = arg.clone();
                        let call = make_call("__lh_value_is_null_value", &[arg])?;
                        *expr = call;
                    }
                    return Ok(());
                }
                if function_parts(&f.name).is_some_and(|parts| parts == ["TO_JSON"])
                    && let Some(arg) = single_function_arg(f)
                    && is_semi_structured_type(&self.expr_type(arg).0)
                {
                    let call = make_call("__lh_variant_to_json", std::slice::from_ref(arg))?;
                    *expr = call;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn expr_type(&self, expr: &Expr) -> (String, bool) {
        match expr {
            Expr::Identifier(i) => self
                .scopes
                .find_column(None, &i.value)
                .map(|c| (c.logical_type, true))
                .unwrap_or_else(|| ("UNKNOWN".into(), true)),
            Expr::CompoundIdentifier(parts) => {
                let Some(last) = parts.last() else {
                    return ("UNKNOWN".into(), true);
                };
                if last.value.eq_ignore_ascii_case("NEXTVAL") {
                    return ("BIGINT".into(), false);
                }
                if parts.len() < 2 {
                    return self
                        .scopes
                        .find_column(None, &last.value)
                        .map(|c| (c.logical_type, true))
                        .unwrap_or_else(|| ("UNKNOWN".into(), true));
                }
                let qualifier: Vec<String> = parts[..parts.len() - 1]
                    .iter()
                    .map(|p| p.value.clone())
                    .collect();
                self.scopes
                    .find_column(Some(&qualifier), &last.value)
                    .map(|c| (c.logical_type, true))
                    .unwrap_or_else(|| ("UNKNOWN".into(), true))
            }
            Expr::JsonAccess { .. } => ("VARIANT".into(), true),
            Expr::Nested(e) => self.expr_type(e),
            Expr::Cast { data_type, .. } => (cast_type_name(&data_type.to_string()), true),
            Expr::Subquery(query) => {
                let ty = self
                    .subquery_types
                    .get(&query.to_string())
                    .cloned()
                    .unwrap_or_else(|| "UNKNOWN".into());
                (ty, true)
            }
            Expr::Exists { .. } | Expr::InSubquery { .. } => ("BOOLEAN".into(), true),
            Expr::Case {
                conditions,
                else_result,
                ..
            } => {
                let types = conditions
                    .iter()
                    .map(|c| self.expr_type(&c.result).0)
                    .chain(else_result.iter().map(|e| self.expr_type(e).0));
                (merge_logical_types(types, self.catalog.ai_semi), true)
            }
            Expr::TypedString(typed) => {
                let text = typed.data_type.to_string().to_ascii_uppercase();
                let ty = match text.split('(').next().unwrap_or("").trim() {
                    "DATE" => "DATE",
                    "TIME" => "TIME",
                    "TIMESTAMP" | "TIMESTAMP_NTZ" | "DATETIME" => "TIMESTAMP_NTZ",
                    "TIMESTAMP_LTZ" => "TIMESTAMP_LTZ",
                    "TIMESTAMP_TZ" => "TIMESTAMP_TZ",
                    _ => "UNKNOWN",
                };
                (ty.into(), true)
            }
            Expr::Value(value) => {
                let ty = match &value.value {
                    ast::Value::Null => "NULL",
                    ast::Value::Boolean(_) => "BOOLEAN",
                    ast::Value::Number(n, _) if n.parse::<i64>().is_ok() => "BIGINT",
                    ast::Value::Number(..) => "UNKNOWN",
                    ast::Value::SingleQuotedString(_)
                    | ast::Value::DollarQuotedString(_)
                    | ast::Value::TripleSingleQuotedString(_)
                    | ast::Value::TripleDoubleQuotedString(_)
                    | ast::Value::EscapedStringLiteral(_)
                    | ast::Value::UnicodeStringLiteral(_)
                    | ast::Value::SingleQuotedByteStringLiteral(_)
                    | ast::Value::DoubleQuotedByteStringLiteral(_)
                    | ast::Value::TripleSingleQuotedByteStringLiteral(_)
                    | ast::Value::TripleDoubleQuotedByteStringLiteral(_)
                    | ast::Value::SingleQuotedRawStringLiteral(_)
                    | ast::Value::DoubleQuotedRawStringLiteral(_)
                    | ast::Value::TripleSingleQuotedRawStringLiteral(_)
                    | ast::Value::TripleDoubleQuotedRawStringLiteral(_)
                    | ast::Value::NationalStringLiteral(_)
                    | ast::Value::QuoteDelimitedStringLiteral(_)
                    | ast::Value::NationalQuoteDelimitedStringLiteral(_)
                    | ast::Value::HexStringLiteral(_)
                    | ast::Value::DoubleQuotedString(_) => "VARCHAR",
                    _ => "UNKNOWN",
                };
                (ty.into(), true)
            }
            Expr::Function(f) => {
                if let Some(parts) = function_parts(&f.name)
                    && let [name] = parts.as_slice()
                {
                    let ty = match name.as_str() {
                        "OBJECT_CONSTRUCT"
                        | "__LH_OBJECT_CONSTRUCT"
                        | "OBJECT_CONSTRUCT_KEEP_NULL"
                        | "__LH_OBJECT_CONSTRUCT_KEEP_NULL"
                        | "OBJECT_DELETE"
                        | "__LH_OBJECT_DELETE" => Some("OBJECT"),
                        "STRIP_NULL_VALUE"
                        | "__LH_STRIP_NULL_VALUE"
                        | "PARSE_JSON"
                        | "TRY_PARSE_JSON" => Some("VARIANT"),
                        "SPLIT" | "__LH_SPLIT" => Some("ARRAY"),
                        n if crate::functions::is_calendar_extractor(
                            n.strip_prefix("__LH_").unwrap_or(n),
                        ) =>
                        {
                            Some("BIGINT")
                        }
                        "ARRAY_SIZE" | "__LH_ARRAY_SIZE" => Some("BIGINT"),
                        "ARRAY_CONSTRUCT_COMPACT"
                        | "__LH_ARRAY_CONSTRUCT_COMPACT"
                        | "ARRAY_CAT"
                        | "__LH_ARRAY_CAT"
                        | "ARRAY_COMPACT"
                        | "__LH_ARRAY_COMPACT"
                        | "ARRAY_REVERSE"
                        | "__LH_ARRAY_REVERSE"
                        | "OBJECT_KEYS"
                        | "__LH_OBJECT_KEYS" => Some("ARRAY"),
                        "BOOLAND_AGG" | "BOOLOR_AGG" | "BOOL_AND" | "BOOL_OR" | "IS_ARRAY"
                        | "__LH_IS_ARRAY" | "IS_OBJECT" | "__LH_IS_OBJECT" => Some("BOOLEAN"),
                        "PREVIOUS_DAY"
                        | "__LH_PREVIOUS_DAY"
                        | "NEXT_DAY"
                        | "__LH_NEXT_DAY"
                        | "DATE_FROM_PARTS"
                        | "__LH_DATE_FROM_PARTS" => Some("DATE"),
                        "TRY_TO_BOOLEAN"
                        | "__LH_TRY_TO_BOOLEAN"
                        | "STARTSWITH"
                        | "ENDSWITH"
                        | "STARTS_WITH"
                        | "ENDS_WITH" => Some("BOOLEAN"),
                        "TRY_TO_DOUBLE" | "__LH_TRY_TO_DOUBLE" | "SQUARE" | "__LH_SQUARE" => {
                            Some("DOUBLE")
                        }
                        "INITCAP" | "__LH_INITCAP" | "TRANSLATE" | "__LH_TRANSLATE" => {
                            Some("VARCHAR")
                        }
                        "EDITDISTANCE" | "__LH_EDITDISTANCE" | "CHARINDEX" | "__LH_CHARINDEX" => {
                            Some("BIGINT")
                        }
                        "BASE64_ENCODE"
                        | "__LH_BASE64_ENCODE"
                        | "BASE64_DECODE_STRING"
                        | "__LH_BASE64_DECODE_STRING"
                        | "TRY_BASE64_DECODE_STRING"
                        | "__LH_TRY_BASE64_DECODE_STRING" => Some("VARCHAR"),
                        "SPACE" | "__LH_SPACE" | "INSERT" | "__LH_INSERT" => Some("VARCHAR"),
                        "STRTOK" | "__LH_STRTOK" | "DAYNAME" | "MONTHNAME" | "SPLIT_PART"
                        | "__LH_DAYNAME" | "__LH_MONTHNAME" | "__LH_SPLIT_PART" => Some("VARCHAR"),
                        "HOUR" | "MINUTE" | "SECOND" | "__LH_HOUR" | "__LH_MINUTE"
                        | "__LH_SECOND" => Some("BIGINT"),
                        "TIME_FROM_PARTS" | "__LH_TIME_FROM_PARTS" => Some("TIME"),
                        "TIMESTAMP_FROM_PARTS"
                        | "__LH_TIMESTAMP_FROM_PARTS"
                        | "TRY_TO_TIMESTAMP"
                        | "__LH_TRY_TO_TIMESTAMP" => Some("TIMESTAMP_NTZ"),
                        "TRY_TO_DATE"
                        | "__LH_TRY_TO_DATE"
                        | "LAST_DAY"
                        | "__LH_LAST_DAY_MONTH"
                        | "__LH_LAST_DAY_QUARTER"
                        | "__LH_LAST_DAY_YEAR" => Some("DATE"),
                        "TO_JSON" | "__LH_VARIANT_TO_JSON" => Some("VARCHAR"),
                        "IS_NULL_VALUE" | "__LH_VALUE_IS_NULL_VALUE" => Some("BOOLEAN"),
                        "__LH_VARIANT_GET" => Some("VARIANT"),
                        "__LH_VARIANT_CAST_VARIANT" | "__LH_VARIANT_TRY_CAST_VARIANT" => {
                            Some("VARIANT")
                        }
                        "__LH_VARIANT_CAST_OBJECT" | "__LH_VARIANT_TRY_CAST_OBJECT" => {
                            Some("OBJECT")
                        }
                        "__LH_VARIANT_CAST_ARRAY" | "__LH_VARIANT_TRY_CAST_ARRAY" => Some("ARRAY"),
                        "__LH_VARIANT_CAST_VARCHAR" | "__LH_VARIANT_TRY_CAST_VARCHAR" => {
                            Some("VARCHAR")
                        }
                        "__LH_VARIANT_CAST_BIGINT" | "__LH_VARIANT_TRY_CAST_BIGINT" => {
                            Some("BIGINT")
                        }
                        "__LH_TEXT_FROM_HEX" => Some("VARCHAR"),
                        "__LH_FLAT_VALUE" | "__LH_FLAT_THIS" | "__LH_FLAT_PARENT" => {
                            Some("VARIANT")
                        }
                        "__LH_FLAT_KEY" | "__LH_FLAT_PATH" => Some("VARCHAR"),
                        "__LH_FLAT_SEQ" | "__LH_FLAT_INDEX" => Some("BIGINT"),
                        "RLIKE" | "REGEXP_LIKE" => Some("BOOLEAN"),
                        "LISTAGG" | "STRING_AGG" | "__LH_LISTAGG" => Some("VARCHAR"),
                        "DATEDIFF" => Some("BIGINT"),
                        _ => None,
                    };
                    if let Some(ty) = ty {
                        return (ty.to_string(), true);
                    }
                    if matches!(name.as_str(), "RLIKE" | "REGEXP_LIKE") {
                        return ("BOOLEAN".into(), true);
                    }
                    if matches!(name.as_str(), "LISTAGG" | "STRING_AGG" | "__LH_LISTAGG") {
                        return ("VARCHAR".into(), true);
                    }
                    if name.as_str() == "DATEDIFF" || name.as_str().starts_with("__LH_DATEDIFF_") {
                        return ("BIGINT".into(), true);
                    }
                    if name.as_str().starts_with("__LH_DATEADD_") {
                        let part = name
                            .strip_prefix("__LH_DATEADD_")
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        if let FunctionArguments::List(list) = &f.args
                            && let Some(arg) = list.args.get(1).and_then(unnamed_function_arg)
                        {
                            let input = self.expr_type(arg).0;
                            return (dateadd_logical_type(&part, &input), true);
                        }
                        return ("UNKNOWN".into(), true);
                    }
                    if matches!(name.as_str(), "ADD_MONTHS" | "__LH_ADD_MONTHS")
                        && let FunctionArguments::List(list) = &f.args
                        && let Some(arg) = list.args.first().and_then(unnamed_function_arg)
                    {
                        return (self.expr_type(arg).0, true);
                    }
                    if name.as_str() == "DATEADD" {
                        if let FunctionArguments::List(list) = &f.args
                            && let [p, _, value] = list.args.as_slice()
                            && let FunctionArg::Unnamed(FunctionArgExpr::Expr(p)) = p
                            && let FunctionArg::Unnamed(FunctionArgExpr::Expr(value)) = value
                            && let Some(part) = date_part_from_expr(p)
                        {
                            let input = self.expr_type(value).0;
                            return (dateadd_logical_type(part, &input), true);
                        }
                        return ("UNKNOWN".into(), true);
                    }
                    if matches!(name.as_str(), "DECODE" | "__LH_DECODE") {
                        if let FunctionArguments::List(list) = &f.args {
                            let count = list.args.len();
                            if count >= 3
                                && list.args.iter().all(|a| unnamed_function_arg(a).is_some())
                            {
                                let pairs = (count - 1) / 2;
                                let mut types = Vec::new();
                                for i in 0..pairs {
                                    if let Some(arg) =
                                        list.args.get(2 + 2 * i).and_then(unnamed_function_arg)
                                    {
                                        types.push(self.expr_type(arg).0);
                                    }
                                }
                                if count % 2 == 0
                                    && let Some(arg) =
                                        list.args.get(count - 1).and_then(unnamed_function_arg)
                                {
                                    types.push(self.expr_type(arg).0);
                                }
                                if !types.is_empty() {
                                    return (
                                        merge_logical_types(types, self.catalog.ai_semi),
                                        true,
                                    );
                                }
                            }
                        }
                        return ("UNKNOWN".into(), true);
                    }
                    if matches!(name.as_str(), "IFF" | "NVL2") {
                        if let FunctionArguments::List(list) = &f.args
                            && let [_, when_true, when_false] = list.args.as_slice()
                            && let Some(when_true) = unnamed_function_arg(when_true)
                            && let Some(when_false) = unnamed_function_arg(when_false)
                        {
                            return (
                                merge_logical_types(
                                    [self.expr_type(when_true).0, self.expr_type(when_false).0],
                                    self.catalog.ai_semi,
                                ),
                                true,
                            );
                        }
                        return ("UNKNOWN".into(), true);
                    }
                    if name.as_str() == "NULLIF"
                        && let FunctionArguments::List(list) = &f.args
                        && let Some(first) = list.args.first().and_then(unnamed_function_arg)
                    {
                        return (self.expr_type(first).0, true);
                    }
                    if name.as_str() == "DATE_TRUNC"
                        && let FunctionArguments::List(list) = &f.args
                        && list.args.len() == 2
                        && let Some(value) = unnamed_function_arg(&list.args[1])
                    {
                        let ty = self.expr_type(value).0;
                        return (
                            if temporal_type_of(&ty).is_some() {
                                ty
                            } else {
                                "UNKNOWN".into()
                            },
                            true,
                        );
                    }
                    if matches!(
                        name.as_str(),
                        "COALESCE"
                            | "IFNULL"
                            | "NVL"
                            | "GREATEST"
                            | "LEAST"
                            | "GREATEST_IGNORE_NULLS"
                            | "LEAST_IGNORE_NULLS"
                    ) && let FunctionArguments::List(list) = &f.args
                    {
                        let mut types = Vec::with_capacity(list.args.len());
                        for arg in &list.args {
                            match arg {
                                FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => {
                                    types.push(self.expr_type(expr).0);
                                }
                                _ => return ("UNKNOWN".into(), true),
                            }
                        }
                        if !types.is_empty() {
                            return (merge_logical_types(types, self.catalog.ai_semi), true);
                        }
                    }
                    if let Some(arg) = type_preserving_function_arg(f, name) {
                        let (ty, _) = self.expr_type(arg);
                        if matches!(name.as_str(), "LAG" | "LEAD")
                            && let FunctionArguments::List(list) = &f.args
                        {
                            let default = list.args.get(2).and_then(unnamed_function_arg);
                            if self.catalog.ai_semi {
                                if let Some(default) = default {
                                    return (
                                        merge_logical_types([ty, self.expr_type(default).0], true),
                                        true,
                                    );
                                }
                            } else if ty.eq_ignore_ascii_case("NULL")
                                && let Some(default) = default
                            {
                                return (self.expr_type(default).0, true);
                            }
                        }
                        return (ty, true);
                    }
                }
                ("UNKNOWN".into(), true)
            }
            _ => ("UNKNOWN".into(), true),
        }
    }
}

impl VisitorMut for ScopeCastPass<'_> {
    type Break = EngineError;

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<EngineError> {
        if self.skip_query_depth > 0 {
            self.skip_query_depth += 1;
            return ControlFlow::Continue(());
        }
        let mut analyzer = Analyzer::new(self.catalog);
        match analyzer.rewrite_query_scoped(query, self.ctes, &self.scopes) {
            Ok(cols) => {
                let ty = if cols.len() == 1 {
                    cols[0].logical_type.clone()
                } else {
                    "UNKNOWN".into()
                };
                self.subquery_types.insert(query.to_string(), ty);
                self.skip_query_depth = 1;
                ControlFlow::Continue(())
            }
            Err(e) => ControlFlow::Break(e),
        }
    }

    fn post_visit_query(&mut self, _query: &mut Query) -> ControlFlow<EngineError> {
        if self.skip_query_depth > 0 {
            self.skip_query_depth -= 1;
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<EngineError> {
        if self.skip_query_depth > 0 {
            return ControlFlow::Continue(());
        }
        if let Err(e) = self.rewrite(expr) {
            return ControlFlow::Break(e);
        }
        ControlFlow::Continue(())
    }
}

pub(super) struct Analyzer<'a> {
    catalog: &'a TypeCatalog,
}

fn apply_column_aliases(columns: &mut [ColumnInfo], alias: Option<&TableAlias>) {
    if let Some(alias) = alias
        && !alias.columns.is_empty()
        && alias.columns.len() == columns.len()
    {
        for (col, new_name) in columns.iter_mut().zip(&alias.columns) {
            col.name = new_name.name.value.clone();
        }
    }
}

impl<'a> Analyzer<'a> {
    pub(super) fn new(catalog: &'a TypeCatalog) -> Self {
        Self { catalog }
    }

    fn rewrite_expr_casts(
        &self,
        expr: &mut Expr,
        relations: &[RelationSchema],
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
        outer_scopes: &ScopeStack<'_>,
    ) -> Result<()> {
        let mut pass = ScopeCastPass::new(
            ScopeStack::from_relations(relations, outer_scopes),
            ctes,
            self.catalog,
        );
        pass.rewrite_expr(expr)
    }

    pub(super) fn table_factor_columns(
        &mut self,
        factor: &mut TableFactor,
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
        outer_scopes: &ScopeStack<'_>,
    ) -> Result<Vec<RelationSchema>> {
        Ok(self
            .table_factor_info(factor, ctes, outer_scopes)?
            .relations)
    }

    fn table_factor_info(
        &mut self,
        factor: &mut TableFactor,
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
        outer_scopes: &ScopeStack<'_>,
    ) -> Result<FactorInfo> {
        match factor {
            TableFactor::Table {
                name, alias, args, ..
            } => {
                if args.is_some() {
                    return Ok(FactorInfo::default());
                }
                let parts = object_name_parts(name);
                let from_cte = if parts.len() == 1 {
                    ctes.get(&parts[0]).cloned().or_else(|| {
                        ctes.iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case(&parts[0]))
                            .map(|(_, v)| v.clone())
                    })
                } else {
                    None
                };
                let columns = from_cte.or_else(|| self.catalog.lookup(&parts));
                let Some(mut columns) = columns else {
                    return Ok(FactorInfo::default());
                };
                let qualifier = if let Some(alias) = alias {
                    apply_column_aliases(&mut columns, Some(alias));
                    vec![alias.name.value.clone()]
                } else {
                    parts
                };
                Ok(FactorInfo::from_relation(RelationSchema {
                    qualifier,
                    columns,
                }))
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let mut columns = self.rewrite_query_scoped(subquery, ctes, outer_scopes)?;
                apply_column_aliases(&mut columns, alias.as_ref());
                let qualifier = alias
                    .as_ref()
                    .map(|a| vec![a.name.value.clone()])
                    .unwrap_or_default();
                Ok(FactorInfo::from_relation(RelationSchema {
                    qualifier,
                    columns,
                }))
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias,
            } => {
                let inner =
                    self.table_with_joins_info(table_with_joins, ctes, outer_scopes, true)?;
                if let Some(alias) = alias {
                    let mut columns: Vec<ColumnInfo> =
                        inner.schema.into_iter().map(|c| c.info).collect();
                    apply_column_aliases(&mut columns, Some(alias));
                    let qualifier = vec![alias.name.value.clone()];
                    Ok(FactorInfo::from_relation(RelationSchema {
                        qualifier,
                        columns,
                    }))
                } else {
                    Ok(inner)
                }
            }
            TableFactor::TableFunction { expr, alias } => {
                if let Expr::Function(f) = expr
                    && is_flatten(&f.name)
                {
                    let columns = flat_column_infos();
                    let qualifier = alias
                        .as_ref()
                        .map(|a| vec![a.name.value.clone()])
                        .unwrap_or_default();
                    Ok(FactorInfo::from_relation(RelationSchema {
                        qualifier,
                        columns,
                    }))
                } else {
                    Ok(FactorInfo::default())
                }
            }
            TableFactor::Function { name, alias, .. } if is_flatten(name) => {
                let columns = flat_column_infos();
                let qualifier = alias
                    .as_ref()
                    .map(|a| vec![a.name.value.clone()])
                    .unwrap_or_default();
                Ok(FactorInfo::from_relation(RelationSchema {
                    qualifier,
                    columns,
                }))
            }
            _ => Ok(FactorInfo::default()),
        }
    }

    fn table_with_joins_info(
        &mut self,
        item: &mut TableWithJoins,
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
        outer_scopes: &ScopeStack<'_>,
        rewrite_on: bool,
    ) -> Result<FactorInfo> {
        let mut info = self.table_factor_info(&mut item.relation, ctes, outer_scopes)?;
        for join in &mut item.joins {
            let right = self.table_factor_info(&mut join.relation, ctes, outer_scopes)?;
            let FactorInfo {
                relations: right_relations,
                schema: right_schema,
                using_groups: right_groups,
            } = right;
            info.relations.extend(right_relations);
            info.using_groups.extend(right_groups);
            let group = using_join_group(
                join_constraint_ref(&join.join_operator),
                &info.schema,
                &right_schema,
            );
            if !group.is_empty() {
                info.using_groups.push(group);
            }
            use ast::JoinOperator as J;
            match &join.join_operator {
                J::Semi(_) | J::LeftSemi(_) | J::Anti(_) | J::LeftAnti(_) => {}
                J::RightSemi(_) | J::RightAnti(_) => {
                    info.schema = right_schema;
                }
                _ => info.schema.extend(right_schema),
            }
        }
        if rewrite_on {
            let mut pass = ScopeCastPass::new(
                ScopeStack::from_relations(&info.relations, outer_scopes),
                ctes,
                self.catalog,
            );
            for join in &mut item.joins {
                if let Some(expr) = join_on_mut(&mut join.join_operator) {
                    pass.rewrite_expr(expr)?;
                }
            }
        }
        Ok(info)
    }

    fn relations_from(
        &mut self,
        from: &mut [TableWithJoins],
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
        outer_scopes: &ScopeStack<'_>,
    ) -> Result<FromInfo> {
        let mut relations = Vec::new();
        let mut schema = Vec::new();
        let mut using_groups = Vec::new();
        for item in from {
            let info = self.table_with_joins_info(item, ctes, outer_scopes, false)?;
            relations.extend(info.relations);
            schema.extend(info.schema);
            using_groups.extend(info.using_groups);
        }
        let star = wildcard_output(&schema, &using_groups);
        Ok(FromInfo { relations, star })
    }

    fn rewrite_order_by(
        &mut self,
        order_by: &mut Option<ast::OrderBy>,
        relations: &[RelationSchema],
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
        outer_scopes: &ScopeStack<'_>,
    ) -> Result<()> {
        if let Some(order_by) = order_by
            && let ast::OrderByKind::Expressions(exprs) = &mut order_by.kind
        {
            let mut pass = ScopeCastPass::new(
                ScopeStack::from_relations(relations, outer_scopes),
                ctes,
                self.catalog,
            );
            for item in exprs {
                pass.rewrite_expr(&mut item.expr)?;
            }
        }
        Ok(())
    }

    pub(super) fn rewrite_query(
        &mut self,
        q: &mut Query,
        outer_ctes: &BTreeMap<String, Vec<ColumnInfo>>,
    ) -> Result<Vec<ColumnInfo>> {
        let outer_scopes = ScopeStack::default();
        self.rewrite_query_scoped(q, outer_ctes, &outer_scopes)
    }

    fn rewrite_query_scoped(
        &mut self,
        q: &mut Query,
        outer_ctes: &BTreeMap<String, Vec<ColumnInfo>>,
        outer_scopes: &ScopeStack<'_>,
    ) -> Result<Vec<ColumnInfo>> {
        let Query {
            with,
            body,
            order_by,
            ..
        } = q;
        let mut ctes = outer_ctes.clone();
        if let Some(with) = with {
            for cte in &mut with.cte_tables {
                let mut cols = self.rewrite_query_scoped(&mut cte.query, &ctes, outer_scopes)?;
                if !cte.alias.columns.is_empty() && cte.alias.columns.len() == cols.len() {
                    for (col, new_name) in cols.iter_mut().zip(&cte.alias.columns) {
                        col.name = new_name.name.value.clone();
                    }
                }
                ctes.insert(cte.alias.name.value.clone(), cols);
            }
        }
        match body.as_mut() {
            SetExpr::Select(select) => self.rewrite_select(select, &ctes, order_by, outer_scopes),
            SetExpr::Query(inner) => {
                let cols = self.rewrite_query_scoped(inner, &ctes, outer_scopes)?;
                let relations = vec![RelationSchema {
                    qualifier: Vec::new(),
                    columns: cols.clone(),
                }];
                self.rewrite_order_by(order_by, &relations, &ctes, outer_scopes)?;
                Ok(cols)
            }
            SetExpr::SetOperation { left, right, .. } => {
                let mut left_cols = self.rewrite_set_expr(left, &ctes, outer_scopes)?;
                let right_cols = self.rewrite_set_expr(right, &ctes, outer_scopes)?;
                for (l, r) in left_cols.iter_mut().zip(&right_cols) {
                    l.logical_type = merge_logical_types(
                        [l.logical_type.clone(), r.logical_type.clone()],
                        self.catalog.ai_semi,
                    );
                }
                let relations = vec![RelationSchema {
                    qualifier: Vec::new(),
                    columns: left_cols.clone(),
                }];
                self.rewrite_order_by(order_by, &relations, &ctes, outer_scopes)?;
                Ok(left_cols)
            }
            SetExpr::Values(values) => {
                let cols = {
                    let mut pass = ScopeCastPass::new(
                        ScopeStack::from_relations(&[], outer_scopes),
                        &ctes,
                        self.catalog,
                    );
                    pass.rewrite_values(values)?
                };
                let relations = vec![RelationSchema {
                    qualifier: Vec::new(),
                    columns: cols.clone(),
                }];
                self.rewrite_order_by(order_by, &relations, &ctes, outer_scopes)?;
                Ok(cols)
            }
            _ => Ok(Vec::new()),
        }
    }

    fn rewrite_set_expr(
        &mut self,
        body: &mut SetExpr,
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
        outer_scopes: &ScopeStack<'_>,
    ) -> Result<Vec<ColumnInfo>> {
        match body {
            SetExpr::Select(select) => {
                let mut no_order = None;
                self.rewrite_select(select, ctes, &mut no_order, outer_scopes)
            }
            SetExpr::Query(q) => self.rewrite_query_scoped(q, ctes, outer_scopes),
            SetExpr::SetOperation { left, right, .. } => {
                let mut left_cols = self.rewrite_set_expr(left, ctes, outer_scopes)?;
                let right_cols = self.rewrite_set_expr(right, ctes, outer_scopes)?;
                for (l, r) in left_cols.iter_mut().zip(&right_cols) {
                    l.logical_type = merge_logical_types(
                        [l.logical_type.clone(), r.logical_type.clone()],
                        self.catalog.ai_semi,
                    );
                }
                Ok(left_cols)
            }
            SetExpr::Values(values) => {
                let mut pass = ScopeCastPass::new(
                    ScopeStack::from_relations(&[], outer_scopes),
                    ctes,
                    self.catalog,
                );
                pass.rewrite_values(values)
            }
            _ => Ok(Vec::new()),
        }
    }

    fn rewrite_select(
        &mut self,
        s: &mut ast::Select,
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
        order_by: &mut Option<ast::OrderBy>,
        outer_scopes: &ScopeStack<'_>,
    ) -> Result<Vec<ColumnInfo>> {
        let FromInfo { relations, star } = self.relations_from(&mut s.from, ctes, outer_scopes)?;
        let out = {
            let mut pass = ScopeCastPass::new(
                ScopeStack::from_relations(&relations, outer_scopes),
                ctes,
                self.catalog,
            );
            for item in &mut s.from {
                for join in &mut item.joins {
                    if let Some(expr) = join_on_mut(&mut join.join_operator) {
                        pass.rewrite_expr(expr)?;
                    }
                }
            }
            if let Some(expr) = &mut s.selection {
                pass.rewrite_expr(expr)?;
            }
            if let ast::GroupByExpr::Expressions(exprs, _) = &mut s.group_by {
                for expr in exprs {
                    pass.rewrite_expr(expr)?;
                }
            }
            let originals: Vec<Option<(String, Ident)>> = s
                .projection
                .iter()
                .map(|item| match item {
                    SelectItem::UnnamedExpr(expr) => {
                        Some((expr.to_string(), unnamed_projection_alias(expr)))
                    }
                    _ => None,
                })
                .collect();
            let mut out = Vec::new();
            for (item, original) in s.projection.iter_mut().zip(originals) {
                match item {
                    SelectItem::ExprWithAlias { expr, alias } => {
                        pass.rewrite_expr(expr)?;
                        let (ty, _) = pass.expr_type(expr);
                        out.push(ColumnInfo {
                            name: alias.value.clone(),
                            logical_type: ty,
                        });
                    }
                    SelectItem::UnnamedExpr(expr) => {
                        pass.rewrite_expr(expr)?;
                        let (ty, _) = pass.expr_type(expr);
                        let changed = original
                            .filter(|(before, _)| expr.to_string() != *before)
                            .map(|(_, alias)| alias);
                        if let Some(alias) = changed {
                            *item = SelectItem::ExprWithAlias {
                                expr: expr.clone(),
                                alias: alias.clone(),
                            };
                            out.push(ColumnInfo {
                                name: alias.value,
                                logical_type: ty,
                            });
                        } else {
                            let name = match expr {
                                Expr::Identifier(i) => i.value.clone(),
                                Expr::CompoundIdentifier(parts) => {
                                    parts.last().map(|i| i.value.clone()).unwrap_or_default()
                                }
                                _ => expr.to_string(),
                            };
                            out.push(ColumnInfo {
                                name,
                                logical_type: ty,
                            });
                        }
                    }
                    SelectItem::Wildcard(opts) => {
                        out.extend(apply_wildcard_options(star.clone(), opts, &mut pass)?);
                    }
                    SelectItem::QualifiedWildcard(kind, opts) => {
                        if let SelectItemQualifiedWildcardKind::ObjectName(name) = kind {
                            let wanted = object_name_parts(name);
                            let cols: Vec<ColumnInfo> = relations
                                .iter()
                                .filter(|r| qualifier_matches(&r.qualifier, &wanted))
                                .flat_map(|r| r.columns.iter().cloned())
                                .collect();
                            out.extend(apply_wildcard_options(cols, opts, &mut pass)?);
                        }
                    }
                    SelectItem::ExprWithAliases { .. } => {}
                }
            }
            out
        };
        let mut order_relations = relations;
        let aliases: Vec<ColumnInfo> = out
            .iter()
            .filter(|column| {
                !order_relations
                    .iter()
                    .any(|relation| relation.columns.iter().any(|c| c.name == column.name))
            })
            .cloned()
            .collect();
        if !aliases.is_empty() {
            order_relations.push(RelationSchema {
                qualifier: Vec::new(),
                columns: aliases,
            });
        }
        {
            let mut pass = ScopeCastPass::new(
                ScopeStack::from_relations(&order_relations, outer_scopes),
                ctes,
                self.catalog,
            );
            if let Some(expr) = &mut s.having {
                pass.rewrite_expr(expr)?;
            }
            if let Some(expr) = &mut s.qualify {
                pass.rewrite_expr(expr)?;
            }
        }
        self.rewrite_order_by(order_by, &order_relations, ctes, outer_scopes)?;
        Ok(out)
    }
}

pub(super) fn join_constraint_ref(op: &ast::JoinOperator) -> Option<&ast::JoinConstraint> {
    use ast::JoinOperator as J;
    match op {
        J::Join(c)
        | J::Inner(c)
        | J::Left(c)
        | J::LeftOuter(c)
        | J::Right(c)
        | J::RightOuter(c)
        | J::FullOuter(c)
        | J::CrossJoin(c)
        | J::Semi(c)
        | J::LeftSemi(c)
        | J::RightSemi(c)
        | J::Anti(c)
        | J::LeftAnti(c)
        | J::RightAnti(c)
        | J::StraightJoin(c)
        | J::AsOf { constraint: c, .. } => Some(c),
        _ => None,
    }
}

fn join_on_mut(op: &mut ast::JoinOperator) -> Option<&mut Expr> {
    use ast::JoinConstraint as C;
    use ast::JoinOperator as J;
    let constraint = match op {
        J::Join(c)
        | J::Inner(c)
        | J::Left(c)
        | J::LeftOuter(c)
        | J::Right(c)
        | J::RightOuter(c)
        | J::FullOuter(c)
        | J::CrossJoin(c)
        | J::Semi(c)
        | J::LeftSemi(c)
        | J::RightSemi(c)
        | J::Anti(c)
        | J::LeftAnti(c)
        | J::RightAnti(c)
        | J::StraightJoin(c)
        | J::AsOf { constraint: c, .. } => c,
        _ => return None,
    };
    match constraint {
        C::On(e) => Some(e),
        _ => None,
    }
}

fn using_join_group(
    constraint: Option<&ast::JoinConstraint>,
    left: &[QualifiedColumn],
    right: &[QualifiedColumn],
) -> Vec<QualifiedColumnName> {
    use ast::JoinConstraint as C;
    let keys: Vec<String> = match constraint {
        Some(C::Using(names)) => names
            .iter()
            .filter_map(|name| object_name_parts(name).pop())
            .collect(),
        Some(C::Natural) => {
            let left_names: HashSet<&str> = left.iter().map(|c| c.info.name.as_str()).collect();
            let mut seen = HashSet::new();
            let mut keys = Vec::new();
            for column in right {
                if left_names.contains(column.info.name.as_str())
                    && seen.insert(column.info.name.clone())
                {
                    keys.push(column.info.name.clone());
                }
            }
            keys
        }
        _ => return Vec::new(),
    };
    let mut group = Vec::new();
    for key in keys {
        let Some(l) = left.iter().find(|c| c.info.name == key) else {
            continue;
        };
        let Some(r) = right.iter().find(|c| c.info.name == key) else {
            continue;
        };
        group.push(QualifiedColumnName {
            qualifier: l.qualifier.clone(),
            name: l.info.name.clone(),
        });
        group.push(QualifiedColumnName {
            qualifier: r.qualifier.clone(),
            name: r.info.name.clone(),
        });
    }
    group
}

fn flat_column_infos() -> Vec<ColumnInfo> {
    [
        ("SEQ", "BIGINT"),
        ("KEY", "VARCHAR"),
        ("PATH", "VARCHAR"),
        ("INDEX", "BIGINT"),
        ("VALUE", "VARIANT"),
        ("THIS", "VARIANT"),
    ]
    .into_iter()
    .map(|(name, ty)| ColumnInfo {
        name: name.into(),
        logical_type: ty.into(),
    })
    .collect()
}

#[derive(Default)]
pub(super) struct WildcardSelection {
    excluded: Vec<String>,
    renames: Vec<(String, String)>,
}

impl WildcardSelection {
    pub(super) fn parse(opts: &WildcardAdditionalOptions, flatten: bool) -> Result<Self> {
        use ast::{ExcludeSelectItem, RenameSelectItem};

        if flatten {
            if opts.opt_ilike.is_some() {
                return Err(EngineError::unsupported("Wildcard ILIKE is not supported."));
            }
            if opts.opt_replace.is_some() {
                return Err(EngineError::unsupported(
                    "Wildcard REPLACE is not supported.",
                ));
            }
            if opts.opt_alias.is_some() {
                return Err(EngineError::unsupported(
                    "Wildcard AS alias is not supported.",
                ));
            }
        }

        let last = |n: &ObjectName| -> Result<String> {
            let mut parts = object_name_parts(n);
            if flatten && parts.len() != 1 {
                return Err(EngineError::unsupported(
                    "Qualified EXCLUDE targets are not supported.",
                ));
            }
            Ok(parts.pop().unwrap_or_default())
        };
        let mut excluded: Vec<String> = match &opts.opt_exclude {
            Some(ExcludeSelectItem::Single(n)) => vec![last(n)?],
            Some(ExcludeSelectItem::Multiple(ns)) => {
                ns.iter().map(last).collect::<Result<Vec<_>>>()?
            }
            None => Vec::new(),
        };
        if let Some(e) = &opts.opt_except {
            excluded.push(e.first_element.value.clone());
            excluded.extend(e.additional_elements.iter().map(|i| i.value.clone()));
        }
        let renames: Vec<(String, String)> = match &opts.opt_rename {
            Some(RenameSelectItem::Single(r)) => {
                vec![(r.ident.value.clone(), r.alias.value.clone())]
            }
            Some(RenameSelectItem::Multiple(rs)) => rs
                .iter()
                .map(|r| (r.ident.value.clone(), r.alias.value.clone()))
                .collect(),
            None => Vec::new(),
        };
        Ok(Self { excluded, renames })
    }

    pub(super) fn keep(&self, name: &str) -> bool {
        !self.excluded.iter().any(|excluded| excluded == name)
    }

    fn rename(&self, name: &str) -> Option<&str> {
        self.renames
            .iter()
            .find(|(from, _)| from == name)
            .map(|(_, to)| to.as_str())
    }
}

fn apply_wildcard_options(
    mut cols: Vec<ColumnInfo>,
    opts: &mut WildcardAdditionalOptions,
    pass: &mut ScopeCastPass<'_>,
) -> Result<Vec<ColumnInfo>> {
    let mut replacements = Vec::new();
    if let Some(replace) = &mut opts.opt_replace {
        for item in &mut replace.items {
            pass.rewrite_expr(&mut item.expr)?;
            let (ty, _) = pass.expr_type(&item.expr);
            replacements.push((item.column_name.value.clone(), ty));
        }
    }
    let selection = WildcardSelection::parse(opts, false)?;
    if cols.is_empty() {
        return Ok(cols);
    }
    cols.retain(|c| selection.keep(&c.name));
    for (name, ty) in replacements {
        for c in &mut cols {
            if c.name == name {
                c.logical_type = ty.clone();
            }
        }
    }
    for c in &mut cols {
        if let Some(to) = selection.rename(&c.name) {
            c.name = to.to_string();
        }
    }
    Ok(cols)
}

fn rename_select_item(item: SelectItem, to: &str) -> SelectItem {
    let alias = Ident::with_quote('"', to.to_string());
    match item {
        SelectItem::ExprWithAlias { expr, .. } | SelectItem::UnnamedExpr(expr) => {
            SelectItem::ExprWithAlias { expr, alias }
        }
        other => other,
    }
}

pub(super) fn apply_wildcard_selection(
    columns: Vec<(String, SelectItem)>,
    opts: &WildcardAdditionalOptions,
) -> Result<Vec<SelectItem>> {
    let selection = WildcardSelection::parse(opts, true)?;
    for target in &selection.excluded {
        if !columns.iter().any(|(name, _)| name == target) {
            return Err(EngineError::syntax(format!(
                "EXCLUDE target `{target}` was not found in the FLATTEN wildcard columns."
            )));
        }
    }
    let mut remaining = Vec::with_capacity(columns.len());
    for (name, item) in columns {
        if selection.keep(&name) {
            remaining.push((name, item));
        }
    }
    for (from, _) in &selection.renames {
        if !remaining.iter().any(|(name, _)| name == from) {
            return Err(EngineError::syntax(format!(
                "RENAME target `{from}` was not found in the FLATTEN wildcard columns."
            )));
        }
    }
    let mut out = Vec::with_capacity(remaining.len());
    for (name, item) in remaining {
        let item = match selection.rename(&name) {
            Some(to) => rename_select_item(item, to),
            None => item,
        };
        out.push(item);
    }
    Ok(out)
}

pub(super) fn rewrite_statement_analyzer(
    stmt: &mut ast::Statement,
    analyzer: &mut Analyzer<'_>,
) -> Result<()> {
    let empty = BTreeMap::new();
    let no_scopes = ScopeStack::default();
    match stmt {
        ast::Statement::Query(q) => {
            analyzer.rewrite_query(q, &empty)?;
        }
        ast::Statement::Insert(insert) => {
            if let Some(source) = &mut insert.source {
                analyzer.rewrite_query(source, &empty)?;
            }
        }
        ast::Statement::Update(update) => {
            let mut relations =
                analyzer.table_factor_columns(&mut update.table.relation, &empty, &no_scopes)?;
            for join in &mut update.table.joins {
                relations.extend(analyzer.table_factor_columns(
                    &mut join.relation,
                    &empty,
                    &no_scopes,
                )?);
            }
            for assignment in &mut update.assignments {
                analyzer.rewrite_expr_casts(
                    &mut assignment.value,
                    &relations,
                    &empty,
                    &no_scopes,
                )?;
            }
            if let Some(selection) = &mut update.selection {
                analyzer.rewrite_expr_casts(selection, &relations, &empty, &no_scopes)?;
            }
        }
        ast::Statement::Delete(delete) => {
            let mut relations = Vec::new();
            match &mut delete.from {
                ast::FromTable::WithFromKeyword(tables)
                | ast::FromTable::WithoutKeyword(tables) => {
                    for item in tables {
                        relations.extend(analyzer.table_factor_columns(
                            &mut item.relation,
                            &empty,
                            &no_scopes,
                        )?);
                        for join in &mut item.joins {
                            relations.extend(analyzer.table_factor_columns(
                                &mut join.relation,
                                &empty,
                                &no_scopes,
                            )?);
                        }
                    }
                }
            }
            if let Some(using) = &mut delete.using {
                for item in using {
                    relations.extend(analyzer.table_factor_columns(
                        &mut item.relation,
                        &empty,
                        &no_scopes,
                    )?);
                    for join in &mut item.joins {
                        relations.extend(analyzer.table_factor_columns(
                            &mut join.relation,
                            &empty,
                            &no_scopes,
                        )?);
                    }
                }
            }
            if let Some(selection) = &mut delete.selection {
                analyzer.rewrite_expr_casts(selection, &relations, &empty, &no_scopes)?;
            }
        }
        ast::Statement::Merge(merge) => {
            let mut relations =
                analyzer.table_factor_columns(&mut merge.table, &empty, &no_scopes)?;
            relations.extend(analyzer.table_factor_columns(
                &mut merge.source,
                &empty,
                &no_scopes,
            )?);
            analyzer.rewrite_expr_casts(&mut merge.on, &relations, &empty, &no_scopes)?;
            for clause in &mut merge.clauses {
                if let Some(predicate) = &mut clause.predicate {
                    analyzer.rewrite_expr_casts(predicate, &relations, &empty, &no_scopes)?;
                }
                match &mut clause.action {
                    ast::MergeAction::Update(update) => {
                        for assignment in &mut update.assignments {
                            analyzer.rewrite_expr_casts(
                                &mut assignment.value,
                                &relations,
                                &empty,
                                &no_scopes,
                            )?;
                        }
                        if let Some(pred) = &mut update.update_predicate {
                            analyzer.rewrite_expr_casts(pred, &relations, &empty, &no_scopes)?;
                        }
                        if let Some(pred) = &mut update.delete_predicate {
                            analyzer.rewrite_expr_casts(pred, &relations, &empty, &no_scopes)?;
                        }
                    }
                    ast::MergeAction::Insert(insert) => {
                        if let ast::MergeInsertKind::Values(values) = &mut insert.kind {
                            for row in &mut values.rows {
                                for expr in &mut row.content {
                                    analyzer
                                        .rewrite_expr_casts(expr, &relations, &empty, &no_scopes)?;
                                }
                            }
                        }
                    }
                    ast::MergeAction::Delete { .. } => {}
                }
            }
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn query_columns(query: &mut Query, catalog: &TypeCatalog) -> Result<Vec<ColumnInfo>> {
    let mut analyzer = Analyzer::new(catalog);
    analyzer.rewrite_query(query, &BTreeMap::new())
}

/// Output logical types for AI SQL argument metadata. Mixed expressions that
/// retain a possible semi-structured branch keep that branch instead of being
/// widened to UNKNOWN; normal SQL inference still uses [`query_columns`].
pub(crate) fn query_columns_for_ai(
    query: &mut Query,
    catalog: &TypeCatalog,
) -> Result<Vec<ColumnInfo>> {
    let mut ai_catalog = catalog.clone();
    ai_catalog.ai_semi = true;
    let mut analyzer = Analyzer::new(&ai_catalog);
    analyzer.rewrite_query(query, &BTreeMap::new())
}
