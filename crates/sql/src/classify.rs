//! 文の必要な能力の分類（仕様書 §9「必要な能力」）。
//!
//! 分類は文の先頭の語ではなく、パースした結果（呼び出す関数を含む）で決める。さらに、参照する
//! ビュー・SQL UDF・テーブルに掛かったポリシーの本体を、固定した定義（仕様書 §4.3の13）で展開し、
//! 依存先の能力まで合成する。定義の取得は [`Definitions`] で外から渡す。

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use shirokuma_contracts::capability::Capabilities;
use shirokuma_core::error::{Error, ErrorCode, Result};
use sqlparser::ast::{
    AccessExpr, Expr, FunctionArg, FunctionArgExpr, Ident, ObjectName, ObjectNamePart, Statement,
    TableFactor, Visit, Visitor,
};

use crate::functions;
use crate::query;

/// 名前を補う文脈（現在のデータベースとスキーマ）。
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct NameScope {
    pub database: Option<String>,
    pub schema: Option<String>,
}

/// 固定した定義（ビューのSELECT、ポリシーやUDFの本体の式）と、その中の名前を補う文脈。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Definition {
    /// 循環の検出に使う一意の鍵（オブジェクトIDなど）。
    pub key: String,
    pub text: String,
    pub scope: NameScope,
    /// 保護の境界（Secure View・ポリシーの本体）で、実行者が所有者でない。展開の途中のエラーの中身を伏せる。
    pub redact: bool,
}

/// 名前で引いた関係（テーブル・ビュー）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Relation {
    /// テーブル。掛かっているポリシーの本体（行アクセス・マスキング）。
    Table { policies: Vec<Definition> },
    /// ビュー。ビューに掛かった行アクセスポリシーの本体も持つ。
    View {
        definition: Definition,
        policies: Vec<Definition>,
    },
    /// 見つからない（名前の解決は束縛のときにエラーにする）。
    Unknown,
}

/// 定義の取得。
pub trait Definitions {
    fn relation(&self, scope: &NameScope, name: &[String]) -> Relation;
    /// SQL UDFの本体。
    fn function(&self, scope: &NameScope, name: &[String]) -> Option<Definition>;
}

/// 定義を何も持たない（単体の分類やテスト用）。
pub struct NoDefinitions;

impl Definitions for NoDefinitions {
    fn relation(&self, _: &NameScope, _: &[String]) -> Relation {
        Relation::Unknown
    }

    fn function(&self, _: &NameScope, _: &[String]) -> Option<Definition> {
        None
    }
}

/// 展開の深さの上限。
const MAX_DEPTH: usize = 32;

/// 識別子を正規化する（引用符なしは大文字。仕様書 §3.4）。
pub fn normalize_ident(i: &Ident) -> String {
    if i.quote_style.is_some() {
        i.value.clone()
    } else {
        i.value.to_ascii_uppercase()
    }
}

/// 名前の各部分を正規化する。識別子でない部分があれば `None`。
pub fn normalize_name(n: &ObjectName) -> Option<Vec<String>> {
    n.0.iter()
        .map(|p| match p {
            ObjectNamePart::Identifier(i) => Some(normalize_ident(i)),
            ObjectNamePart::Function(_) => None,
        })
        .collect()
}

/// CTEの名前の見え方（宣言の順。`WITH RECURSIVE` ではすべて）。
///
/// クエリに入るときに [`CteScopes::enter`]、出るときに [`CteScopes::leave`] を呼ぶ。CTEの本体では、
/// それより前に宣言したCTE（再帰では自分を含むすべて）だけが見え、主の本体ではすべてが見える。
#[derive(Default)]
pub struct CteScopes {
    visible: BTreeSet<String>,
    saved: Vec<BTreeSet<String>>,
    frames: Vec<CteFrame>,
}

struct CteFrame {
    owner: *const sqlparser::ast::Query,
    bodies: Vec<*const sqlparser::ast::Query>,
    names: Vec<String>,
    recursive: bool,
    base: BTreeSet<String>,
}

