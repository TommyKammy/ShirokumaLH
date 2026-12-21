//! CLONEを台帳を通して行う（段階0の計画06a。仕様書 §3.3、§3.6、§7.2）。
//!
//! データベース・スキーマのCLONEは、複製するテーブルごとに子要求を持つ1つの操作になる。すべての子要求が
//! 確定したら、公開の時点で再認可し、1回で公開する。1つでも確定しなかったら公開しない。
//!
//! - 子要求は、送る前にすべて「未送信」で台帳に記録する。registerTableの方式では、登録するメタデータファイルを
//!   先に書き、その場所と新しいテーブルUUIDを子要求の本文に入れて記録してから送る（仕様書 §3.6.3）。
//! - 子要求は順に送る。確定しなかった子要求（不成立・結果不明）が出たら、残りの未送信の子要求は取り消す。
//! - 混在した結果は台帳の決着の規則に従う: 結果不明が残れば「結果不明」（何も回収しない）、そうでなければ
//!   「未公開で終了」（作ったテーブルを回収の手順に渡す）。
//! - 応答を失った子要求は、物理名・証跡・（registerTableなら）テーブルUUIDで照合する。ファイルの追加とコピーは、
//!   作成の後にコミットが続くので、証跡を持つスナップショットまであるときだけ確定にする。

use serde::{Deserialize, Serialize};
use shirokuma_core::id::{ObjectId, OperationId};
use shirokuma_core::operation::{
    Begun, ChildSpec, ChildState, ChildTarget, CommittedVersion, OperationKind, OperationRequest,
    OperationState, request_hash,
};

use super::{Coordinator, FaultPoint, OperationResult, is_injected_stop};
use crate::clone::{CloneMethod, CloneRequest};
use crate::error::{EngineError, ErrorCode, Result};

/// 複製する1つのテーブル。
#[derive(Clone, Debug)]
pub struct CloneTableItem {
    pub source_table: String,
    /// 複製先のオブジェクトID（制御プレーンが決める）。
    pub object: ObjectId,
    /// 複製先の物理名。
    pub physical_name: String,
}

/// テーブルの組のCLONE（データベース・スキーマのCLONE、またはテーブル単体のCLONE）。
#[derive(Clone, Debug)]
pub struct CloneTablesRequest {
    pub id: OperationId,
    pub principal: String,
    pub method: CloneMethod,
    pub source_namespace: String,
    pub target_namespace: String,
    /// 複製する時点（テーブル単体のCLONEだけ。仕様書 §7.2）。
    pub snapshot_id: Option<i64>,
    pub tables: Vec<CloneTableItem>,
}

/// 子要求の本文（台帳に記録する不変の要求）。
#[derive(Clone, Debug, Serialize, Deserialize)]
struct CloneBody {
    method: String,
    source_namespace: String,
    source_table: String,
    snapshot_id: Option<i64>,
    /// registerTableの方式で、登録する前に書いたメタデータファイル。
    metadata_location: Option<String>,
    /// registerTableの方式で、そのメタデータファイルに入れた新しいテーブルUUID。
    table_uuid: Option<String>,
}

fn method_name(m: CloneMethod) -> &'static str {
    match m {
        CloneMethod::Register => "register",
        CloneMethod::AddFiles => "add-files",
        CloneMethod::Copy => "copy",
    }
}

