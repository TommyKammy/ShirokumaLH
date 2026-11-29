//! カタログから定義を引く（能力の合成。仕様書 §9「必要な能力」）。
//!
//! 能力の合成は認可と別に行う。見えない定義も、文が実際に評価するものは合成に含める
//! （広く分類する側に倒す）。名前を引けないものは [`Relation::Unknown`] にし、エラーは束縛に任せる。

use shirokuma_core::catalog::{Catalog, Detail};
use shirokuma_core::id::ObjectId;
use shirokuma_core::ident::Ident;
use shirokuma_core::kind::ObjectKind;

use crate::classify::{Definition, Definitions, NameScope, Relation};

/// カタログの定義（文の開始時に固定した版を渡す）。
pub struct CatalogDefinitions<'a> {
    pub catalog: &'a Catalog,
}

/// オブジェクトの親のデータベースとスキーマの名前（定義の中の名前を補う文脈）。
pub fn scope_of(catalog: &Catalog, id: ObjectId) -> NameScope {
    let schema = catalog.object(id).and_then(|o| o.parent);
    let database = schema
        .and_then(|s| catalog.object(s))
        .and_then(|s| s.parent);
    NameScope {
        database: database
            .and_then(|d| catalog.object(d))
            .map(|d| d.name.as_str().to_string()),
        schema: schema
            .and_then(|s| catalog.object(s))
            .map(|s| s.name.as_str().to_string()),
    }
}

/// スキーマ内のオブジェクトを名前で引く（権限は見ない）。
pub fn lookup_in_schema(
    catalog: &Catalog,
    scope: &NameScope,
    kinds: &[ObjectKind],
    name: &[String],
) -> Option<ObjectId> {
    let (db, schema, object) = match name {
        [o] => (scope.database.as_deref()?, scope.schema.as_deref()?, o),
        [s, o] => (scope.database.as_deref()?, s.as_str(), o),
        [d, s, o] => (d.as_str(), s.as_str(), o),
        _ => return None,
    };
    let ident = |s: &str| Ident::quoted(s, false).ok();
    let db = catalog.lookup(ObjectKind::Database, None, &ident(db)?)?;
    let schema = catalog.lookup(ObjectKind::Schema, Some(db), &ident(schema)?)?;
    let object = ident(object)?;
    kinds
        .iter()
        .find_map(|k| catalog.lookup(*k, Some(schema), &object))
        .filter(|id| catalog.is_live(*id))
}

/// テーブルに掛かったポリシーの本体。
pub fn table_policies(catalog: &Catalog, table: ObjectId) -> Vec<Definition> {
    catalog
        .assignments_on(table)
        .filter_map(|a| {
            let policy = catalog.object(a.policy)?;
            let detail = policy.detail.policy()?;
            Some(Definition {
                key: format!("{:x}", a.policy.0),
                text: detail.body.clone(),
                scope: scope_of(catalog, a.policy),
            })
        })
        .collect()
}

impl Definitions for CatalogDefinitions<'_> {
    fn relation(&self, scope: &NameScope, name: &[String]) -> Relation {
        let Some(id) = lookup_in_schema(
            self.catalog,
            scope,
            &[ObjectKind::Table, ObjectKind::View],
            name,
        ) else {
            return Relation::Unknown;
        };
        let Some(o) = self.catalog.object(id) else {
            return Relation::Unknown;
        };
        match &o.detail {
            Detail::Table { .. } => Relation::Table {
                policies: table_policies(self.catalog, id),
            },
            Detail::View { definition, .. } => Relation::View {
                definition: Definition {
                    key: format!("{:x}", id.0),
                    text: definition.clone(),
                    scope: scope_of(self.catalog, id),
                },
                policies: table_policies(self.catalog, id),
            },
            _ => Relation::Unknown,
        }
    }

    fn function(&self, scope: &NameScope, name: &[String]) -> Option<Definition> {
        let id = lookup_in_schema(self.catalog, scope, &[ObjectKind::Function], name)?;
        match &self.catalog.object(id)?.detail {
            Detail::Function { body, .. } => Some(Definition {
                key: format!("{:x}", id.0),
                text: body.clone(),
                scope: scope_of(self.catalog, id),
            }),
            _ => None,
        }
    }
}