impl CteScopes {
    pub fn enter(&mut self, q: &sqlparser::ast::Query) {
        self.saved.push(self.visible.clone());
        if let Some(f) = self.frames.last()
            && let Some(i) = f.bodies.iter().position(|b| std::ptr::eq(*b, q))
        {
            let upto = if f.recursive { f.names.len() } else { i };
            let mut v = f.base.clone();
            v.extend(f.names[..upto].iter().cloned());
            self.visible = v;
        }
        if let Some(with) = &q.with {
            let names: Vec<String> = with
                .cte_tables
                .iter()
                .map(|c| normalize_ident(&c.alias.name))
                .collect();
            let base = self.visible.clone();
            self.visible.extend(names.iter().cloned());
            self.frames.push(CteFrame {
                owner: q,
                bodies: with
                    .cte_tables
                    .iter()
                    .map(|c| &*c.query as *const _)
                    .collect(),
                names,
                recursive: with.recursive,
                base,
            });
        }
    }

    pub fn leave(&mut self, q: &sqlparser::ast::Query) {
        if self.frames.last().is_some_and(|f| std::ptr::eq(f.owner, q)) {
            self.frames.pop();
        }
        if let Some(v) = self.saved.pop() {
            self.visible = v;
        }
    }

    pub fn contains(&self, name: &str) -> bool {
        self.visible.contains(name)
    }
}

struct Walker<'d> {
    // AT and BEFORE are represented as functions in the AST, not scalar UDFs.
    versions: BTreeSet<*const Expr>,
    // AI_CLASSIFY の第2引数の `ARRAY_CONSTRUCT(...)` は配列構文であり、UDF ではない。
    classify_arrays: BTreeSet<*const Expr>,
    defs: &'d dyn Definitions,
    scope: NameScope,
    stack: Vec<String>,
    caps: Capabilities,
    /// 書き込みの対象（基本の読取を加えない関係）。
    skip_read: BTreeSet<Vec<String>>,
    /// 見えているCTEの名前と、入れ子のクエリに入る前の状態。
    ctes: CteScopes,
    /// 展開し終えた定義の能力（同じ定義を何度も参照しても、展開は1回にする）。
    done: BTreeMap<String, Capabilities>,
}

