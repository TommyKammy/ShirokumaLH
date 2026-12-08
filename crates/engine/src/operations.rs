//! 書き込みの担当（段階0の計画05a。仕様書 §3.6、§7.4）。
//!
//! 操作の台帳（[`shirokuma_core::operation::Ledger`]）を1手ずつ永続化しながら、Icebergへのコミットを進める。
//! 台帳の正本は制御プレーン（Account DO。計画06以降）で、ここでは [`LedgerStore`] がその代わりをする。
//! 各永続化の直後と送信の前後で、テストから処理を止められる（[`Faults`]）。止まった後に同じ操作IDで
//! 呼び直す（再送）と、台帳と証跡から続きを決める。
//!
//! 1. 受付（操作IDの時刻、同じIDの再送、対象のテーブルの隔離を確かめる）
//! 2. 書き込みの借用（ファイルを書く前に、プレフィックスを登録する）
//! 3. 準備（データファイルとマニフェストを書き、コミットの本文を作る）
//! 4. 子要求の記録（不変の要求本文、結果の要約）
//! 5. **送信の境界**: 「送信した可能性あり」に移してから送る
//! 6. 応答の記録と決着（確定・不成立・結果不明）、借用の解放
//!
//! 再送で決着させる順は、証跡 → 冪等キーの再送（カタログの設定が許し、期限内の場合だけ。計画05b）→
//! DMLの要件失効の立証（必要ならフェンス）→ 結果不明のまま維持。再送の成功は、証跡を確かめてから確定にする（版は証跡から決める。仕様書 §3.6.3）。
//! 不成立にするのは、カタログの設定に書いた「立証できる応答」だけ（仕様書 §3.6.4の3）。
//!
//! 同じ担当に同じ操作IDの要求が同時に来たら、1つだけが進み、ほかはその結果を待つ（仕様書 §3.6.1）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use shirokuma_core::id::{ObjectId, OperationId, Timestamp};
use shirokuma_core::operation::{
    Begun, ChildSpec, ChildState, ChildTarget, CommittedVersion, Endpoint, Ledger, LedgerConfig,
    Operation, OperationKind, OperationRequest, OperationState, PublishedColumn, PublishedVersion,
    ResendVerdict, classify_resend, request_hash,
};

use crate::engine::{
    Binding, ColumnSpec, CommitOutcome, Engine, Prepared, StatementScope, commit_outcome,
};
use crate::error::{EngineError, ErrorCode, Result};
use crate::physical::Evidence;
use crate::snapshot::CommitBody;

mod clone_ops;
pub use clone_ops::{CloneTableItem, CloneTablesRequest};

/// 時計（テストでは固定の時計を使う）。
pub trait Clock: Send + Sync {
    fn now(&self) -> Timestamp;
}

/// システムの時計。
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        let micros = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros() as i64)
            .unwrap_or(0);
        Timestamp(micros)
    }
}

/// 固定の時計（ミリ秒で進める）。
pub struct FixedClock(AtomicI64);

impl FixedClock {
    pub fn at_millis(ms: i64) -> FixedClock {
        FixedClock(AtomicI64::new(ms))
    }

    pub fn set_millis(&self, ms: i64) {
        self.0.store(ms, Ordering::SeqCst);
    }
}

impl Clock for FixedClock {
    fn now(&self) -> Timestamp {
        Timestamp(self.0.load(Ordering::SeqCst) * 1000)
    }
}

/// 処理を止める場所（障害の注入）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultPoint {
    /// 操作の受付を永続化した直後。
    AfterBegin,
    /// 書き込みの借用を永続化した直後。
    AfterLease,
    /// 子要求（要求本文）を永続化した直後。
    AfterChild,
    /// 「送信した可能性あり」を永続化した直後・送る前。
    AfterClaim,
    /// 送った直後・応答を受ける前（応答の喪失）。
    AfterSend,
    /// 応答と決着を永続化した直後。
    AfterRecord,
    /// 公開の直前。
    BeforePublish,
    /// 公開を永続化した直後（公開のトランザクションの応答の喪失）。
    AfterPublish,
    /// 冪等キーで送り直す直前（計画05b）。
    BeforeResend,
    /// 冪等キーで送り直した直後・応答を記録する前（復旧処理の応答の喪失）。
    AfterResend,
}

/// 注入した停止のエラーのメッセージの先頭。
pub const INJECTED_STOP: &str = "injected stop at";

/// 障害の注入。止める場所を1回ずつ仕掛ける。
#[derive(Default)]
pub struct Faults {
    /// 止める場所と、あと何回目に止めるか（1なら次に通った時）。
    armed: Mutex<Vec<(FaultPoint, usize)>>,
    cleanup_failures: AtomicUsize,
}

impl Faults {
    pub fn arm(&self, point: FaultPoint) {
        self.arm_nth(point, 1);
    }

    /// `n` 回目にその場所を通った時に止める（複数の子要求のうち、特定の子要求で止めるため）。
    pub fn arm_nth(&self, point: FaultPoint, n: usize) {
        if let Ok(mut a) = self.armed.lock() {
            a.push((point, n.max(1)));
        }
    }

    /// 証跡の掃除を `n` 回続けて失敗させる。
    pub fn fail_cleanup(&self, n: usize) {
        self.cleanup_failures.store(n, Ordering::SeqCst);
    }

    pub(crate) fn hit(&self, point: FaultPoint) -> Result<()> {
        let fire = match self.armed.lock() {
            Ok(mut a) => match a.iter().position(|(p, _)| *p == point) {
                Some(i) if a[i].1 <= 1 => {
                    a.remove(i);
                    true
                }
                Some(i) => {
                    a[i].1 -= 1;
                    false
                }
                None => false,
            },
            Err(_) => false,
        };
        if fire {
            return Err(EngineError::internal(format!("{INJECTED_STOP} {point:?}")));
        }
        Ok(())
    }
}

/// 注入した停止か。
pub fn is_injected_stop(e: &EngineError) -> bool {
    e.message.starts_with(INJECTED_STOP)
}

/// 台帳の保存先（Account DOの代わり）。変更は台帳の写しに当て、成功したときだけ置き換える（1回の永続化）。
pub struct LedgerStore {
    ledger: Mutex<Ledger>,
    persists: AtomicUsize,
}

impl LedgerStore {
    pub fn new(config: LedgerConfig) -> LedgerStore {
        LedgerStore {
            ledger: Mutex::new(Ledger::new(config)),
            persists: AtomicUsize::new(0),
        }
    }