impl Coordinator {
    /// テーブルの組をCLONEし、すべて確定したら1回で公開する。同じ操作IDの再送は、最初の実行の続きを行う。
    pub async fn clone_tables(&self, req: &CloneTablesRequest) -> Result<OperationResult> {
        let _flight = self.single_flight(req.id).await;
        let _source_lease = self.engine.gc_fence.read().await;
        let hash = request_hash(
            format!(
                "clone\u{0}{}\u{0}{}\u{0}{}\u{0}{:?}\u{0}{}",
                method_name(req.method),
                req.source_namespace,
                req.target_namespace,
                req.snapshot_id,
                req.tables
                    .iter()
                    .map(|t| format!("{}>{}", t.source_table, t.physical_name))
                    .collect::<Vec<_>>()
                    .join(",")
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
            Begun::Existing(op) => return self.recover_clone(req, op.id).await,
        };
        self.faults.hit(FaultPoint::AfterBegin)?;
        self.engine.ensure_namespace(&req.target_namespace).await?;

        for (i, item) in req.tables.iter().enumerate() {
            // 子要求のIDは、記録した順に0から振られる。
            let child = i as u32;
            let source = self
                .engine
                .load(&req.source_namespace, &item.source_table)
                .await;
            let source = match source {
                Ok(t) => t,
                Err(e) => return self.fail_clone(req, epoch, e),
            };
            // 指定した時点がなければ、送る前に終端のエラーにする（送った後の失敗を結果不明にしない）。
            if let Some(snapshot) = req.snapshot_id
                && source.metadata().snapshot_by_id(snapshot).is_none()
            {
                return self.fail_clone(
                    req,
                    epoch,
                    EngineError::new(
                        ErrorCode::TimeTravelDataNotAvailable,
                        format!("snapshot {snapshot} is not available in the source table"),
                    ),
                );
            }
            let version = req.snapshot_id.or(source.metadata().current_snapshot_id());
            let destination = uuid::Uuid::now_v7().to_string();
            let prefix = format!(
                "{}/{destination}/",
                crate::clone::parent_dir(source.metadata().location())
            );
            let prefixes = if req.method == CloneMethod::Register {
                vec![prefix]
            } else {
                vec![]
            };
            let now = self.now();
            self.store.update(|l| {
                l.register_lease(
                    req.id,
                    epoch,
                    prefixes,
                    now.plus_seconds(self.lease_seconds),
                    now,
                )?;
                l.pin_clone_source(
                    req.id,
                    epoch,
                    (source.metadata().uuid().to_string(), version),
                )
            })?;
            let mut body = CloneBody {
                method: method_name(req.method).into(),
                source_namespace: req.source_namespace.clone(),
                source_table: item.source_table.clone(),
                snapshot_id: version,
                metadata_location: None,
                table_uuid: None,
            };
            if req.method == CloneMethod::Register {
                // 登録するメタデータファイルを先に書き、その場所とUUIDを台帳に記録してから送る。
                let (location, uuid) = self
                    .engine
                    .write_register_at(&self.clone_request(req, item, child), &source, destination)
                    .await?;
                body.metadata_location = Some(location);
                body.table_uuid = Some(uuid);
            }
            let spec = ChildSpec {
                target: ChildTarget::NewTable {
                    object: item.object,
                    namespace: req.target_namespace.clone(),
                    physical_name: item.physical_name.clone(),
                },
                catalog: self.catalog.clone(),
                body: serde_json::to_string(&body)?,
                idempotency_key: None,
            };
            let now = self.now();
            let recorded = self
                .store
                .update(|l| l.add_child(req.id, epoch, spec, None, None, now))?;
            debug_assert_eq!(recorded, child);
            self.faults.hit(FaultPoint::AfterChild)?;
        }
        self.send_clones(req, epoch).await
    }

    fn clone_request(
        &self,
        req: &CloneTablesRequest,
        item: &CloneTableItem,
        child: u32,
    ) -> CloneRequest {
        CloneRequest {
            source_namespace: req.source_namespace.clone(),
            source_table: item.source_table.clone(),
            snapshot_id: req.snapshot_id,
            target_namespace: req.target_namespace.clone(),
            target_table: item.physical_name.clone(),
            method: req.method,
            evidence: Self::evidence(req.id, child),
        }
    }

    /// 送る前の失敗: 記録済みの子要求をすべて取り消し、不成立にする。
    fn fail_clone(
        &self,
        req: &CloneTablesRequest,
        epoch: u32,
        e: EngineError,
    ) -> Result<OperationResult> {
        let now = self.now();
        let unsent: Vec<u32> = self.store.read(|l| {
            l.operation(req.id)
                .map(|o| {
                    o.children
                        .iter()
                        .filter(|c| c.state == ChildState::Unsent)
                        .map(|c| c.id)
                        .collect()
                })
                .unwrap_or_default()
        });
        self.store.update(|l| {
            for c in &unsent {
                l.cancel_child(req.id, epoch, *c, now)?;
            }
            Ok(())
        })?;
        self.fail(req.id, epoch, e)
    }

    /// 未送信の子要求を順に送る。確定しなかった子要求が出たら、残りを取り消して決着させる。
    async fn send_clones(&self, req: &CloneTablesRequest, epoch: u32) -> Result<OperationResult> {
        let id = req.id;
        loop {
            let op = self
                .store
                .read(|l| l.operation(id).cloned())
                .ok_or_else(|| EngineError::internal("the operation disappeared"))?;
            let stopped = op
                .children
                .iter()
                .any(|c| matches!(c.state, ChildState::Failed | ChildState::Unknown));
            let Some(next) = op.children.iter().find(|c| c.state == ChildState::Unsent) else {
                break;
            };
            let now = self.now();
            if stopped {
                let c = next.id;
                self.store.update(|l| l.cancel_child(id, epoch, c, now))?;
                continue;
            }
            let child = next.id;
            let body: CloneBody =
                serde_json::from_str(next.body.as_deref().ok_or_else(|| {
                    EngineError::internal("the request body was already removed")
                })?)?;
            let item = req
                .tables
                .get(child as usize)
                .ok_or_else(|| EngineError::internal("no table for the child request"))?;
            self.store
                .update(|l| l.claim_send(id, epoch, child, None, now))?;
            self.faults.hit(FaultPoint::AfterClaim)?;
            let sent = self.send_clone(req, item, child, &body).await;
            self.faults.hit(FaultPoint::AfterSend)?;
            let now = self.now();
            match sent {
                Ok(v) => self.store.update(|l| {
                    l.record_committed(
                        id,
                        child,
                        CommittedVersion {
                            table_uuid: v.table_uuid,
                            snapshot_id: v.snapshot_id,
                            schema_id: v.schema_id,
                        },
                        now,
                    )
                })?,
                Err(e) if e.code == ErrorCode::ObjectAlreadyExists => {
                    // 同じ物理名のテーブルがある: 自分の証跡（とUUID）があれば確定、なければ別の要求のもので不成立。
                    match self.find_clone(req, item, child, &body).await? {
                        Some(v) => self.store.update(|l| {
                            l.record_committed(
                                id,
                                child,
                                CommittedVersion {
                                    table_uuid: v.table_uuid,
                                    snapshot_id: v.snapshot_id,
                                    schema_id: v.schema_id,
                                },
                                now,
                            )
                        })?,
                        None => self
                            .store
                            .update(|l| l.record_rejected(id, epoch, child, now).map(|_| ()))?,
                    }
                }
                Err(e) if is_injected_stop(&e) => return Err(e),
                Err(_) => self.store.update(|l| l.mark_unknown(id, child, now))?,
            }
        }
        let now = self.now();
        if req.tables.is_empty() {
            // 空のデータベース・スキーマのCLONE: 送るものがないので、公開の時点の再認可だけで決着させる。
            self.store
                .update(|l| l.ready_without_children(id, epoch, now))?;
        } else {
            self.store.update(|l| l.settle(id, now))?;
        }
        self.faults.hit(FaultPoint::AfterRecord)?;
        self.publish_if_pending(id)
    }

    async fn send_clone(
        &self,
        req: &CloneTablesRequest,
        item: &CloneTableItem,
        child: u32,
        body: &CloneBody,
    ) -> Result<crate::pinned::PinnedVersion> {
        match (&body.metadata_location, req.method) {
            (Some(location), CloneMethod::Register) => {
                let resp = self
                    .engine
                    .rest()
                    .register_table(&req.target_namespace, &item.physical_name, location)
                    .await?;
                match resp.status {
                    200..=299 => {}
                    409 => {
                        return Err(EngineError::new(
                            ErrorCode::ObjectAlreadyExists,
                            "the target table already exists",
                        ));
                    }
                    s => {
                        return Err(EngineError::internal(format!(
                            "register table failed ({s}): {}",
                            resp.body
                        )));
                    }
                }
                self.engine
                    .current_version(&req.target_namespace, &item.physical_name)
                    .await
            }
            _ => {
                let mut pinned = self.clone_request(req, item, child);
                pinned.snapshot_id = body.snapshot_id;
                self.engine.clone_table(&pinned).await
            }
        }
    }

    async fn find_clone(
        &self,
        req: &CloneTablesRequest,
        item: &CloneTableItem,
        child: u32,
        body: &CloneBody,
    ) -> Result<Option<crate::pinned::PinnedVersion>> {
        self.engine
            .find_cloned(
                &req.target_namespace,
                &item.physical_name,
                Self::evidence(req.id, child),
                body.table_uuid.as_deref(),
            )
            .await
    }

    /// 再送: 送信した可能性のある子要求を照合し、続きを送るか、決着させる。
    async fn recover_clone(
        &self,
        req: &CloneTablesRequest,
        id: OperationId,
    ) -> Result<OperationResult> {
        let op = self
            .store
            .read(|l| l.operation(id).cloned())
            .ok_or_else(|| EngineError::internal("the operation disappeared"))?;
        if op.state.is_decided() {
            return self.finish(id);
        }
        for c in op
            .children
            .iter()
            .filter(|c| matches!(c.state, ChildState::MaybeSent | ChildState::Unknown))
        {
            let body: CloneBody = match c.body.as_deref() {
                Some(b) => serde_json::from_str(b)?,
                None => continue,
            };
            let item = req
                .tables
                .get(c.id as usize)
                .ok_or_else(|| EngineError::internal("no table for the child request"))?;
            let found = self.find_clone(req, item, c.id, &body).await?;
            let now = self.now();
            match found {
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
        if op.state == OperationState::Running && op.has_unsettled_children() {
            // 送信した可能性のある子要求が残っている: 世代を進めずに、残りの未送信を取り消して結果不明にする
            // （元の担当がまだ応答を待っているかもしれない。その担当の確定や拒否の応答で決着できるように）。
            let now = self.now();
            let epoch = op.epoch;
            let unsent: Vec<u32> = op
                .children
                .iter()
                .filter(|c| c.state == ChildState::Unsent)
                .map(|c| c.id)
                .collect();
            self.store.update(|l| {
                for c in &unsent {
                    l.cancel_child(id, epoch, *c, now)?;
                }
                l.settle(id, now).map(|_| ())
            })?;
            return self.finish(id);
        }
        if op.state == OperationState::Running {
            let now = self.now();
            let epoch = self.store.update(|l| l.take_over(id, now))?;
            if op.children.len() < req.tables.len() {
                // 子要求を全部記録する前に止まった: 何も送っていないので、不成立にする。
                return self.fail_clone(
                    req,
                    epoch,
                    EngineError::new(
                        ErrorCode::CommitConflict,
                        "the operation stopped before its requests were recorded; retry with a new operation ID",
                    ),
                );
            }
            return self.send_clones(req, epoch).await;
        }
        self.publish_if_pending(id)
    }
}