impl Walker<'_> {
    fn with_definition(
        &mut self,
        def: &Definition,
        f: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        if let Some(c) = self.done.get(&def.key) {
            self.caps.insert(*c);
            return Ok(());
        }
        if self.stack.contains(&def.key) {
            return Err(Error::new(
                ErrorCode::SyntaxError,
                "SQL compilation error: recursive definition",
            ));
        }
        if self.stack.len() >= MAX_DEPTH {
            return Err(Error::new(
                ErrorCode::SyntaxError,
                "SQL compilation error: definitions are nested too deeply",
            ));
        }
        let saved = std::mem::replace(&mut self.scope, def.scope.clone());
        let saved_skip = std::mem::take(&mut self.skip_read);
        // 定義の中では、外側の文のCTEは見えない。
        let saved_ctes = std::mem::take(&mut self.ctes);
        self.stack.push(def.key.clone());
        let outer_caps = std::mem::replace(&mut self.caps, Capabilities::NONE);
        let r = match f(self) {
            // 所有者でない保護の境界の内側のエラーは、中身（関数や参照先の名前）を伏せる（仕様書 §8.5）。
            Err(e) if def.redact => Err(Error::new(e.code, crate::bind::REDACTED_ERROR)),
            other => other,
        };
        let own = std::mem::replace(&mut self.caps, outer_caps);
        self.caps.insert(own);
        if r.is_ok() {
            self.done.insert(def.key.clone(), own);
        }
        self.stack.pop();
        self.scope = saved;
        self.skip_read = saved_skip;
        self.ctes = saved_ctes;
        r
    }

    fn expand_query(&mut self, def: &Definition) -> Result<()> {
        self.with_definition(def, |w| {
            let stmt = query::parse_statement(&def.text)?;
            w.walk(&stmt)
        })
    }

    fn expand_expr(&mut self, def: &Definition) -> Result<()> {
        self.with_definition(def, |w| {
            let expr = query::parse_expr(&def.text)?;
            w.walk(&expr)
        })
    }

    fn walk<V: Visit>(&mut self, node: &V) -> Result<()> {
        match node.visit(self) {
            ControlFlow::Continue(()) => Ok(()),
            ControlFlow::Break(e) => Err(e),
        }
    }

    fn relation(&mut self, name: &ObjectName) -> Result<()> {
        let Some(parts) = normalize_name(name) else {
            return Ok(());
        };
        // 対象の最初の出現だけを外す（`INSERT INTO t SELECT ... FROM t` の読み取りは数える）。
        let target = self.skip_read.remove(&parts);
        if !target {
            self.caps.insert(Capabilities::READ);
        }
        // CTEの参照（本体はその場で分類する）。
        if !target && parts.len() == 1 && self.ctes.contains(&parts[0]) {
            return Ok(());
        }
        match self.defs.relation(&self.scope, &parts) {
            Relation::Table { policies } => {
                for p in &policies {
                    self.expand_expr(p)?;
                }
            }
            Relation::View {
                definition,
                policies,
            } => {
                for p in &policies {
                    self.expand_expr(p)?;
                }
                self.expand_query(&definition)?;
            }
            Relation::Unknown => {}
        }
        Ok(())
    }

    fn mark_classify_array(&mut self, f: &sqlparser::ast::Function) {
        let is_unqualified = |name: &ObjectName, expected: &str| matches!(normalize_name(name).as_deref(), Some([part]) if part == expected);
        if !is_unqualified(&f.name, "AI_CLASSIFY") {
            return;
        }
        let Some(args) = query::arguments(f) else {
            return;
        };
        let Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(arg))) = args.get(1) else {
            return;
        };
        let Expr::Function(array) = arg else {
            return;
        };
        if is_unqualified(&array.name, "ARRAY_CONSTRUCT") {
            self.classify_arrays.insert(std::ptr::from_ref(arg));
        }
    }

    fn function(&mut self, name: &ObjectName) -> Result<()> {
        let Some(parts) = normalize_name(name) else {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                format!("Function {name} is not supported."),
            ));
        };
        if crate::history::is_function(&parts) {
            self.caps.insert(Capabilities::READ);
            return Ok(());
        }
        if parts.len() == 1
            && let Some(c) = functions::builtin(&parts[0])
        {
            self.caps.insert(c);
            return Ok(());
        }
        if parts.len() == 3 && parts[..2] == functions::CORTEX_SCHEMA {
            self.caps.insert(Capabilities::EGRESS);
            return Ok(());
        }
        if let Some(def) = self.defs.function(&self.scope, &parts) {
            return self.expand_expr(&def);
        }
        Err(Error::new(
            ErrorCode::ObjectNotFound,
            format!(
                "SQL compilation error: Unknown function {}.",
                parts.join(".")
            ),
        ))
    }
}