    pub fn update<R>(&self, f: impl FnOnce(&mut Ledger) -> shirokuma_core::Result<R>) -> Result<R> {
        let mut guard = self
            .ledger
            .lock()
            .map_err(|_| EngineError::internal("ledger lock poisoned"))?;
        let mut next = guard.clone();
        let r = f(&mut next).map_err(|e| EngineError::new(e.code, e.message))?;
        *guard = next;
        self.persists.fetch_add(1, Ordering::SeqCst);
        Ok(r)
    }

    pub fn read<R>(&self, f: impl FnOnce(&Ledger) -> R) -> R {
        let guard = self.ledger.lock().unwrap_or_else(|p| p.into_inner());
        f(&guard)
    }

    /// 永続化の回数。
    pub fn persists(&self) -> usize {
        self.persists.load(Ordering::SeqCst)
    }
}

/// 公開の時点の再認可（制御プレーンの権限の判定の代わり）。
pub trait PublishGate: Send + Sync {
    fn may_publish(&self, op: &Operation) -> bool;
}

/// 切り替えられる再認可（テスト用。間の `REVOKE` を表す）。
pub struct FlagGate(AtomicBool);

impl FlagGate {
    pub fn new(allow: bool) -> FlagGate {
        FlagGate(AtomicBool::new(allow))
    }

    pub fn set(&self, allow: bool) {
        self.0.store(allow, Ordering::SeqCst);
    }
}

impl PublishGate for FlagGate {
    fn may_publish(&self, _op: &Operation) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// DMLの要求。
#[derive(Clone, Debug)]
pub struct WriteRequest {
    pub id: OperationId,
    pub principal: String,
    pub sql: String,
    pub scope: StatementScope,
    /// 書き込みの対象の物理名。
    pub namespace: String,
    pub table: String,
}

/// 列の変更。
#[derive(Clone, Debug)]
pub enum SchemaChange {
    AddColumn(ColumnSpec),
    DropColumn(String),
}

/// 列の変更の要求。
#[derive(Clone, Debug)]
pub struct SchemaChangeRequest {
    pub id: OperationId,
    pub principal: String,
    pub namespace: String,
    pub table: String,
    pub change: SchemaChange,
}

/// テーブルの作成の要求。
#[derive(Clone, Debug)]
pub struct CreateTableRequest {
    pub id: OperationId,
    pub principal: String,
    pub object: ObjectId,
    pub namespace: String,
    pub physical_name: String,
    pub columns: Vec<ColumnSpec>,
}

/// 操作の結果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperationResult {
    pub state: OperationState,
    /// 結果の要約（変更した行数など）。
    pub result: Option<String>,
    /// 確定した版（子要求ごと）。
    pub committed: Vec<CommittedVersion>,
}

impl OperationResult {
    fn of(op: &Operation) -> OperationResult {
        OperationResult {
            state: op.state,
            result: op.result.clone(),
            committed: op
                .children
                .iter()
                .filter_map(|c| c.committed.clone())
                .collect(),
        }
    }
}

/// `PT30M`・`PT1H`・`P1D` などのISO 8601の期間を秒にする。読めなければ `None`。
pub fn parse_duration_seconds(s: &str) -> Option<i64> {
    let rest = s.strip_prefix('P')?;
    let (days, time) = match rest.split_once('T') {
        Some((d, t)) => (d, t),
        None => (rest, ""),
    };
    let mut total = 0i64;
    if !days.is_empty() {
        total += days.strip_suffix('D')?.parse::<i64>().ok()? * 86_400;
    }
    let mut num = String::new();
    for ch in time.chars() {
        match ch {
            '0'..='9' => num.push(ch),
            'H' | 'M' | 'S' => {
                let v: i64 = num.parse().ok()?;
                num.clear();
                total += v * match ch {
                    'H' => 3600,
                    'M' => 60,
                    _ => 1,
                };
            }
            _ => return None,
        }
    }
    if !num.is_empty() {
        return None;
    }
    Some(total)
}

fn error_summary(e: &EngineError) -> String {
    format!("error {}: {}", e.code, e.message)
}

/// 失敗した操作の、記録した結果の要約からエラーを作り直す（再送は最初の結果を返す）。
fn replay_error(op: &Operation) -> EngineError {
    let fallback = || {
        EngineError::new(
            ErrorCode::CommitConflict,
            "the operation failed; retry with a new operation ID",
        )
    };
    let Some(r) = op.result.as_deref().and_then(|r| r.strip_prefix("error ")) else {
        return fallback();
    };
    let Some((code, message)) = r.split_once(": ") else {
        return fallback();
    };
    match shirokuma_core::ErrorCode::ALL
        .iter()
        .find(|c| c.as_str() == code)
    {
        Some(c) => EngineError::new(*c, message),
        None => fallback(),
    }
}

/// 書き込みの担当。
pub struct Coordinator {
    engine: Arc<Engine>,
    store: Arc<LedgerStore>,
    clock: Arc<dyn Clock>,
    faults: Arc<Faults>,
    gate: Arc<dyn PublishGate>,
    /// 送信先のカタログの名前（台帳に記録する）。
    catalog: String,
    /// 書き込みの借用の期間（秒）。
    lease_seconds: i64,
    /// 処理中の操作ID（同じ操作IDの同時の要求を1つずつにする）。
    inflight: Arc<Mutex<HashMap<OperationId, Arc<tokio::sync::Mutex<()>>>>>,
}

/// 同じ操作IDの処理を1つずつにする印。落とすと、待っている要求が進む。
struct Flight {
    id: OperationId,
    map: Arc<Mutex<HashMap<OperationId, Arc<tokio::sync::Mutex<()>>>>>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.guard.take();
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        // ほかに待っている要求がなければ、印を片付ける（表に1つ、ここに1つ）。
        if map.get(&self.id).is_some_and(|m| Arc::strong_count(m) == 1) {
            map.remove(&self.id);
        }
    }
}

