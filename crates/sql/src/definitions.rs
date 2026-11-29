//! カタログから定義を引く（能力の合成。仕様書 §9「必要な能力」）。
//!
//! 能力の合成は認可と別に行う。見えない定義も、文が実際に評価するものは合成に含める
//! （広く分類する側に倒す）。名前を引けないものは [`Relation::Unknown`] にし、エラーは束縛に任せる。

use std::collections::BTreeSet;

use shirokuma_core::catalog::{Catalog, Detail};
use shirokuma_core::id::ObjectId;
use shirokuma_core::ident::Ident;
use shirokuma_core::kind::ObjectKind;

use crate::classify::{Definition, Definitions, NameScope, Relation};

/// カタログの定義（文の開始時に固定した版を渡す）。
pub struct CatalogDefinitions<'a> {
    pub catalog: &'a Catalog,
    /// 実行者の有効なロール。保護の境界の所有者でなければ、展開の途中のエラーを伏せる。
    /// `None` なら、保護の境界の内側はすべて伏せる。
    pub invoker: Option<&'a BTreeSet<ObjectId>>,
}

impl CatalogDefinitions<'_> {
    fn hidden(&self, owner: ObjectId) -> bool {
        self.invoker.is_none_or(|roles| !roles.contains(&owner))
    }

    /// 実行者から見えないオブジェクトか（見えないものの定義から出たエラーで、中身を明かさない）。
    fn invisible(&self, id: ObjectId) -> bool {
        self.invoker
            .is_none_or(|roles| !self.catalog.is_visible(roles, id))
    }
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

/// テーブルに掛かったポリシーの本体。`hidden(所有ロール)` が真なら、展開の途中のエラーを伏せる。
pub fn table_policies(
    catalog: &Catalog,
    table: ObjectId,
    hidden: impl Fn(ObjectId) -> bool,
) -> Vec<Definition> {
    catalog
        .assignments_on(table)
        .filter_map(|a| {
            let policy = catalog.object(a.policy)?;
            let detail = policy.detail.policy()?;
            Some(Definition {
                key: format!("{:x}", a.policy.0),
                text: detail.body.clone(),
                scope: scope_of(catalog, a.policy),
                redact: hidden(policy.owner),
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
                policies: table_policies(self.catalog, id, |o| self.hidden(o)),
            },
            Detail::View {
                definition, secure, ..
            } => Relation::View {
                definition: Definition {
                    key: format!("{:x}", id.0),
                    text: definition.clone(),
                    scope: scope_of(self.catalog, id),
                    redact: self.invisible(id) || (*secure && self.hidden(o.owner)),
                },
                policies: table_policies(self.catalog, id, |o| self.hidden(o)),
            },
            _ => Relation::Unknown,
        }
    }

    fn function(&self, scope: &NameScope, name: &[String]) -> Option<Definition> {
        let id = lookup_in_schema(self.catalog, scope, &[ObjectKind::Function], name)?;
        let o = self.catalog.object(id)?;
        match &o.detail {
            Detail::Function { body, secure, .. } => Some(Definition {
                key: format!("{:x}", id.0),
                text: body.clone(),
                scope: scope_of(self.catalog, id),
                redact: self.invisible(id) || (*secure && self.hidden(o.owner)),
            }),
            _ => None,
        }
    }
}