impl Visitor for Walker<'_> {
    type Break = Error;

    fn pre_visit_query(&mut self, q: &sqlparser::ast::Query) -> ControlFlow<Error> {
        self.ctes.enter(q);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, q: &sqlparser::ast::Query) -> ControlFlow<Error> {
        self.ctes.leave(q);
        ControlFlow::Continue(())
    }

    fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<Error> {
        match self.relation(relation) {
            Ok(()) => ControlFlow::Continue(()),
            Err(e) => ControlFlow::Break(e),
        }
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Error> {
        if let TableFactor::Table {
            version: Some(sqlparser::ast::TableVersion::Function(expr)),
            ..
        } = factor
        {
            self.versions.insert(expr);
        }
        // `name(args)` の表関数。ただし `FROM @stage (...)` はステージ参照。
        let stage = matches!(
            factor,
            TableFactor::Table { name, .. } if crate::stage::is_stage_name(name).is_some()
        );
        if stage {
            self.caps.insert(Capabilities::READ);
            return ControlFlow::Continue(());
        }
        let r = match factor {
            TableFactor::Table {
                name,
                args: Some(_),
                ..
            } => self.function(name),
            TableFactor::Function { name, .. } => self.function(name),
            _ => Ok(()),
        };
        match r {
            Ok(()) => ControlFlow::Continue(()),
            Err(e) => ControlFlow::Break(e),
        }
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Error> {
        if let Expr::Function(f) = expr {
            self.mark_classify_array(f);
        }
        let r = match expr {
            Expr::Function(_) if self.versions.remove(&std::ptr::from_ref(expr)) => Ok(()),
            Expr::Function(_) if self.classify_arrays.remove(&std::ptr::from_ref(expr)) => Ok(()),
            Expr::Function(f) => self.function(&f.name),
            // `seq.NEXTVAL`（列名と区別できない場合も書込として扱う。広く分類する側に倒す）。
            Expr::CompoundIdentifier(parts)
                if parts
                    .last()
                    .is_some_and(|p| normalize_ident(p) == functions::NEXTVAL) =>
            {
                self.caps.insert(functions::nextval());
                Ok(())
            }
            // `x[0].NEXTVAL` などのフィールドの参照も同じく扱う。
            Expr::CompoundFieldAccess { access_chain, .. }
                if access_chain.iter().any(|a| {
                    matches!(a, AccessExpr::Dot(Expr::Identifier(i))
                        if normalize_ident(i) == functions::NEXTVAL)
                }) =>
            {
                self.caps.insert(functions::nextval());
                Ok(())
            }
            _ => Ok(()),
        };
        match r {
            Ok(()) => ControlFlow::Continue(()),
            Err(e) => ControlFlow::Break(e),
        }
    }
}

/// 単独の `SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY` か（仕様書 §9.14.3、ai-governance §1）。
///
/// トークン単位で厳密に照合する。引用符なしの識別子は大文字・小文字を区別せず大文字に正規化し、
/// 引用符付きの識別子はそのまま（大文字・小文字を区別して）照合する。末尾の `;` は1つだけ許す。
pub fn is_ai_usage_history(sql: &str) -> bool {
    use crate::lexer::{Kind, Token, tokenize};

    let Ok(tokens) = tokenize(sql) else {
        return false;
    };
    let tokens: &[Token] = if tokens.last().is_some_and(|t| t.is_symbol(";")) {
        &tokens[..tokens.len() - 1]
    } else {
        &tokens
    };
    let matches_ident = |token: &Token, expected: &str| match &token.kind {
        Kind::Word(word) => word.eq_ignore_ascii_case(expected),
        Kind::Quoted(quoted) => quoted == expected,
        _ => false,
    };
    let [select, star, from, database, dot1, schema, dot2, view] = tokens else {
        return false;
    };
    select.is_word("SELECT")
        && star.is_symbol("*")
        && from.is_word("FROM")
        && matches_ident(database, "SHIROKUMA")
        && dot1.is_symbol(".")
        && matches_ident(schema, "ACCOUNT_USAGE")
        && dot2.is_symbol(".")
        && matches_ident(view, "AI_USAGE_HISTORY")
}

/// sqlparserで読んだ文の必要な能力。
pub fn statement_capabilities(
    stmt: &Statement,
    defs: &dyn Definitions,
    scope: &NameScope,
) -> Result<Capabilities> {
    if crate::ml::inference_statement(stmt)?.is_some() {
        return Ok(Capabilities::READ);
    }
    let mut w = Walker {
        versions: BTreeSet::new(),
        classify_arrays: BTreeSet::new(),
        defs,
        scope: scope.clone(),
        stack: Vec::new(),
        caps: Capabilities::NONE,
        skip_read: BTreeSet::new(),
        ctes: CteScopes::default(),
        done: BTreeMap::new(),
    };
    match stmt {
        Statement::Query(_) => {
            w.caps.insert(Capabilities::READ);
            w.walk(stmt)?;
        }
        Statement::Insert(insert) => {
            // 対象のテーブルは読まない（ポリシーの本体は書き込み後の検査で評価するので合成する）。
            w.caps.insert(Capabilities::WRITE);
            if let sqlparser::ast::TableObject::TableName(n) = &insert.table
                && let Some(parts) = normalize_name(n)
            {
                w.skip_read.insert(parts);
            }
            w.walk(stmt)?;
        }
        Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_) => {
            w.caps.insert(Capabilities::WRITE.union(Capabilities::READ));
            w.walk(stmt)?;
        }
        Statement::Explain { statement, .. } => {
            return statement_capabilities(statement, defs, scope);
        }
        other => {
            return Err(unclassified(other));
        }
    }
    Ok(w.caps)
}

/// 分類のない文のエラー。
pub fn unclassified(stmt: &Statement) -> Error {
    let text = stmt.to_string();
    let head: String = text
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    Error::new(
        ErrorCode::FeatureNotSupported,
        format!("Statement '{head} ...' is not supported."),
    )
}