impl Coordinator {
    pub fn new(
        engine: Arc<Engine>,
        store: Arc<LedgerStore>,
        clock: Arc<dyn Clock>,
        faults: Arc<Faults>,
        gate: Arc<dyn PublishGate>,
    ) -> Coordinator {
        Coordinator {
            engine,
            store,
            clock,
            faults,
            gate,
            catalog: "default".into(),
            lease_seconds: 3600,
            inflight: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 子要求に記録する送信先のカタログの名前（台帳の、カタログごとの自動の決着の設定を引く名前）。
    pub fn with_catalog(mut self, catalog: impl Into<String>) -> Coordinator {
        self.catalog = catalog.into();
        self
    }

    /// 同じ操作IDの処理が終わるのを待ってから進む（仕様書 §3.6.1）。
    async fn single_flight(&self, id: OperationId) -> Flight {
        let lock = {
            let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(map.entry(id).or_default())
        };
        let guard = lock.lock_owned().await;
        Flight {
            id,
            map: Arc::clone(&self.inflight),
            guard: Some(guard),
        }
    }

    pub fn store(&self) -> &Arc<LedgerStore> {
        &self.store
    }

    fn now(&self) -> Timestamp {
        self.clock.now()
    }

    fn key_lifetime(&self) -> Option<i64> {
        if !self.engine.recovery.resend_with_key {
            return None;
        }
        self.engine
            .idempotency_key_lifetime()
            .and_then(parse_duration_seconds)
    }

    fn evidence(id: OperationId, child: u32) -> Evidence {
        Evidence {
            operation: id,
            child,
        }
    }

    /// 公開済みの版の組で、読み取りの束縛を作る（読み手はカタログの現在のschemaではなく、公開済みの組で
    /// 列を解決する。仕様書 §3.6.5）。
    pub async fn binding(&self, name: &str, namespace: &str, table: &str) -> Result<Binding> {
        let uuid = self
            .engine
            .current_version(namespace, table)
            .await?
            .table_uuid;
        let mut b = Binding::table(name, namespace, table);
        b.schema_id = self.store.read(|l| l.published(&uuid).map(|p| p.schema_id));
        Ok(b)
    }

    /// 既存のテーブルを台帳の管理下に置く（公開済みの版の組を登録する）。
    pub async fn adopt_table(
        &self,
        namespace: &str,
        table: &str,
        logical_types: &[(&str, &str)],
    ) -> Result<String> {
        let t = self.engine.load(namespace, table).await?;
        let schema = t.metadata().current_schema();
        let columns = schema
            .as_struct()
            .fields()
            .iter()
            .map(|f| PublishedColumn {
                field_id: f.id,
                name: f.name.clone(),
                logical_type: logical_types
                    .iter()
                    .find(|(n, _)| *n == f.name)
                    .map(|(_, t)| t.to_string())
                    .unwrap_or_default(),
            })
            .collect();
        let uuid = t.metadata().uuid().to_string();
        let version = PublishedVersion {
            schema_id: schema.schema_id(),
            columns,
        };
        let u = uuid.clone();
        self.store.update(move |l| {
            l.register_published(u, version);
            Ok(())
        })?;
        Ok(uuid)
    }

    // ---- DML ----

    /// DMLを台帳を通して実行する。同じ操作IDの再送は、最初の実行の結果を返すか、続きを完了させる。
    pub async fn execute(&self, req: &WriteRequest) -> Result<OperationResult> {
        let _flight = self.single_flight(req.id).await;
        let hash = request_hash(
            format!(
                "{}\u{0}{}\u{0}{}\u{0}{}",
                req.namespace,
                req.table,
                req.sql,
                serde_json::to_string(&req.scope).unwrap_or_default()
            )
            .as_bytes(),
        );
        // 決着済みの操作の再送は、カタログを読まずに記録した結果を返す（表が消えていても、カタログが
        // 止まっていても、最初の結果を返す）。
        if let Some(r) = self.replay_settled(req.id, &req.principal, hash, OperationKind::Data)? {
            return r;
        }
        let uuid = self
            .engine
            .current_version(&req.namespace, &req.table)
            .await?
            .table_uuid;
        let now = self.now();
        let begun = self.store.update(|l| {
            l.begin(
                OperationRequest {
                    statement: None,
                    id: req.id,
                    principal: req.principal.clone(),
                    request_hash: hash,
                    kind: OperationKind::Data,
                    target_table: Some(uuid.clone()),
                    expected_version: 0,
                },
                now,
            )
        })?;
        match begun {
            Begun::New { epoch } => {
                self.faults.hit(FaultPoint::AfterBegin)?;
                self.run_dml(req, epoch).await
            }
            Begun::Existing(op) => self.recover_dml(req, *op).await,
        }
    }

    async fn run_dml(&self, req: &WriteRequest, epoch: u32) -> Result<OperationResult> {
        let id = req.id;
        let child = self
            .store
            .read(|l| l.operation(id).map(|o| o.children.len() as u32))
            .unwrap_or(0);
        let evidence = Self::evidence(id, child);
        let prefixes = self
            .engine
            .write_prefixes(&req.namespace, &req.table, &evidence)
            .await?;
        let now = self.now();
        let expires = now.plus_seconds(self.lease_seconds);
        self.store
            .update(|l| l.register_lease(id, epoch, prefixes, expires, now))?;
        self.faults.hit(FaultPoint::AfterLease)?;

        let prepared = match self
            .engine
            .prepare_scoped(&req.sql, &req.scope, Some(evidence))
            .await
        {
            Ok(Prepared::Write(w)) => w,
            Ok(Prepared::Done(_)) => {
                return self.fail(id, epoch, EngineError::syntax("not a write statement"));
            }
            Err(e) => return self.fail(id, epoch, e),
        };
        // 準備は、公開済みの版の組と同じ物理スキーマで行ったものだけを送る。準備の間（または中断した操作を
        // 再開するまでの間）に列の変更が物理的に確定して未公開なら、新しい物理スキーマで書き直すと、公開中の
        // 古い版が要る値（削除した列の値など）を落とすので送らない（仕様書 §3.6.5）。準備の後に確定する列の
        // 変更は、コミットの要件（current-schema-id）でカタログが拒む。
        let quarantined = self.store.read(|l| {
            l.check_writable(&prepared.table_uuid).is_err()
                || l.published(&prepared.table_uuid)
                    .is_some_and(|p| p.schema_id != prepared.schema_id)
        });
        if quarantined {
            return self.fail(
                id,
                epoch,
                EngineError::new(
                    ErrorCode::CatalogVersionChanged,
                    "the table has a schema change that is not published; retry with a new operation ID later",
                ),
            );
        }
        let now = self.now();
        let Some(body) = prepared.body.clone() else {
            let rows = prepared.rows.map(|n| n.to_string());
            self.store
                .update(|l| l.finish_without_changes(id, epoch, rows, now))?;
            return self.result(id);
        };
        let key = self.key_lifetime().map(|_| evidence.idempotency_key());
        let spec = ChildSpec {
            target: ChildTarget::Table {
                table_uuid: prepared.table_uuid.clone(),
            },
            catalog: self.catalog.clone(),
            body: body.to_json(),
            idempotency_key: key,
        };
        let rows = prepared.rows.map(|n| n.to_string());
        let child = self
            .store
            .update(|l| l.add_child(id, epoch, spec, rows, None, now))?;
        self.faults.hit(FaultPoint::AfterChild)?;
        self.send_child(id, epoch, child, &req.namespace, &req.table)
            .await
    }

    /// 同じ操作IDの決着済みの記録があれば、実行主体・要求の内容・種類を確かめてから、その結果を返す。
    /// 内容が違えば `OPERATION_ID_CONFLICT`。記録がないか未決着なら `None`（通常の受付に進む）。
    fn replay_settled(
        &self,
        id: OperationId,
        principal: &str,
        hash: u128,
        kind: OperationKind,
    ) -> Result<Option<Result<OperationResult>>> {
        let Some(op) = self.store.read(|l| l.operation(id).cloned()) else {
            return Ok(None);
        };
        if op.principal != principal || op.request_hash != hash || op.kind != kind {
            return Err(EngineError::new(
                ErrorCode::OperationIdConflict,
                "The operation ID was already used for a different request.",
            ));
        }
        if !op.state.is_decided() {
            return Ok(None);
        }
        if op.lease.is_some() {
            let now = self.now();
            self.store.update(|l| l.release_lease(id, now))?;
        }
        Ok(Some(self.finish(id)))
    }

    /// 送る前の失敗を記録して、エラーを返す。
    fn fail(&self, id: OperationId, epoch: u32, e: EngineError) -> Result<OperationResult> {
        if is_injected_stop(&e) {
            return Err(e);
        }
        let now = self.now();
        let summary = error_summary(&e);
        self.store
            .update(|l| l.fail_before_send(id, epoch, Some(summary), now))?;
        let _ = self.store.update(|l| l.release_lease(id, now));
        Err(e)
    }

    /// 記録済みの子要求を送る（送信の境界を通る）。
    async fn send_child(
        &self,
        id: OperationId,
        epoch: u32,
        child: u32,
        namespace: &str,
        table: &str,
    ) -> Result<OperationResult> {
        let (body, key, table_uuid, schema_id) = self
            .store
            .read(|l| {
                let op = l.operation(id)?;
                let c = op.child(child)?;
                let uuid = match &c.target {
                    ChildTarget::Table { table_uuid } => table_uuid.clone(),
                    ChildTarget::NewTable { .. } => String::new(),
                };
                Some((
                    c.body.clone(),
                    c.idempotency_key.clone(),
                    uuid,
                    op.expected_version,
                ))
            })
            .ok_or_else(|| EngineError::internal("the child request disappeared"))?;
        let body = CommitBody::from_json(
            &body.ok_or_else(|| EngineError::internal("the request body was already removed"))?,
        )?;
        let now = self.now();
        let lifetime = self.key_lifetime();
        self.store
            .update(|l| l.claim_send(id, epoch, child, lifetime, now))?;
        self.faults.hit(FaultPoint::AfterClaim)?;

        let sent = self
            .engine
            .send_body(namespace, table, &body, key.as_deref())
            .await;
        self.faults.hit(FaultPoint::AfterSend)?;
        let now = self.now();
        let snapshot = snapshot_of(&body);
        let state = match sent {
            Ok(resp) => match commit_outcome(&resp) {
                CommitOutcome::Committed => {
                    let version = CommittedVersion {
                        table_uuid,
                        snapshot_id: snapshot,
                        schema_id: schema_of(&body).unwrap_or(schema_id as i32),
                    };
                    self.store.update(|l| {
                        l.record_committed(id, child, version, now)?;
                        l.settle(id, now)
                    })?
                }
                CommitOutcome::Rejected => {
                    let summary = error_summary(&EngineError::new(
                        ErrorCode::CommitConflict,
                        "the table changed before the statement was committed",
                    ));
                    self.store.update(|l| {
                        let rejected = l.record_rejected(id, epoch, child, now)?;
                        let s = l.settle(id, now)?;
                        if rejected {
                            set_result(l, id, summary);
                        }
                        Ok(s)
                    })?
                }
                CommitOutcome::Unknown => self.store.update(|l| {
                    l.mark_unknown(id, child, now)?;
                    l.settle(id, now)
                })?,
            },
            // 送信の失敗（接続の切断、タイムアウト）は、要求が届いたかどうか分からない。
            Err(_) => self.store.update(|l| {
                l.mark_unknown(id, child, now)?;
                l.settle(id, now)
            })?,
        };
        self.faults.hit(FaultPoint::AfterRecord)?;
        if state.is_decided() {
            self.store.update(|l| l.release_lease(id, now))?;
        }
        self.finish(id)
    }

    fn result(&self, id: OperationId) -> Result<OperationResult> {
        self.store
            .read(|l| l.operation(id).map(OperationResult::of))
            .ok_or_else(|| EngineError::internal("the operation disappeared"))
    }

    /// 操作の状態を、文の結果かエラーにする。
    fn finish(&self, id: OperationId) -> Result<OperationResult> {
        let op = self
            .store
            .read(|l| l.operation(id).cloned())
            .ok_or_else(|| EngineError::internal("the operation disappeared"))?;
        match op.state {
            OperationState::Committed => Ok(OperationResult::of(&op)),
            OperationState::Failed | OperationState::EndedUnpublished => Err(replay_error(&op)),
            OperationState::Unknown => Err(EngineError::new(
                ErrorCode::OperationOutcomeUnknown,
                "The outcome of the operation is unknown. Query it later with its operation ID.",
            )),
            OperationState::PhysicallyChangedUnpublished => Err(EngineError::new(
                ErrorCode::OperationOutcomeUnknown,
                "The change was applied to the table but could not be published.",
            )),
            OperationState::Running | OperationState::PublishPending => {
                Ok(OperationResult::of(&op))
            }
        }
    }

    /// 再送: 台帳と証跡から続きを決める。
    async fn recover_dml(&self, req: &WriteRequest, op: Operation) -> Result<OperationResult> {
        let id = op.id;
        if op.state.is_decided() {
            // 決着を記録した直後に止まった場合: 借用の解放を続ける。
            if op.lease.is_some() {
                let now = self.now();
                self.store.update(|l| l.release_lease(id, now))?;
            }
            return self.finish(id);
        }
        // 送信した可能性のある子要求は、証跡で決着させる。見えなければ結果不明のまま。
        self.reconcile_children(id, &req.namespace, &req.table)
            .await?;
        let op = self
            .store
            .read(|l| l.operation(id).cloned())
            .ok_or_else(|| EngineError::internal("the operation disappeared"))?;
        if op.state != OperationState::Running {
            return self.finish(id);
        }
        // 送信した可能性のある子要求が残っていれば、世代を進めずに結果不明にする（元の担当がまだ応答を待って
        // いるかもしれない。その担当の確定や拒否の応答で決着できるように、世代を変えない）。
        if op.has_unsettled_children() {
            let now = self.now();
            self.store.update(|l| l.settle(id, now))?;
            return self.finish(id);
        }
        // 実行中: 担当を引き継ぐ（古い担当は、引き継いだ後に何も送れない）。
        let now = self.now();
        let epoch = self.store.update(|l| l.take_over(id, now))?;
        if let Some(c) = op.children.iter().find(|c| c.state == ChildState::Unsent) {
            // 送る前に止まった: 記録した不変の要求本文をそのまま送る（文の開始時の版のまま）。
            return self
                .send_child(id, epoch, c.id, &req.namespace, &req.table)
                .await;
        }
        if op.children.is_empty() {
            // 子要求を記録する前に止まった: 何も送っていないので、最初から実行し直す。
            return self.run_dml(req, epoch).await;
        }
        let now = self.now();
        self.store.update(|l| l.settle(id, now))?;
        self.finish(id)
    }

    /// 送信した可能性のある子要求を、証跡で確かめる（仕様書 §3.6.4の1）。証跡がなければ結果不明にする。
    async fn reconcile_children(
        &self,
        id: OperationId,
        namespace: &str,
        table: &str,
    ) -> Result<()> {
        let pending: Vec<_> = self.store.read(|l| {
            l.operation(id)
                .map(|o| {
                    o.children
                        .iter()
                        .filter(|c| matches!(c.state, ChildState::MaybeSent | ChildState::Unknown))
                        .map(|c| (c.clone(), o.kind))
                        .collect()
                })
                .unwrap_or_default()
        });
        for (record, kind) in pending {
            let child = record.id;
            let target = record.target;
            if record.catalog != self.catalog {
                self.store
                    .update(|l| l.mark_unknown(id, child, self.now()))?;
                continue;
            }
            let evidence = Self::evidence(id, child);
            // 子要求の対象で探し方を分ける: 作るテーブルは物理名と作成の印、既存のテーブルはスナップショットか
            // プロパティの証跡。
            let found = match &target {
                ChildTarget::NewTable {
                    namespace: ns,
                    physical_name,
                    ..
                } => {
                    self.engine
                        .find_created(ns, physical_name, evidence)
                        .await?
                }
                ChildTarget::Table { table_uuid } => self
                    .engine
                    .find_evidence(namespace, table, &evidence)
                    .await?
                    .filter(|v| &v.table_uuid == table_uuid),
            };
            let now = self.now();
            match found {
                Some(v) => {
                    let version = CommittedVersion {
                        table_uuid: v.table_uuid,
                        snapshot_id: v.snapshot_id,
                        schema_id: v.schema_id,
                    };
                    self.store.update(|l| {
                        let op = l
                            .operation(id)
                            .ok_or_else(|| shirokuma_core::Error::internal("no operation"))?;
                        if op.state == OperationState::Unknown {
                            l.resolve_with_evidence(id, child, version, now).map(|_| ())
                        } else {
                            l.record_committed(id, child, version, now)
                        }
                    })?;
                }
                None => {
                    // 証跡が見えない: カタログの設定が許し、期限内なら、同じキーで送り直す（既存のテーブルへの
                    // コミットだけ。テーブルの作成は物理名と印で照合する）。
                    let key = self
                        .store
                        .read(|l| l.resend_key_with_profile(id, child, now, &self.engine.recovery));
                    if let (Some(key), ChildTarget::Table { .. }) = (&key, &target) {
                        self.resend(id, child, namespace, table, key).await?;
                    }
                    let pending = self.store.read(|l| {
                        l.operation(id)
                            .and_then(|o| o.child(child))
                            .is_some_and(|c| {
                                matches!(c.state, ChildState::MaybeSent | ChildState::Unknown)
                            })
                    });
                    if !pending {
                        continue;
                    }
                    let proof = match (&target, kind, record.body) {
                        (ChildTarget::Table { table_uuid }, OperationKind::Data, Some(body)) => {
                            self.engine
                                .reconcile_data(
                                    namespace,
                                    table,
                                    table_uuid,
                                    &CommitBody::from_json(&body)?,
                                    &evidence,
                                    key.is_none(),
                                )
                                .await?
                        }
                        _ => crate::recovery::Proof::Unknown,
                    };
                    let now = self.now();
                    self.store.update(|l| {
                        let Some(current) = l.operation(id).and_then(|o| o.child(child)) else {
                            return Err(shirokuma_core::Error::internal("missing child"));
                        };
                        if !matches!(current.state, ChildState::MaybeSent | ChildState::Unknown) {
                            return Ok(());
                        }
                        match proof {
                            crate::recovery::Proof::Invalidated { .. } => {
                                l.record_proven_failure(id, child, now).map(|_| ())
                            }
                            crate::recovery::Proof::Committed { version } => l.record_committed(
                                id,
                                child,
                                CommittedVersion {
                                    table_uuid: version.table_uuid,
                                    schema_id: version.schema_id,
                                    snapshot_id: version.snapshot_id,
                                },
                                now,
                            ),
                            crate::recovery::Proof::Unknown => l.mark_unknown(id, child, now),
                        }
                    })?;
                }
            }
        }
        // 証跡で決まった操作は、状態を決め直す（実行中で、未送信の子要求が残っていなければ）。
        let settle = self.store.read(|l| {
            l.operation(id).is_some_and(|o| {
                matches!(o.state, OperationState::Running | OperationState::Unknown)
                    && !o.children.is_empty()
                    && o.children.iter().all(|c| c.state != ChildState::Unsent)
            })
        });
        if settle {
            let now = self.now();
            let state = self.store.update(|l| l.settle(id, now))?;
            if state.is_decided() {
                self.store.update(|l| l.release_lease(id, now))?;
            }
        } else if self.store.read(|l| {
            l.operation(id)
                .is_some_and(|o| o.state.is_decided() && o.lease.is_some())
        }) {
            self.store.update(|l| l.release_lease(id, self.now()))?;
        }
        Ok(())
    }

    /// 子要求の不変の要求本文を、同じ冪等キーで送り直す（仕様書 §3.6.4の2・3）。成功の応答でも、確定にするのは
    /// 証跡が見えた場合だけ（再送の応答の本文は、元のコミットより新しい状態を含み得るので、版は証跡から決める）。
    /// 不成立にするのは、カタログの設定に書いた立証できる応答だけ。それ以外は結果不明のまま。
    async fn resend(
        &self,
        id: OperationId,
        child: u32,
        namespace: &str,
        table: &str,
        key: &str,
    ) -> Result<()> {
        let body = self
            .store
            .read(|l| {
                let c = l.operation(id)?.child(child)?;
                c.body.clone()
            })
            .ok_or_else(|| EngineError::internal("the request body was already removed"))?;
        let recovery = &self.engine.recovery;
        let body = CommitBody::from_json(&body)?;
        // 送り直すことを先に永続化する（その後は、元の要求への直接の拒否を不成立の証拠にしない）。元の担当が
        // 先に決着させていたら、送り直さない。
        let now = self.now();
        if self
            .store
            .update(|l| l.begin_resend(id, child, now))
            .is_err()
        {
            return Ok(());
        }
        self.faults.hit(FaultPoint::BeforeResend)?;
        let sent = self
            .engine
            .send_body(namespace, table, &body, Some(key))
            .await;
        self.faults.hit(FaultPoint::AfterResend)?;
        let (status, error_type) = match &sent {
            Ok(resp) => (
                Some(resp.status),
                resp.body
                    .get("error")
                    .and_then(|e| e.get("type"))
                    .and_then(|t| t.as_str())
                    .map(String::from),
            ),
            Err(_) => (None, None),
        };
        let verdict = classify_resend(
            recovery,
            Endpoint::CommitTable,
            status,
            error_type.as_deref(),
        );
        let now = self.now();
        match verdict {
            ResendVerdict::Succeeded => {
                let evidence = Self::evidence(id, child);
                match self
                    .engine
                    .find_evidence(namespace, table, &evidence)
                    .await?
                {
                    Some(v) => {
                        let version = CommittedVersion {
                            table_uuid: v.table_uuid,
                            snapshot_id: v.snapshot_id,
                            schema_id: v.schema_id,
                        };
                        self.store.update(|l| {
                            let unknown = l
                                .operation(id)
                                .is_some_and(|o| o.state == OperationState::Unknown);
                            if unknown {
                                l.resolve_with_evidence(id, child, version, now).map(|_| ())
                            } else {
                                l.record_committed(id, child, version, now)
                            }
                        })?;
                    }
                    // 成功の応答なのに証跡が見えない: 確かめられないので結果不明のまま。
                    None => self.store.update(|l| l.mark_unknown(id, child, now))?,
                }
            }
            ResendVerdict::Failed => {
                self.store
                    .update(|l| l.record_proven_failure(id, child, now).map(|_| ()))?;
            }
            ResendVerdict::Unknown => self.store.update(|l| l.mark_unknown(id, child, now))?,
        }
        Ok(())
    }

    /// 結果不明・送信した可能性ありの子要求が書いたファイルのバイト数（回収を止めている量。仕様書 §3.6.6）。
    /// 要求本文のスナップショットの `added-files-size` から数える（メタデータだけのコミットは0）。
    pub fn quarantined_bytes(&self) -> u64 {
        self.store.read(|l| {
            l.operations()
                .filter(|o| !o.state.is_decided())
                .flat_map(|o| o.children.iter())
                .filter(|c| matches!(c.state, ChildState::MaybeSent | ChildState::Unknown))
                .filter_map(|c| c.body.as_deref())
                .filter_map(|b| serde_json::from_str::<serde_json::Value>(b).ok())
                .map(|b| added_files_size(&b))
                .sum()
        })
    }

    /// 管理者の再照合（仕様書 §3.6.6）: 証跡・要件の失効を調べ、立証できた結果を反映する。
    pub async fn reconcile(
        &self,
        id: OperationId,
        namespace: &str,
        table: &str,
    ) -> Result<OperationResult> {
        let _flight = self.single_flight(id).await;
        self.reconcile_children(id, namespace, table).await?;
        self.result(id)
    }

    // ---- 列の変更 ----

    /// 列の変更（メタデータだけのコミット）を台帳を通して実行し、公開する（仕様書 §3.6.5）。
    pub async fn change_schema(&self, req: &SchemaChangeRequest) -> Result<OperationResult> {
        let _flight = self.single_flight(req.id).await;
        // 対象のテーブルも要求の内容に含める（同じ操作IDを別のテーブルに使い回させない）。
        let hash = request_hash(
            format!("{}\u{0}{}\u{0}{:?}", req.namespace, req.table, req.change).as_bytes(),
        );
        if let Some(r) =
            self.replay_settled(req.id, &req.principal, hash, OperationKind::SchemaChange)?
        {
            return r;
        }
        let current = self
            .engine
            .current_version(&req.namespace, &req.table)
            .await?;
        let uuid = current.table_uuid.clone();
        let published = self
            .store
            .read(|l| l.published(&uuid).cloned())
            .ok_or_else(|| EngineError::internal("the table is not registered in the ledger"))?;
        let now = self.now();
        let begun = self.store.update(|l| {
            l.begin(
                OperationRequest {
                    statement: None,
                    id: req.id,
                    principal: req.principal.clone(),
                    request_hash: hash,
                    kind: OperationKind::SchemaChange,
                    target_table: Some(uuid.clone()),
                    expected_version: i64::from(published.schema_id),
                },
                now,
            )
        })?;
        let epoch = match begun {
            Begun::New { epoch } => epoch,
            Begun::Existing(op) => return self.recover_schema(req, *op).await,
        };
        self.faults.hit(FaultPoint::AfterBegin)?;
        let evidence = Self::evidence(req.id, 0);
        let prepared = match &req.change {
            SchemaChange::AddColumn(c) => {
                self.engine
                    .prepare_add_column(
                        &req.namespace,
                        &req.table,
                        c,
                        published.schema_id,
                        evidence,
                    )
                    .await
            }
            SchemaChange::DropColumn(c) => {
                self.engine
                    .prepare_drop_column(
                        &req.namespace,
                        &req.table,
                        c,
                        published.schema_id,
                        evidence,
                    )
                    .await
            }
        };
        let prepared = match prepared {
            Ok(p) => p,
            Err(e) => return self.fail(req.id, epoch, e),
        };
        let mut columns = published.columns.clone();
        if let (Some((field_id, name)), SchemaChange::AddColumn(c)) = (&prepared.added, &req.change)
        {
            columns.push(PublishedColumn {
                field_id: *field_id,
                name: name.clone(),
                logical_type: c.logical_type.clone(),
            });
        }
        if let Some(dropped) = prepared.dropped {
            columns.retain(|c| c.field_id != dropped);
        }
        let publish = PublishedVersion {
            schema_id: prepared.version.schema_id,
            columns,
        };
        let spec = ChildSpec {
            target: ChildTarget::Table {
                table_uuid: uuid.clone(),
            },
            catalog: self.catalog.clone(),
            body: prepared.body.to_json(),
            idempotency_key: self.key_lifetime().map(|_| evidence.idempotency_key()),
        };
        let now = self.now();
        let child = self
            .store
            .update(|l| l.add_child(req.id, epoch, spec, None, Some(publish), now))?;
        self.faults.hit(FaultPoint::AfterChild)?;
        // 送信の結果は、公開待ちかどうかで決める（注入した停止だけはそのまま返す）。
        if let Err(e) = self
            .send_child(req.id, epoch, child, &req.namespace, &req.table)
            .await
            && is_injected_stop(&e)
        {
            return Err(e);
        }
        self.publish_if_pending(req.id)
    }

    /// 公開待ちなら、再認可してから公開する。再認可に失敗したら「物理変更済み・未公開」（列の変更）か
    /// 「未公開で終了」（作成）にする。
    fn publish_if_pending(&self, id: OperationId) -> Result<OperationResult> {
        let op = self
            .store
            .read(|l| l.operation(id).cloned())
            .ok_or_else(|| EngineError::internal("the operation disappeared"))?;
        if op.state != OperationState::PublishPending {
            return self.finish(id);
        }
        self.faults.hit(FaultPoint::BeforePublish)?;
        let now = self.now();
        if self.gate.may_publish(&op) {
            self.store.update(|l| l.publish(id, now))?;
            self.faults.hit(FaultPoint::AfterPublish)?;
        } else {
            self.store.update(|l| l.abandon_publish(id, now))?;
        }
        self.finish(id)
    }

    /// 物理変更済み・未公開の操作を、権限と期待する版を確かめ直して公開する（管理者による決着。§3.6.5）。
    pub fn publish_unpublished(&self, id: OperationId) -> Result<OperationResult> {
        let op = self
            .store
            .read(|l| l.operation(id).cloned())
            .ok_or_else(|| EngineError::internal("the operation disappeared"))?;
        if op.state != OperationState::PhysicallyChangedUnpublished {
            return self.finish(id);
        }
        if !self.gate.may_publish(&op) {
            return Err(EngineError::new(
                ErrorCode::InsufficientPrivileges,
                "Insufficient privileges to publish the change.",
            ));
        }
        let now = self.now();
        self.store.update(|l| l.publish(id, now))?;
        self.finish(id)
    }

    async fn recover_schema(
        &self,
        req: &SchemaChangeRequest,
        op: Operation,
    ) -> Result<OperationResult> {
        let id = op.id;
        if op.state.is_decided() || op.state == OperationState::PhysicallyChangedUnpublished {
            return self.finish(id);
        }
        self.reconcile_children(id, &req.namespace, &req.table)
            .await?;
        let op = self
            .store
            .read(|l| l.operation(id).cloned())
            .ok_or_else(|| EngineError::internal("the operation disappeared"))?;
        if op.state == OperationState::Running {
            let now = self.now();
            let epoch = self.store.update(|l| l.take_over(id, now))?;
            if let Some(c) = op.children.iter().find(|c| c.state == ChildState::Unsent) {
                if let Err(e) = self
                    .send_child(id, epoch, c.id, &req.namespace, &req.table)
                    .await
                    && is_injected_stop(&e)
                {
                    return Err(e);
                }
            } else if op.children.is_empty() {
                let now = self.now();
                self.store
                    .update(|l| l.fail_before_send(id, epoch, None, now))?;
                return Err(EngineError::new(
                    ErrorCode::CommitConflict,
                    "the operation stopped before its change was recorded; retry with a new operation ID",
                ));
            } else {
                let now = self.now();
                self.store.update(|l| l.settle(id, now))?;
            }
        }
        self.publish_if_pending(id)
    }

    // ---- テーブルの作成 ----

    /// テーブルを作り、公開する。作成の要求のテーブルのプロパティに証跡を含め、応答を失っても物理名と証跡で
    /// 見つけられるようにする（仕様書 §3.6.3）。
    pub async fn create_table(&self, req: &CreateTableRequest) -> Result<OperationResult> {
        let _flight = self.single_flight(req.id).await;
        let hash = request_hash(
            format!(
                "{}\u{0}{}\u{0}{}",
                req.namespace,
                req.physical_name,
                serde_json::to_string(&req.columns).unwrap_or_default()
            )
            .as_bytes(),
        );
        let now = self.now();
        let begun = self.store.update(|l| {
            l.begin(
                OperationRequest {
                    statement: None,
                    id: req.id,
                    principal: req.principal.clone(),
                    request_hash: hash,
                    kind: OperationKind::CreateTable,
                    target_table: None,
                    expected_version: 0,
                },
                now,
            )
        })?;
        let epoch = match begun {
            Begun::New { epoch } => epoch,
            Begun::Existing(op) => return self.recover_create(req, *op).await,
        };
        self.faults.hit(FaultPoint::AfterBegin)?;
        // 型は送信の境界の前に確かめる（送る前の失敗を、結果不明にしない）。
        for c in &req.columns {
            if let Err(e) = crate::types::iceberg_type(&c.logical_type) {
                return self.fail(req.id, epoch, e);
            }
        }
        let publish = PublishedVersion {
            schema_id: 0,
            columns: req
                .columns
                .iter()
                .enumerate()
                .map(|(i, c)| PublishedColumn {
                    field_id: i as i32 + 1,
                    name: c.name.clone(),
                    logical_type: c.logical_type.clone(),
                })
                .collect(),
        };
        let spec = ChildSpec {
            target: ChildTarget::NewTable {
                object: req.object,
                namespace: req.namespace.clone(),
                physical_name: req.physical_name.clone(),
            },
            catalog: self.catalog.clone(),
            body: serde_json::to_string(&req.columns)?,
            idempotency_key: None,
        };
        let now = self.now();
        let child = self
            .store
            .update(|l| l.add_child(req.id, epoch, spec, None, Some(publish), now))?;
        self.faults.hit(FaultPoint::AfterChild)?;
        self.send_create(req, epoch, child).await
    }

    async fn send_create(
        &self,
        req: &CreateTableRequest,
        epoch: u32,
        child: u32,
    ) -> Result<OperationResult> {
        let id = req.id;
        let now = self.now();
        self.store
            .update(|l| l.claim_send(id, epoch, child, None, now))?;
        self.faults.hit(FaultPoint::AfterClaim)?;
        let evidence = Self::evidence(id, child);
        let created = self
            .engine
            .create_table(&req.namespace, &req.physical_name, &req.columns, evidence)
            .await;
        self.faults.hit(FaultPoint::AfterSend)?;
        let now = self.now();
        match created {
            Ok(v) => {
                let version = CommittedVersion {
                    table_uuid: v.table_uuid,
                    snapshot_id: v.snapshot_id,
                    schema_id: v.schema_id,
                };
                self.store.update(|l| {
                    l.record_committed(id, child, version, now)?;
                    l.settle(id, now)
                })?;
            }
            Err(e) if e.code == ErrorCode::ObjectAlreadyExists => {
                // 同じ物理名のテーブルがある: 自分の証跡があれば確定、なければ（別の要求のもの）拒否。
                match self
                    .engine
                    .find_created(&req.namespace, &req.physical_name, evidence)
                    .await?
                {
                    Some(v) => {
                        let version = CommittedVersion {
                            table_uuid: v.table_uuid,
                            snapshot_id: v.snapshot_id,
                            schema_id: v.schema_id,
                        };
                        self.store.update(|l| {
                            l.record_committed(id, child, version, now)?;
                            l.settle(id, now)
                        })?;
                    }
                    None => {
                        self.store.update(|l| {
                            l.record_rejected(id, epoch, child, now)?;
                            l.settle(id, now)
                        })?;
                    }
                }
            }
            Err(_) => {
                self.store.update(|l| {
                    l.mark_unknown(id, child, now)?;
                    l.settle(id, now)
                })?;
            }
        }
        self.faults.hit(FaultPoint::AfterRecord)?;
        self.publish_if_pending(id)
    }

    async fn recover_create(
        &self,
        req: &CreateTableRequest,
        op: Operation,
    ) -> Result<OperationResult> {
        let id = op.id;
        if op.state.is_decided() {
            return self.finish(id);
        }
        // 送信した可能性のある子要求は、物理名と証跡でテーブルを探す。
        for c in op
            .children
            .iter()
            .filter(|c| matches!(c.state, ChildState::MaybeSent | ChildState::Unknown))
        {
            let evidence = Self::evidence(id, c.id);
            let now = self.now();
            match self
                .engine
                .find_created(&req.namespace, &req.physical_name, evidence)
                .await?
            {
                Some(v) => {
                    let version = CommittedVersion {
                        table_uuid: v.table_uuid,
                        snapshot_id: v.snapshot_id,
                        schema_id: v.schema_id,
                    };
                    self.store.update(|l| {
                        if l.operation(id)
                            .is_some_and(|o| o.state == OperationState::Unknown)
                        {
                            l.resolve_with_evidence(id, c.id, version, now).map(|_| ())
                        } else {
                            l.record_committed(id, c.id, version, now)
                        }
                    })?;
                }
                None => self.store.update(|l| l.mark_unknown(id, c.id, now))?,
            }
        }
        let op = self
            .store
            .read(|l| l.operation(id).cloned())
            .ok_or_else(|| EngineError::internal("the operation disappeared"))?;
        if op.state == OperationState::Running {
            let now = self.now();
            let epoch = self.store.update(|l| l.take_over(id, now))?;
            if let Some(c) = op.children.iter().find(|c| c.state == ChildState::Unsent) {
                return self.send_create(req, epoch, c.id).await;
            }
            if op.children.is_empty() {
                let now = self.now();
                self.store
                    .update(|l| l.fail_before_send(id, epoch, None, now))?;
                return self.finish(id);
            }
            let now = self.now();
            self.store.update(|l| l.settle(id, now))?;
        }
        self.publish_if_pending(id)
    }

    // ---- 証跡の掃除 ----

    /// 確定した操作の証跡（テーブルのプロパティ）を消す（再開できる内部の保守。仕様書 §3.6.3）。
    pub async fn cleanup_evidence(&self, namespace: &str, table: &str) -> Result<usize> {
        let remaining = self.faults.cleanup_failures.load(Ordering::SeqCst);
        if remaining > 0 {
            self.faults
                .cleanup_failures
                .store(remaining - 1, Ordering::SeqCst);
            return Err(EngineError::internal("injected cleanup failure"));
        }
        let store = Arc::clone(&self.store);
        let removed = self
            .engine
            .cleanup_evidence(namespace, table, &move |e: &Evidence| {
                store.read(|l| l.evidence_removable(e.operation))
            })
            .await?;
        // 掃除の完了は、今回消したキーだけでなく、テーブルに証跡が残っていない決着済みの操作すべてについて記録する
        // （前回の削除の応答を失った場合や、台帳を更新する前に止まった場合も、ここで完了にする）。
        let (uuid, present) = self.engine.evidence_keys(namespace, table).await?;
        let present: std::collections::BTreeSet<OperationId> =
            present.iter().map(|e| e.operation).collect();
        // 複数のテーブルを作る操作（CLONE）は、確定させたテーブルごとに記録し、すべてで消し終えたら完了にする。
        let done: Vec<OperationId> = self.store.read(|l| {
            l.operations()
                .filter(|o| {
                    o.needs_evidence_cleanup()
                        && (o.target_table.as_deref() == Some(uuid.as_str())
                            || o.children.iter().any(|c| {
                                c.committed.as_ref().is_some_and(|v| v.table_uuid == uuid)
                            }))
                        && !present.contains(&o.id)
                })
                .map(|o| o.id)
                .collect()
        });
        self.store.update(|l| {
            for id in &done {
                l.mark_table_evidence_cleaned(*id, &uuid);
            }
            Ok(())
        })?;
        Ok(removed.len())
    }
}

/// コミットの本文のスナップショットの `added-files-size` の合計。
fn added_files_size(body: &serde_json::Value) -> u64 {
    body.get("updates")
        .and_then(|u| u.as_array())
        .into_iter()
        .flatten()
        .filter_map(|u| u.get("snapshot")?.get("summary")?.get("added-files-size"))
        .filter_map(|v| {
            v.as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .or_else(|| v.as_u64())
        })
        .sum()
}

fn set_result(l: &mut Ledger, id: OperationId, summary: String) {
    let _ = l.set_result(id, summary);
}

/// 本文が確定させるスナップショット。新しいスナップショット（`add-snapshot`）があればそれ、なければ
/// （列の変更）要件の `assert-ref-snapshot-id` が固定した既存のスナップショット。
fn snapshot_of(body: &CommitBody) -> Option<i64> {
    let added = body.updates.as_array().and_then(|updates| {
        updates.iter().find_map(|u| {
            (u.get("action")?.as_str()? == "add-snapshot")
                .then(|| u.get("snapshot")?.get("snapshot-id")?.as_i64())
                .flatten()
        })
    });
    added.or_else(|| {
        body.requirements.as_array()?.iter().find_map(|r| {
            (r.get("type")?.as_str()? == "assert-ref-snapshot-id")
                .then(|| r.get("snapshot-id")?.as_i64())
                .flatten()
        })
    })
}

/// 本文が確定させるschema ID（`add-schema` の新しいschema、なければ `add-snapshot` のスナップショットのschema）。
fn schema_of(body: &CommitBody) -> Option<i32> {
    let updates = body.updates.as_array()?;
    let pick = |action: &str, path: [&str; 2]| {
        updates.iter().find_map(|u| {
            (u.get("action")?.as_str()? == action)
                .then(|| u.get(path[0])?.get(path[1])?.as_i64().map(|v| v as i32))
                .flatten()
        })
    };
    pick("add-schema", ["schema", "schema-id"])
        .or_else(|| pick("add-snapshot", ["snapshot", "schema-id"]))
}
