//! 操作の台帳（仕様書 §3.6）と書き込みの借用（仕様書 §7.4）。段階0の計画05a。
//!
//! Icebergへのコミットと制御プレーンへの記録は別々の永続化なので、その間で止まっても、確かめられる範囲では
//! 一度だけ実行した状態に収束させ、確かめられなければ「結果不明」のまま止める。この台帳はその状態機械で、
//! I/Oを持たない。呼び出し側（エンジンの書き込みの担当、Account DO）が、台帳の変更を1回ずつ永続化してから
//! 次の手順に進む。
//!
//! - **送信の境界**（§3.6.2）: 子要求は、HTTPの要求を送る**前に** [`Ledger::claim_send`] で
//!   「送信した可能性あり」に移す。「未送信」は、取り消し（[`Ledger::cancel_child`]）の後にどの担当も
//!   取得できない場合だけ、不成立の証拠になる。
//! - **担当の世代**（epoch）: 再送で別の担当が引き継ぐときは [`Ledger::take_over`] で世代を進める。古い担当は、
//!   子要求の追加と送信の取得が世代の比較で失敗するので、引き継いだ後に何も送れない。
//! - **決着**（§3.6.4）: 証跡が見えれば確定。元の要求への直接の応答で、カタログが要求を拒んだと分かれば不成立。
//!   それ以外（応答の喪失、タイムアウト、5xx）は結果不明のまま維持する。冪等キーの再送による自動の決着は、
//!   カタログごとの設定（[`CatalogRecovery`]。計画05b）が許す場合だけ、期限内に同じキーで送り直す
//!   （[`Ledger::resend_key`]）。再送の成功は証跡を確かめてから確定にし、不成立は立証できる応答だけ
//!   （[`classify_resend`]、[`Ledger::record_proven_failure`]）。
//! - **公開**（§3.6.4、§3.6.5）: 列の変更とテーブルの作成は、物理的な確定の後に、公開済みの版の組を進めて
//!   公開する。公開と、操作の確定の記録は、同じ変更で行う。
//! - **保持**（§3.6.7）: 受け付ける最古の時刻を永続化し、過去へ戻さない。
//!
//! 時刻は外から渡す。操作IDの時刻（UUIDv7のミリ秒）と比べるため、台帳の時刻の比較はミリ秒で行う。

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{Error, ErrorCode, Result};
use crate::id::{ObjectId, OperationId, Timestamp};

const MILLIS_PER_DAY: i64 = 86_400_000;

/// Status returned for a successful statement without an affected row count.
pub const STATEMENT_SUCCEEDED: &str = "Statement executed successfully.";

/// 台帳の設定（仕様書 §3.6.7。どれも初版の既定値で、設定で変えられる）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct LedgerConfig {
    /// 終わった操作を一覧に出す期間（決着した時刻から）。
    pub list_days: i64,
    /// 同じ操作IDを新しい操作として実行させない期間。
    pub dedup_days: i64,
    /// 未来の時刻の操作IDを受け付ける許容の幅（ミリ秒）。
    pub clock_skew_millis: i64,
}

impl Default for LedgerConfig {
    fn default() -> Self {
        LedgerConfig {
            list_days: 7,
            dedup_days: 30,
            clock_skew_millis: 5 * 60 * 1000,
        }
    }
}

/// 子要求を送るカタログのエンドポイント（不成立を立証できる応答の一覧は、エンドポイントごとに持つ。§3.6.4の3）。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Endpoint {
    /// テーブルのコミット（`POST .../namespaces/{ns}/tables/{table}`）。DMLと列の変更。
    CommitTable,
}

/// 再送の応答のうち、元のキーに結び付いた終端の失敗だと立証できるもの（§3.6.4の3）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ProvenFailure {
    pub endpoint: Endpoint,
    pub status: u16,
    /// Iceberg RESTの `error.type`。
    pub error_type: String,
}

/// カタログごとの自動の決着の設定（計画05b。§3.6.2、§3.6.4）。実機の試験で確かめてから書く。
///
/// 既定（[`CatalogRecovery::default`]）は、冪等キーで送り直さず、立証できる応答もない（結果不明のまま止める）。
/// 知らないカタログはこの既定で扱う。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CatalogRecovery {
    /// 冪等キーの期限内に、台帳の不変の要求本文を同じキーで送り直してよいか。カタログが冪等キーの有効期間を
    /// 広告し、同じキーの2回目以降を実行しないことを実機で確かめた場合だけ真にする。
    pub resend_with_key: bool,
    /// 期限の手前で送り直しをやめる余裕（秒）。期限の直前に送った再送が、カタログに着く前に期限を過ぎると、
    /// 新しい要求として実行され得るため。
    pub resend_margin_seconds: i64,
    /// 不成立を立証できる再送の応答。初期値は空（§3.6.4の3）。
    pub proven_failures: Vec<ProvenFailure>,
}

impl Default for CatalogRecovery {
    fn default() -> Self {
        CatalogRecovery {
            resend_with_key: false,
            resend_margin_seconds: 120,
            proven_failures: Vec::new(),
        }
    }
}

impl CatalogRecovery {
    /// Enable same-key replay only for the catalog release measured in plan 05b.
    pub fn for_catalog(kind: Option<&str>, version: Option<&str>) -> Self {
        match (kind, version) {
            (Some("lakekeeper"), Some("0.15.1" | "v0.15.1")) => Self::lakekeeper_v0_15(),
            _ => Self::default(),
        }
    }

    /// Lakekeeper v0.15.1（2026-12-02に `tools/idempotency/probe.py` で採取。`docs/measurements/05b-catalog-recovery.md`）。
    ///
    /// - 同じキーの2回目以降は実行せず、最初の成功の応答（その時点の新しい状態）を返す。キーはテーブルや本文に
    ///   結び付かない（別のテーブル・別の本文でも、使ったキーには200を返し、何もしない）。
    /// - 処理中は `409 RequestInProgress`。終端の失敗は保存しない（要件の不一致の409の後に要件が満たされると、
    ///   同じキーの再送が成功する）。そのため、立証できる応答はない。
    pub fn lakekeeper_v0_15() -> CatalogRecovery {
        CatalogRecovery {
            resend_with_key: true,
            ..CatalogRecovery::default()
        }
    }

    /// Basin Catalog（2026-12-02に採取）。冪等キーの有効期間を広告せず、`Idempotency-Key` を無視する
    /// （同じキーの再送も毎回コミットし、不正なキーも受け付ける）。送り直さない。
    pub fn basin_catalog() -> CatalogRecovery {
        CatalogRecovery::default()
    }
}

/// 再送の応答の判定（§3.6.4の2・3）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ResendVerdict {
    /// 成功の応答。確定とするのは、証跡を確かめた後（版は証跡から決める。§3.6.3）。
    Succeeded,
    /// 元のキーに結び付いた終端の失敗だと立証できた。
    Failed,
    /// 立証できない（処理中、認証・認可のエラー、過負荷、出所を特定できない4xx、5xx、タイムアウト）。
    Unknown,
}

/// 再送の応答を、カタログの設定で判定する。`status` が `None` なら、応答を受けられなかった（送信の失敗）。
pub fn classify_resend(
    recovery: &CatalogRecovery,
    endpoint: Endpoint,
    status: Option<u16>,
    error_type: Option<&str>,
) -> ResendVerdict {
    let Some(status) = status else {
        return ResendVerdict::Unknown;
    };
    if (200..300).contains(&status) {
        return ResendVerdict::Succeeded;
    }
    let proven = recovery.proven_failures.iter().any(|p| {
        p.endpoint == endpoint && p.status == status && Some(p.error_type.as_str()) == error_type
    });
    if proven {
        ResendVerdict::Failed
    } else {
        ResendVerdict::Unknown
    }
}

/// UUIDv7の操作IDに含まれる時刻（UNIXエポックからのミリ秒）。UUIDv7でなければ `None`。
pub fn operation_id_millis(id: OperationId) -> Option<i64> {
    let version = (id.0 >> 76) & 0xF;
    let variant = (id.0 >> 62) & 0b11;
    if version != 7 || variant != 0b10 {
        return None;
    }
    Some((id.0 >> 80) as i64)
}

/// 決まった入力から、時系列に並ぶUUIDv7の操作IDを作る（Taskの子実行など、記録の再生で同じIDにする）。
/// 時刻は `now`（UNIXエポックからのマイクロ秒）のミリ秒部分を使う。
pub fn derived_operation_id(now: Timestamp, salt: u128, label: &[u8]) -> OperationId {
    let millis = millis(now).max(0) as u128 & 0xffff_ffff_ffff;
    let mut seed = alloc::vec::Vec::with_capacity(16 + label.len() + 1);
    seed.extend_from_slice(&salt.to_be_bytes());
    seed.extend_from_slice(label);
    seed.push(0);
    let mut other = alloc::vec::Vec::with_capacity(seed.len() + 1);
    other.extend_from_slice(&seed);
    other.push(1);
    let a = request_hash(&seed);
    let b = request_hash(&other);
    let mut value = (millis << 80) | (0b10u128 << 62) | (7u128 << 76);
    value |= a & ((1u128 << 62) - 1);
    value |= ((((a >> 62) & 0xfff) ^ (b & 0xfff)) & 0xfff) << 64;
    // The version nibble (bits 76..80) and variant bits (62..64) stay fixed.
    value &= !(0xfu128 << 76);
    value |= 7u128 << 76;
    value &= !(0b11u128 << 62);
    value |= 0b10u128 << 62;
    OperationId(value)
}

/// 要求の内容のハッシュ（FNV-1a 128ビット）。同じ操作IDで内容が違う要求を見分けるのに使う（§3.6.1）。
/// 暗号学的なハッシュではない（衝突させて得をするのは、自分の操作IDを使う本人だけ）。
pub fn request_hash(bytes: &[u8]) -> u128 {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013B;
    let mut h = OFFSET;
    for b in bytes {
        h ^= u128::from(*b);
        h = h.wrapping_mul(PRIME);
    }
    h
}

fn millis(t: Timestamp) -> i64 {
    t.0.div_euclid(1000)
}

/// 操作の種類。公開の要否と、隔離の範囲が違う。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum OperationKind {
    /// 既存のテーブルへのデータの書き込み（DML）。Icebergのコミットそのものが公開になる（§7.4）。
    Data,
    /// 既存のテーブルの列の変更。物理的な確定の後に、公開済みの版の組を進める（§3.6.5）。
    SchemaChange,
    /// テーブルの作成。物理的な確定の後に、制御プレーンで公開する。
    CreateTable,
    /// 制御プレーンだけで完結する変更（`GRANT`、`CREATE USER` など。子要求を持たない）。変更と操作の終端の
    /// 記録を、Account DOの同じ記録で確定する（§3.6.2）。結果不明にはならない。
    Control,
    /// WAP の操作（仕様書 §9.13.4）。候補のブランチへのコミット・検査・公開・破棄。
    /// 未決着の間は対象テーブルの競合する変更と回収を止める。
    Wap,
}

impl OperationKind {
    /// `SHOW OPERATIONS` の種類の列に出す名前（文の種類が分からない操作に使う）。
    pub fn name(self) -> &'static str {
        match self {
            OperationKind::Data => "DATA",
            OperationKind::SchemaChange => "SCHEMA_CHANGE",
            OperationKind::CreateTable => "CREATE_TABLE",
            OperationKind::Control => "CONTROL",
            OperationKind::Wap => "WAP",
        }
    }
}

/// 操作（親）の状態（§3.6.4）。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum OperationState {
    /// 実行中（担当が子要求を作って送っている）。
    Running,
    /// すべての子要求が確定し、公開をまだ終えていない。
    PublishPending,
    /// 既存のテーブルの列の変更が物理的に確定したが、公開の時点の再認可に失敗した（§3.6.5）。
    /// 公開するまで、そのテーブルを変える操作を止める。
    PhysicallyChangedUnpublished,
    Committed,
    Failed,
    /// 結果不明の子要求はないが、公開できる状態にならなかった。
    EndedUnpublished,
    /// 結果不明か送信した可能性ありの子要求が残っている。
    Unknown,
}

impl OperationState {
    /// `SHOW OPERATIONS` の状態の列に出す名前。
    pub fn name(self) -> &'static str {
        match self {
            OperationState::Running => "RUNNING",
            OperationState::PublishPending => "PUBLISH_PENDING",
            OperationState::PhysicallyChangedUnpublished => "CHANGED_UNPUBLISHED",
            OperationState::Committed => "COMMITTED",
            OperationState::Failed => "FAILED",
            OperationState::EndedUnpublished => "ENDED_UNPUBLISHED",
            OperationState::Unknown => "UNKNOWN",
        }
    }

    /// 本人が次に取れる操作（§3.6.7）。
    /// - `RESEND`: 同じ操作IDで送り直す（続きを完了させる）。
    /// - `WAIT`: 結果不明。照合を待つ（同じ操作IDの再送は、照合の結果を返す）。決着は管理者が行う。
    /// - `ASK_ADMIN`: 物理的に変更したが公開できなかった。管理者の決着を待つ（§3.6.5）。
    /// - `RETRY_WITH_NEW_ID`: 何も変えずに終わった。やり直すなら新しい操作IDで送る。
    /// - `NONE`: 確定した。
    pub fn next_action(self) -> &'static str {
        match self {
            OperationState::Running | OperationState::PublishPending => "RESEND",
            OperationState::Unknown => "WAIT",
            OperationState::PhysicallyChangedUnpublished => "ASK_ADMIN",
            OperationState::Failed | OperationState::EndedUnpublished => "RETRY_WITH_NEW_ID",
            OperationState::Committed => "NONE",
        }
    }

    /// 決着した（終端の）状態か。
    pub fn is_decided(self) -> bool {
        matches!(
            self,
            OperationState::Committed | OperationState::Failed | OperationState::EndedUnpublished
        )
    }
}

/// 子要求の状態（§3.6.2、§3.6.4）。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum ChildState {
    Unsent,
    Cancelled,
    MaybeSent,
    Committed,
    Failed,
    Unknown,
}

/// 子要求の対象。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ChildTarget {
    /// 既存のテーブル（IcebergのテーブルUUID）。
    Table { table_uuid: String },
    /// 作るテーブル。IcebergのテーブルUUIDは照合の後に結び付ける。
    NewTable {
        object: ObjectId,
        namespace: String,
        physical_name: String,
    },
}

/// 子要求が確定した版（証跡から決める。§3.6.3）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CommittedVersion {
    pub table_uuid: String,
    pub snapshot_id: Option<i64>,
    pub schema_id: i32,
}

/// 子要求。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Child {
    pub id: u32,
    pub target: ChildTarget,
    /// 送信先のカタログ。
    pub catalog: String,
    /// 再送できる不変の要求本文。決着した後に消す（§3.6.7）。
    pub body: Option<String>,
    /// 冪等キー。カタログが有効期間を広告していなければ `None`。
    pub idempotency_key: Option<String>,
    pub first_sent_at: Option<Timestamp>,
    /// 冪等キーの期限。最初に送った時刻と有効期間から決め、延ばさない。
    pub key_expires_at: Option<Timestamp>,
    pub state: ChildState,
    pub committed: Option<CommittedVersion>,
    /// 冪等キーで送り直したか（送り直す前に永続化する）。送り直した後は、元の要求への直接の拒否を不成立の
    /// 証拠にしない（再送が先にコミットし、元の要求がその競合で拒まれ得るため）。
    pub resent: bool,
    /// 確定した対象のテーブルから、この子要求の証跡を消し終えたか（§3.6.3の掃除。複数のテーブルを作る操作で、
    /// テーブルごとに記録する）。
    pub evidence_cleaned: bool,
}

/// 子要求の作成に渡す内容。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ChildSpec {
    pub target: ChildTarget,
    pub catalog: String,
    pub body: String,
    pub idempotency_key: Option<String>,
}

/// 書き込みの借用（§7.4）。借用中のファイルは回収しない。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Lease {
    /// CLONE holds the source UUID and its snapshot (including the empty table)
    /// independently of any destination prefixes to be reclaimed on failure.
    pub sources: Vec<(String, Option<i64>)>,
    /// 書くファイルのプレフィックス。
    pub prefixes: Vec<String>,
    pub expires_at: Timestamp,
}

/// 操作の記録。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Operation {
    pub id: OperationId,
    /// 実行主体（利用者）。
    pub principal: String,
    pub request_hash: u128,
    pub kind: OperationKind,
    /// 文の種類（`GRANT ROLE`、`CREATE USER` など。`SHOW OPERATIONS` の種類の列）。
    pub statement: Option<String>,
    /// 対象のテーブル（IcebergのテーブルUUID）。作成ではUUIDを照合の後に入れる。
    pub target_table: Option<String>,
    /// 期待する版（列の変更とDMLではschema ID、作成では0）。
    pub expected_version: i64,
    pub state: OperationState,
    /// 担当の世代。
    pub epoch: u32,
    pub accepted_at: Timestamp,
    pub updated_at: Timestamp,
    pub decided_at: Option<Timestamp>,
    /// 利用者に返す結果の要約（変更した行数など）。子要求と同じ変更で記録する。
    pub result: Option<String>,
    pub children: Vec<Child>,
    pub lease: Option<Lease>,
    /// 公開する版の組（列の変更とテーブルの作成）。
    pub publish: Option<PublishedVersion>,
    /// テーブルのプロパティの証跡（`shirokuma.op.*`）の掃除を終えたか。掃除を終えるまで、終端の記録を消さない
    /// （記録を消すと、残った証跡を確定済みと判定できなくなるため）。
    pub evidence_cleaned: bool,
}

impl Operation {
    fn child_mut(&mut self, child: u32) -> Result<&mut Child> {
        self.children
            .iter_mut()
            .find(|c| c.id == child)
            .ok_or_else(|| Error::internal(format!("child request {child} does not exist")))
    }

    pub fn child(&self, child: u32) -> Option<&Child> {
        self.children.iter().find(|c| c.id == child)
    }

    /// テーブルのプロパティに証跡を残す操作か（確定した列の変更とテーブルの作成）。DMLの証跡はスナップショットの
    /// summaryにあり、プロパティの掃除の対象ではない。
    pub fn needs_evidence_cleanup(&self) -> bool {
        matches!(
            self.kind,
            OperationKind::SchemaChange | OperationKind::CreateTable
        ) && self.state == OperationState::Committed
            && !self.evidence_cleaned
    }

    /// 送信した可能性のある子要求（結果不明を含む）が残っているか。
    pub fn has_unsettled_children(&self) -> bool {
        self.children
            .iter()
            .any(|c| matches!(c.state, ChildState::MaybeSent | ChildState::Unknown))
    }
}

/// 公開済みの版の組の列（§3.6.5）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PublishedColumn {
    pub field_id: i32,
    pub name: String,
    pub logical_type: String,
}

/// テーブルごとの公開済みの版の組。読み手はカタログの現在のschemaではなく、これで列を解決する。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PublishedVersion {
    pub schema_id: i32,
    pub columns: Vec<PublishedColumn>,
}

/// 回収の手順に渡したもの（§3.6.4の「未公開で終了」「不成立」）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ReclaimItem {
    /// 作ったが公開しないテーブル。
    Table {
        operation: OperationId,
        namespace: String,
        physical_name: String,
        table_uuid: Option<String>,
    },
    /// 書いたがコミットに含まれなかったファイルのプレフィックス。
    Prefixes {
        operation: OperationId,
        prefixes: Vec<String>,
    },
}

/// 操作の受付の結果。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Begun {
    /// 新しい操作として受け付けた。担当の世代を返す。
    New { epoch: u32 },
    /// 同じ操作IDの記録がある（再送）。最初の実行の結果を返すか、続きを完了させる。
    Existing(alloc::boxed::Box<Operation>),
}

/// 受け付ける操作の内容。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct OperationRequest {
    pub id: OperationId,
    pub principal: String,
    pub request_hash: u128,
    pub kind: OperationKind,
    /// 文の種類（[`Operation::statement`]）。
    pub statement: Option<String>,
    pub target_table: Option<String>,
    pub expected_version: i64,
}

/// 操作の台帳。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Ledger {
    config: LedgerConfig,
    /// 新しい操作IDとして受け付ける最古の時刻（ミリ秒）。過去へ戻さない。
    oldest_accepted_millis: i64,
    operations: BTreeMap<OperationId, Operation>,
    published: BTreeMap<String, PublishedVersion>,
    reclaim: Vec<ReclaimItem>,
    /// カタログの名前ごとの自動の決着の設定（なければ [`CatalogRecovery::default`]）。
    recovery: BTreeMap<String, CatalogRecovery>,
}

fn invalid_state(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::InvalidState, message)
}

fn outcome_unknown(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::OperationOutcomeUnknown, message)
}

impl Default for Ledger {
    fn default() -> Self {
        Ledger::new(LedgerConfig::default())
    }
}

impl Ledger {
    pub fn new(config: LedgerConfig) -> Ledger {
        Ledger {
            config,
            oldest_accepted_millis: i64::MIN,
            operations: BTreeMap::new(),
            published: BTreeMap::new(),
            reclaim: Vec::new(),
            recovery: BTreeMap::new(),
        }
    }

    /// Isolated scratch space for one synchronous control request with no table target.
    /// Preserve duplicate detection without copying unrelated operation results.
    pub fn control_stage(&self, id: OperationId) -> Self {
        let mut stage = Self::new(self.config);
        stage.oldest_accepted_millis = self.oldest_accepted_millis;
        if let Some(op) = self.operations.get(&id) {
            stage.operations.insert(id, op.clone());
        }
        stage
    }

    /// Publish only a newly admitted control operation. Existing IDs return
    /// through the replay path and must never overwrite the canonical record.
    pub fn publish_control(&mut self, mut stage: Self) -> Result<()> {
        if stage.operations.len() != 1 || stage.config != self.config {
            return Err(invalid_state("Invalid control stage"));
        }
        let (id, op) = stage.operations.pop_first().unwrap();
        if self.operations.contains_key(&id)
            || op.target_table.is_some()
            || !matches!(
                op.kind,
                OperationKind::Control | OperationKind::SchemaChange
            )
        {
            return Err(invalid_state("Invalid control operation"));
        }
        self.oldest_accepted_millis = self
            .oldest_accepted_millis
            .max(stage.oldest_accepted_millis);
        self.operations.insert(id, op);
        Ok(())
    }

    pub fn config(&self) -> LedgerConfig {
        self.config
    }

    /// カタログの自動の決着の設定を書く（計画05b。実機の試験で確かめた値）。
    pub fn set_catalog_recovery(&mut self, catalog: impl Into<String>, recovery: CatalogRecovery) {
        self.recovery.insert(catalog.into(), recovery);
    }

    /// カタログの自動の決着の設定。書いていなければ既定（送り直さない）。
    pub fn catalog_recovery(&self, catalog: &str) -> CatalogRecovery {
        self.recovery.get(catalog).cloned().unwrap_or_default()
    }

    /// 子要求を冪等キーで送り直してよければ、そのキーを返す（§3.6.2、§3.6.4の2）。条件: 操作が決着しておらず、
    /// 子要求が送信した可能性あり・結果不明で、要求本文とキーがあり、カタログの設定が送り直しを許し、
    /// 期限まで余裕があること。期限を過ぎた子要求は、新しいキーでも送り直さない。
    pub fn resend_key(&self, id: OperationId, child: u32, now: Timestamp) -> Option<String> {
        let c = self.operations.get(&id)?.child(child)?;
        self.resend_key_with_profile(id, child, now, &self.catalog_recovery(&c.catalog))
    }

    pub fn resend_key_with_profile(
        &self,
        id: OperationId,
        child: u32,
        now: Timestamp,
        recovery: &CatalogRecovery,
    ) -> Option<String> {
        let op = self.operations.get(&id)?;
        if !matches!(op.state, OperationState::Running | OperationState::Unknown) {
            return None;
        }
        let c = op.child(child)?;
        if !matches!(c.state, ChildState::MaybeSent | ChildState::Unknown) || c.body.is_none() {
            return None;
        }
        if !recovery.resend_with_key {
            return None;
        }
        let expires = c.key_expires_at?;
        let latest = millis(expires).saturating_sub(recovery.resend_margin_seconds * 1000);
        if millis(now) >= latest {
            return None;
        }
        c.idempotency_key.clone()
    }

    /// 再送の応答で、元のキーに結び付いた終端の失敗だと立証できた子要求を不成立にする（§3.6.4の3）。
    /// 判定は [`classify_resend`] で行い、立証できた場合だけ呼ぶ。
    pub fn record_resend_failure(
        &mut self,
        id: OperationId,
        child: u32,
        now: Timestamp,
    ) -> Result<OperationState> {
        self.record_proven_failure(id, child, now)
    }

    /// A terminal same-key reply or a complete ancestry proof has ruled out the original commit.
    pub fn record_proven_failure(
        &mut self,
        id: OperationId,
        child: u32,
        now: Timestamp,
    ) -> Result<OperationState> {
        {
            let op = self.op_mut(id)?;
            if op.state.is_decided() {
                return Err(invalid_state("The operation is already decided."));
            }
            let c = op.child_mut(child)?;
            if !matches!(c.state, ChildState::MaybeSent | ChildState::Unknown) {
                return Err(invalid_state("The child request is not in flight."));
            }
            c.state = ChildState::Failed;
            if op.state == OperationState::Unknown {
                op.state = OperationState::Running;
            }
            op.updated_at = now;
        }
        self.settle(id, now)
    }

    /// 設定を変える。重複防止の期間を延ばしても、受け付ける最古の時刻は戻さない（§3.6.7）。
    pub fn set_config(&mut self, config: LedgerConfig) -> Result<()> {
        if config.list_days < 0 || config.dedup_days <= 0 || config.clock_skew_millis < 0 {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                "Invalid operation retention.",
            ));
        }
        self.config = config;
        Ok(())
    }

    pub fn oldest_accepted_millis(&self) -> i64 {
        self.oldest_accepted_millis
    }

    /// 受け付ける最古の時刻を「現在時刻 − 重複防止の期間」まで進める（単調）。
    pub fn advance(&mut self, now: Timestamp) {
        let candidate = millis(now).saturating_sub(self.config.dedup_days * MILLIS_PER_DAY);
        if candidate > self.oldest_accepted_millis {
            self.oldest_accepted_millis = candidate;
        }
    }

    pub fn operation(&self, id: OperationId) -> Option<&Operation> {
        self.operations.get(&id)
    }

    pub fn operations(&self) -> impl Iterator<Item = &Operation> {
        self.operations.values()
    }

    fn op_mut(&mut self, id: OperationId) -> Result<&mut Operation> {
        self.operations
            .get_mut(&id)
            .ok_or_else(|| Error::new(ErrorCode::ObjectNotFound, "Operation does not exist."))
    }

    fn op_epoch_mut(&mut self, id: OperationId, epoch: u32) -> Result<&mut Operation> {
        let op = self.op_mut(id)?;
        if op.epoch != epoch {
            return Err(invalid_state(
                "Another worker has taken over the operation.",
            ));
        }
        Ok(op)
    }

    /// テーブルの公開済みの版の組。
    pub fn published(&self, table_uuid: &str) -> Option<&PublishedVersion> {
        self.published.get(table_uuid)
    }

    /// 既存のテーブルの公開済みの版の組を登録する（テーブルを台帳の管理下に置く）。
    pub fn register_published(&mut self, table_uuid: impl Into<String>, version: PublishedVersion) {
        self.published.insert(table_uuid.into(), version);
    }

    /// 回収の手順に渡したもの。
    pub fn reclaim_items(&self) -> &[ReclaimItem] {
        &self.reclaim
    }

    /// 操作を受け付ける（§3.6.1）。同じ操作IDの記録があれば、内容が同じなら `Existing`、違えば
    /// `OPERATION_ID_CONFLICT`。記録がなければ、操作IDの時刻を確かめてから新しい操作として受け付ける。
    pub fn begin(&mut self, req: OperationRequest, now: Timestamp) -> Result<Begun> {
        self.begin_with(req, now, false)
    }

    /// 旧版の孤立予約を台帳へ移行する専用の受付。既存の予約がある呼び出し側だけが使う。
    /// UUIDv7の形式と未来時刻の検査は残し、重複防止期間の期限検査だけを移行に限って免除する。
    /// 通常の文の受付は [`Ledger::begin`] の期限検査を通る。
    pub fn begin_legacy_migration(
        &mut self,
        req: OperationRequest,
        now: Timestamp,
    ) -> Result<Begun> {
        self.begin_with(req, now, true)
    }

    fn begin_with(
        &mut self,
        req: OperationRequest,
        now: Timestamp,
        legacy_migration: bool,
    ) -> Result<Begun> {
        self.advance(now);
        if let Some(existing) = self.operations.get(&req.id) {
            if existing.principal != req.principal
                || existing.request_hash != req.request_hash
                || existing.kind != req.kind
                || (existing.target_table.is_some()
                    && req.target_table.is_some()
                    && existing.target_table != req.target_table)
            {
                return Err(Error::new(
                    ErrorCode::OperationIdConflict,
                    "The operation ID was already used for a different request.",
                ));
            }
            return Ok(Begun::Existing(alloc::boxed::Box::new(existing.clone())));
        }
        let id_millis = operation_id_millis(req.id).ok_or_else(|| {
            Error::new(
                ErrorCode::InvalidParameterValue,
                "The operation ID must be a UUIDv7.",
            )
        })?;
        if !legacy_migration && id_millis < self.oldest_accepted_millis {
            return Err(Error::new(
                ErrorCode::OperationIdExpired,
                "The operation ID is older than the duplicate protection period.",
            ));
        }
        if id_millis > millis(now).saturating_add(self.config.clock_skew_millis) {
            return Err(Error::new(
                ErrorCode::OperationIdClockSkew,
                "The operation ID is too far in the future. Check the client clock.",
            ));
        }
        if let Some(table) = &req.target_table {
            self.check_writable(table)?;
        }
        self.operations.insert(
            req.id,
            Operation {
                id: req.id,
                principal: req.principal,
                request_hash: req.request_hash,
                kind: req.kind,
                statement: req.statement,
                target_table: req.target_table,
                expected_version: req.expected_version,
                state: OperationState::Running,
                epoch: 0,
                accepted_at: now,
                updated_at: now,
                decided_at: None,
                result: None,
                children: Vec::new(),
                lease: None,
                publish: None,
                evidence_cleaned: false,
            },
        );
        Ok(Begun::New { epoch: 0 })
    }

    /// テーブルを変える操作を止めている理由があれば `OPERATION_OUTCOME_UNKNOWN`（§3.6.5、§3.6.6）。
    pub fn check_writable(&self, table_uuid: &str) -> Result<()> {
        for op in self.operations.values() {
            if op.target_table.as_deref() != Some(table_uuid) {
                continue;
            }
            let blocking = match op.state {
                OperationState::Unknown
                | OperationState::PublishPending
                | OperationState::PhysicallyChangedUnpublished => true,
                // 実行中の列の変更は、送信した可能性のある時点から隔離する（物理的に変わったかもしれない）。
                OperationState::Running => {
                    op.kind == OperationKind::Wap
                        || (op.kind == OperationKind::SchemaChange
                            && op.children.iter().any(|c| {
                                matches!(
                                    c.state,
                                    ChildState::MaybeSent
                                        | ChildState::Unknown
                                        | ChildState::Committed
                                )
                            }))
                }
                _ => false,
            };
            if blocking {
                return Err(outcome_unknown(
                    "The table has an operation whose outcome is not settled.",
                ));
            }
        }
        Ok(())
    }

    /// 再送で担当を引き継ぐ。世代を進め、古い担当の子要求の追加と送信の取得を失敗させる。
    /// 実行中の操作だけが対象。
    pub fn take_over(&mut self, id: OperationId, now: Timestamp) -> Result<u32> {
        let op = self.op_mut(id)?;
        if op.state != OperationState::Running {
            return Err(invalid_state("The operation is not running."));
        }
        op.epoch = op.epoch.wrapping_add(1);
        op.updated_at = now;
        Ok(op.epoch)
    }

    /// 結果不明の WAP 操作に、確認した物理テーブル UUID を結び付ける。
    pub fn pin_wap_table(
        &mut self,
        id: OperationId,
        epoch: u32,
        table_uuid: &str,
        expected_version: i64,
    ) -> Result<()> {
        if table_uuid.is_empty() {
            return Err(invalid_state(
                "Missing table identity for the WAP operation.",
            ));
        }
        let (kind, state, existing) = {
            let op = self.operations.get(&id).ok_or_else(|| {
                Error::new(ErrorCode::ObjectNotFound, "Operation does not exist.")
            })?;
            if op.epoch != epoch {
                return Err(invalid_state(
                    "Another worker has taken over the operation.",
                ));
            }
            (op.kind, op.state, op.target_table.clone())
        };
        if kind != OperationKind::Wap || state != OperationState::Running {
            return Err(invalid_state(
                "Only a running WAP operation can pin a table.",
            ));
        }
        if let Some(existing) = existing.as_deref() {
            if existing != table_uuid {
                return Err(Error::new(
                    ErrorCode::CatalogVersionChanged,
                    "The WAP target table changed.",
                ));
            }
        } else {
            self.check_writable(table_uuid)?;
            let op = self.op_epoch_mut(id, epoch)?;
            op.target_table = Some(table_uuid.into());
        }
        let op = self.op_epoch_mut(id, epoch)?;
        op.expected_version = expected_version;
        Ok(())
    }

    /// 書き込みの借用を登録する（ファイルを書く前）。
    pub fn register_lease(
        &mut self,
        id: OperationId,
        epoch: u32,
        prefixes: Vec<String>,
        expires_at: Timestamp,
        now: Timestamp,
    ) -> Result<()> {
        let op = self.op_epoch_mut(id, epoch)?;
        let lease = op.lease.get_or_insert(Lease {
            sources: Vec::new(),
            prefixes: Vec::new(),
            expires_at,
        });
        for p in prefixes {
            if !lease.prefixes.contains(&p) {
                lease.prefixes.push(p);
            }
        }
        if expires_at > lease.expires_at {
            lease.expires_at = expires_at;
        }
        op.updated_at = now;
        Ok(())
    }

    pub fn pin_clone_source(
        &mut self,
        id: OperationId,
        epoch: u32,
        source: (String, Option<i64>),
    ) -> Result<()> {
        let op = self.op_epoch_mut(id, epoch)?;
        if op.state != OperationState::Running || op.kind != OperationKind::CreateTable {
            return Err(invalid_state(
                "CLONE source requires an active create operation.",
            ));
        }
        let lease = op
            .lease
            .as_mut()
            .ok_or_else(|| invalid_state("Missing CLONE lease."))?;
        if !lease.sources.contains(&source) {
            lease.sources.push(source);
        }
        Ok(())
    }

    /// Bind the catalog identity discovered by read-only column preparation.
    pub fn pin_schema_change(&mut self, id: OperationId, uuid: &str, base: i32) -> Result<()> {
        self.check_writable(uuid)?;
        let op = self.op_mut(id)?;
        if op.kind != OperationKind::SchemaChange
            || op.state != OperationState::Running
            || !op.children.is_empty()
            || op.target_table.is_some()
        {
            return Err(invalid_state("Cannot change the pinned schema"));
        }
        op.target_table = Some(uuid.into());
        op.expected_version = i64::from(base);
        Ok(())
    }

    /// 子要求を「未送信」で記録する（送る前に、不変の要求本文と一緒に永続化する）。
    pub fn add_child(
        &mut self,
        id: OperationId,
        epoch: u32,
        spec: ChildSpec,
        result: Option<String>,
        publish: Option<PublishedVersion>,
        now: Timestamp,
    ) -> Result<u32> {
        let op = self.op_epoch_mut(id, epoch)?;
        if op.state != OperationState::Running {
            return Err(invalid_state("The operation is not running."));
        }
        let child = op.children.iter().map(|c| c.id).max().map_or(0, |m| m + 1);
        op.children.push(Child {
            id: child,
            target: spec.target,
            catalog: spec.catalog,
            body: Some(spec.body),
            idempotency_key: spec.idempotency_key,
            first_sent_at: None,
            key_expires_at: None,
            resent: false,
            state: ChildState::Unsent,
            committed: None,
            evidence_cleaned: false,
        });
        if result.is_some() {
            op.result = result;
        }
        if publish.is_some() {
            op.publish = publish;
        }
        op.updated_at = now;
        Ok(child)
    }

    /// A multi-table registration may continue only after all earlier
    /// children have been positively confirmed, including after lost replies.
    pub fn continue_clone(&mut self, id: OperationId) -> Result<()> {
        let op = self.op_mut(id)?;
        if op.kind != OperationKind::CreateTable
            || !matches!(op.state, OperationState::Running | OperationState::Unknown)
            || op.lease.as_ref().is_none_or(|l| l.sources.is_empty())
            || op.children.is_empty()
            || op.children.iter().any(|c| c.state != ChildState::Committed)
        {
            return Err(invalid_state("CLONE registration has not been confirmed."));
        }
        op.state = OperationState::Running;
        Ok(())
    }

    /// A confirmed CTAS allocation still needs its data child, even after an unknown create reply.
    pub fn continue_ctas_after_create(&mut self, id: OperationId) -> Result<()> {
        let op = self.op_mut(id)?;
        if op.kind != OperationKind::CreateTable
            || !matches!(
                op.statement.as_deref(),
                Some(
                    "CREATE TABLE AS SELECT"
                        | "CREATE OR REPLACE TABLE AS SELECT"
                        | "CREATE TABLE IF NOT EXISTS AS SELECT"
                )
            )
            || !matches!(op.state, OperationState::Running | OperationState::Unknown)
            || !matches!(op.children.as_slice(),[c] if c.state==ChildState::Committed)
        {
            return Err(invalid_state("CTAS creation has not been confirmed."));
        }
        op.state = OperationState::Running;
        Ok(())
    }

    /// 利用者に返す結果の要約を記録する（不成立の理由など）。
    pub fn set_result(&mut self, id: OperationId, result: String) -> Result<()> {
        let op = self.op_mut(id)?;
        op.result = Some(result);
        Ok(())
    }

    /// 送信の境界: HTTPの要求を送る前に、比較と交換で「送信した可能性あり」に移す。
    /// 冪等キーの期限は、最初に送った時刻と有効期間（秒）から決め、延ばさない。
    pub fn claim_send(
        &mut self,
        id: OperationId,
        epoch: u32,
        child: u32,
        key_lifetime_seconds: Option<i64>,
        now: Timestamp,
    ) -> Result<()> {
        let op = self.op_epoch_mut(id, epoch)?;
        if op.state != OperationState::Running {
            return Err(invalid_state("The operation is not running."));
        }
        let c = op.child_mut(child)?;
        if c.state != ChildState::Unsent {
            return Err(invalid_state("The child request was already claimed."));
        }
        c.state = ChildState::MaybeSent;
        if c.first_sent_at.is_none() {
            c.first_sent_at = Some(now);
            if c.idempotency_key.is_some() {
                c.key_expires_at = key_lifetime_seconds.map(|s| now.plus_seconds(s));
            }
        }
        op.updated_at = now;
        Ok(())
    }

    /// 未送信の子要求を取り消す。取り消した後は、どの担当も取得できない（不成立の証拠になる）。
    pub fn cancel_child(
        &mut self,
        id: OperationId,
        epoch: u32,
        child: u32,
        now: Timestamp,
    ) -> Result<()> {
        let op = self.op_epoch_mut(id, epoch)?;
        let c = op.child_mut(child)?;
        if c.state != ChildState::Unsent {
            return Err(invalid_state(
                "Only an unsent child request can be cancelled.",
            ));
        }
        c.state = ChildState::Cancelled;
        op.updated_at = now;
        Ok(())
    }

    /// 証跡（またはこの担当が受けた成功の応答）で、子要求を確定とする。結果不明の子要求も、
    /// 後から証跡が見えれば確定にできる。
    pub fn record_committed(
        &mut self,
        id: OperationId,
        child: u32,
        version: CommittedVersion,
        now: Timestamp,
    ) -> Result<()> {
        let op = self.op_mut(id)?;
        if op.state.is_decided() {
            // 同時の照合が先に同じ確定を記録した後に、元の担当の成功の応答が届いた: 同じ版なら何もしない。
            let same = op.child(child).is_some_and(|c| {
                c.state == ChildState::Committed && c.committed.as_ref() == Some(&version)
            });
            if same {
                return Ok(());
            }
            return Err(invalid_state("The operation is already decided."));
        }
        if op.target_table.is_none() {
            op.target_table = Some(version.table_uuid.clone());
        }
        let c = op.child_mut(child)?;
        match c.state {
            ChildState::MaybeSent | ChildState::Unknown | ChildState::Committed => {}
            _ => return Err(invalid_state("The child request was not sent.")),
        }
        c.state = ChildState::Committed;
        c.committed = Some(version);
        op.updated_at = now;
        Ok(())
    }

    /// 元の要求への直接の応答で、カタログが要求を拒んだ（要件の不一致など）。同じ世代の担当が、
    /// 自分で送った要求の応答を受けた場合だけ使える。再送の応答や、出所を特定できない応答には使わない。
    /// 不成立にしたら `true`。冪等キーで送り直した後なら、結果不明にして `false` を返す。
    pub fn record_rejected(
        &mut self,
        id: OperationId,
        epoch: u32,
        child: u32,
        now: Timestamp,
    ) -> Result<bool> {
        let op = self.op_epoch_mut(id, epoch)?;
        if op.state.is_decided() {
            if op
                .child(child)
                .is_some_and(|c| matches!(c.state, ChildState::Failed | ChildState::Committed))
            {
                return Ok(false);
            }
            return Err(invalid_state("The operation is already decided."));
        }
        let c = op.child_mut(child)?;
        // 同時の再送の照合が、応答を待っている間に結果不明にしていてもよい（拒否された要求は証跡を残さないので、
        // 元の担当の応答でしか決着できない）。
        if !matches!(c.state, ChildState::MaybeSent | ChildState::Unknown) {
            return Err(invalid_state("The child request is not in flight."));
        }
        if c.resent {
            // 冪等キーで送り直した後は、元の要求が再送との競合で拒まれ得る（再送がコミットした）。拒否を不成立の
            // 証拠にせず、結果不明にする（証跡で決着させる）。
            if c.state == ChildState::MaybeSent {
                c.state = ChildState::Unknown;
            }
            op.updated_at = now;
            return Ok(false);
        }
        c.state = ChildState::Failed;
        op.updated_at = now;
        Ok(true)
    }

    /// 冪等キーで送り直すことを、送る**前に**記録する（§3.6.4の2）。決着していない操作の、送信した可能性あり・
    /// 結果不明の子要求だけ。記録の後は、元の要求への直接の拒否を不成立の証拠にしない（[`Ledger::record_rejected`]）。
    pub fn begin_resend(&mut self, id: OperationId, child: u32, now: Timestamp) -> Result<()> {
        let op = self.op_mut(id)?;
        if op.state.is_decided() {
            return Err(invalid_state("The operation is already decided."));
        }
        let c = op.child_mut(child)?;
        if !matches!(c.state, ChildState::MaybeSent | ChildState::Unknown) {
            return Err(invalid_state("The child request is not in flight."));
        }
        c.resent = true;
        op.updated_at = now;
        Ok(())
    }

    /// 結果が分からない子要求を「結果不明」にする（タイムアウト、応答の喪失、担当の停止）。
    pub fn mark_unknown(&mut self, id: OperationId, child: u32, now: Timestamp) -> Result<()> {
        let op = self.op_mut(id)?;
        let c = op.child_mut(child)?;
        if c.state == ChildState::MaybeSent {
            c.state = ChildState::Unknown;
        }
        op.updated_at = now;
        Ok(())
    }

    /// 変更がなかった書き込み（該当する行が0行など）を、子要求なしで確定にする。
    pub fn finish_without_changes(
        &mut self,
        id: OperationId,
        epoch: u32,
        result: Option<String>,
        now: Timestamp,
    ) -> Result<()> {
        let op = self.op_epoch_mut(id, epoch)?;
        if op.state != OperationState::Running || !op.children.is_empty() {
            return Err(invalid_state("The operation already has child requests."));
        }
        op.state = OperationState::Committed;
        op.result = result;
        op.updated_at = now;
        self.decide(id, now)
    }

    /// 送る前に失敗した操作（書き込み後の検査の違反など）を不成立にする。未送信の子要求は取り消す。
    /// 送信した可能性のある子要求や、確定した子要求があれば使えない。
    pub fn fail_before_send(
        &mut self,
        id: OperationId,
        epoch: u32,
        result: Option<String>,
        now: Timestamp,
    ) -> Result<()> {
        let op = self.op_epoch_mut(id, epoch)?;
        if op.state != OperationState::Running {
            return Err(invalid_state("The operation is not running."));
        }
        if op
            .children
            .iter()
            .any(|c| !matches!(c.state, ChildState::Unsent | ChildState::Cancelled))
        {
            return Err(invalid_state("A child request may have been sent."));
        }
        for c in op.children.iter_mut() {
            c.state = ChildState::Cancelled;
        }
        op.state = OperationState::Failed;
        op.result = result;
        op.updated_at = now;
        self.decide(id, now)
    }

    /// 子要求の状態から、操作の状態を決める（§3.6.4）。送信した可能性のある子要求が残っていれば結果不明。
    /// 決着したら、再送に要らない要求本文を消す。
    pub fn settle(&mut self, id: OperationId, now: Timestamp) -> Result<OperationState> {
        let op = self.op_mut(id)?;
        if op.state.is_decided()
            || matches!(
                op.state,
                OperationState::PublishPending | OperationState::PhysicallyChangedUnpublished
            )
        {
            return Ok(op.state);
        }
        for c in op.children.iter_mut() {
            if c.state == ChildState::MaybeSent {
                c.state = ChildState::Unknown;
            }
        }
        let any_unsent = op.children.iter().any(|c| c.state == ChildState::Unsent);
        if any_unsent {
            return Err(invalid_state(
                "Cancel or send every child request before settling the operation.",
            ));
        }
        let unknown = op.children.iter().any(|c| c.state == ChildState::Unknown);
        let committed = op
            .children
            .iter()
            .filter(|c| c.state == ChildState::Committed)
            .count();
        let state = if unknown {
            OperationState::Unknown
        } else if committed == 0 {
            OperationState::Failed
        } else if committed == op.children.len() {
            match op.kind {
                OperationKind::Data | OperationKind::Control | OperationKind::Wap => {
                    OperationState::Committed
                }
                OperationKind::SchemaChange | OperationKind::CreateTable => {
                    OperationState::PublishPending
                }
            }
        } else {
            OperationState::EndedUnpublished
        };
        op.state = state;
        op.updated_at = now;
        if state.is_decided() {
            self.decide(id, now)?;
        }
        Ok(state)
    }

    /// 決着の記録。再送に要らない要求本文を消し、作りかけのものを回収の手順に渡す。
    fn decide(&mut self, id: OperationId, now: Timestamp) -> Result<()> {
        let op = self.op_mut(id)?;
        op.decided_at = Some(now);
        for c in op.children.iter_mut() {
            c.body = None;
        }
        let state = op.state;
        let kind = op.kind;
        let lease = op.lease.clone();
        let created: Vec<(String, String, Option<String>)> = op
            .children
            .iter()
            .filter(|c| c.state == ChildState::Committed)
            .filter_map(|c| match &c.target {
                ChildTarget::NewTable {
                    namespace,
                    physical_name,
                    ..
                } => Some((
                    namespace.clone(),
                    physical_name.clone(),
                    c.committed.as_ref().map(|v| v.table_uuid.clone()),
                )),
                ChildTarget::Table { .. } => None,
            })
            .collect();
        if state != OperationState::Committed {
            if kind == OperationKind::CreateTable {
                for (namespace, physical_name, table_uuid) in created {
                    self.reclaim.push(ReclaimItem::Table {
                        operation: id,
                        namespace,
                        physical_name,
                        table_uuid,
                    });
                }
            }
            if let Some(lease) = lease
                && !lease.prefixes.is_empty()
            {
                self.reclaim.push(ReclaimItem::Prefixes {
                    operation: id,
                    prefixes: lease.prefixes,
                });
            }
        }
        Ok(())
    }

    /// 公開する（§3.6.4、§3.6.5）。公開済みの版の組を進めることと、操作の確定の記録を同じ変更で行う。
    /// 再認可と期待する版の照合は呼び出し側が行う。
    pub fn publish(&mut self, id: OperationId, now: Timestamp) -> Result<()> {
        let op = self.op_mut(id)?;
        match op.state {
            OperationState::PublishPending | OperationState::PhysicallyChangedUnpublished => {}
            OperationState::Committed => return Ok(()),
            _ => {
                return Err(invalid_state(
                    "The operation is not waiting for publication.",
                ));
            }
        }
        let table = op.target_table.clone();
        let version = op.publish.clone();
        if let Some(expected) = table.as_deref().and_then(|t| self.published.get(t)) {
            let op = &self.operations[&id];
            if op.kind == OperationKind::SchemaChange
                && i64::from(expected.schema_id) != op.expected_version
            {
                return Err(Error::new(
                    ErrorCode::CatalogVersionChanged,
                    "The published version changed before the operation was published.",
                ));
            }
        }
        if let (Some(table), Some(version)) = (table, version) {
            self.published.insert(table, version);
        }
        let op = self.op_mut(id)?;
        op.state = OperationState::Committed;
        op.updated_at = now;
        self.decide(id, now)
    }

    /// 公開の時点の再認可や期待する版の照合に失敗した。既存のテーブルの列の変更なら「物理変更済み・未公開」
    /// にして隔離を続け、テーブルの作成なら「未公開で終了」にして作ったテーブルを回収の手順に渡す。
    pub fn abandon_publish(&mut self, id: OperationId, now: Timestamp) -> Result<OperationState> {
        let op = self.op_mut(id)?;
        if op.state != OperationState::PublishPending {
            return Err(invalid_state(
                "The operation is not waiting for publication.",
            ));
        }
        let state = match op.kind {
            OperationKind::SchemaChange => OperationState::PhysicallyChangedUnpublished,
            _ => OperationState::EndedUnpublished,
        };
        op.state = state;
        op.updated_at = now;
        if state.is_decided() {
            self.decide(id, now)?;
        }
        Ok(state)
    }

    /// 借用を解く。決着した操作だけ（結果不明の間は、期限を過ぎても解かない。§3.6.6）。
    pub fn release_lease(&mut self, id: OperationId, now: Timestamp) -> Result<()> {
        let op = self.op_mut(id)?;
        if !op.state.is_decided() {
            return Err(outcome_unknown(
                "The lease of an unsettled operation cannot be released.",
            ));
        }
        op.lease = None;
        op.updated_at = now;
        Ok(())
    }

    /// 回収してよいファイルか（§7.4）。借用中のプレフィックスにあるファイルと、決着していない操作が
    /// 対象にしているテーブルのファイルは回収しない。**期限切れは回収を再開する理由にしない**:
    /// 決着していない操作の借用は、期限を過ぎても保護を続ける。
    pub fn may_reclaim(&self, table_uuid: Option<&str>, path: &str, now: Timestamp) -> bool {
        for op in self.operations.values() {
            let decided = op.state.is_decided();
            // 決着していない操作が確定させた（または対象にしている）テーブルは、どの子要求のものでも回収しない
            // （複数のテーブルを作る操作では、`target_table` は最初のテーブルだけを指す）。
            if !decided
                && table_uuid.is_some()
                && (op.target_table.as_deref() == table_uuid
                    || op
                        .children
                        .iter()
                        .any(|c| c.committed.as_ref().map(|v| v.table_uuid.as_str()) == table_uuid))
            {
                return false;
            }
            if let Some(lease) = &op.lease {
                if !decided
                    && lease
                        .sources
                        .iter()
                        .any(|(uuid, _)| Some(uuid.as_str()) == table_uuid)
                {
                    return false;
                }
                let covers = lease.prefixes.iter().any(|p| path.starts_with(p.as_str()));
                if covers && (!decided || lease.expires_at > now) {
                    return false;
                }
            }
        }
        true
    }

    /// 再実行してよいか。決着していない操作は再実行しない（最初の実行の続きを完了させるか、結果不明のまま）。
    pub fn may_rerun(&self, id: OperationId) -> bool {
        self.operations
            .get(&id)
            .is_none_or(|op| op.state == OperationState::Running && op.children.is_empty())
    }

    /// 結果不明の操作を、立証済みの結果で決着させる（管理者の再照合の反映。§3.6.6）。
    /// 「不成立」の宣言は設けない。確定の証跡が見えた子要求だけを確定にできる。
    pub fn resolve_with_evidence(
        &mut self,
        id: OperationId,
        child: u32,
        version: CommittedVersion,
        now: Timestamp,
    ) -> Result<OperationState> {
        {
            let op = self.op_mut(id)?;
            if op.state == OperationState::Unknown {
                op.state = OperationState::Running;
            }
        }
        self.record_committed(id, child, version, now)?;
        self.settle(id, now)
    }

    /// 一覧に出す操作（§3.6.7）。未決着の操作は経過日数にかかわらず出し、決着した操作は決着から
    /// 一覧の表示期間だけ出す。本人の操作だけを返す（他人の操作は、一覧と同じ認可を通す）。
    pub fn list(&self, principal: &str, now: Timestamp) -> Vec<&Operation> {
        let window = self.config.list_days * MILLIS_PER_DAY;
        self.operations
            .values()
            .filter(|op| op.principal == principal)
            .filter(|op| match op.decided_at {
                None => true,
                Some(d) => millis(now) - millis(d) < window,
            })
            .collect()
    }

    /// 終わった操作の記録を消す（§3.6.7）。IDが新しい操作として受け付けられなくなり（IDの時刻が、受け付ける
    /// 最古の時刻より古い）、かつ決着から一覧の表示期間が過ぎた記録だけ。テーブルのプロパティの証跡の掃除を
    /// 終えていない操作の記録は残す。消した件数を返す。
    pub fn purge(&mut self, now: Timestamp) -> usize {
        self.advance(now);
        let window = self.config.list_days * MILLIS_PER_DAY;
        let oldest = self.oldest_accepted_millis;
        // UUIDv7 sorts by its leading 48-bit millisecond timestamp.
        if self
            .operations
            .first_key_value()
            .is_none_or(|(id, _)| (id.0 >> 80) as i64 >= oldest)
        {
            return 0;
        }
        let before = self.operations.len();
        self.operations.retain(|id, op| {
            let Some(decided) = op.decided_at else {
                return true;
            };
            let expired = operation_id_millis(*id).is_some_and(|t| t < oldest);
            let listed = millis(now) - millis(decided) < window;
            !(expired && !listed && !op.needs_evidence_cleanup())
        });
        before - self.operations.len()
    }

    /// 1つのテーブルから操作の証跡を消し終えたことを記録する。操作が確定させたすべてのテーブルで消し終えたら、
    /// 操作の掃除を終えたことにする（複数のテーブルを作る操作で、最初のテーブルだけで終えたことにしない）。
    pub fn mark_table_evidence_cleaned(&mut self, id: OperationId, table_uuid: &str) {
        let Some(op) = self.operations.get_mut(&id) else {
            return;
        };
        for c in op.children.iter_mut() {
            if c.committed
                .as_ref()
                .is_some_and(|v| v.table_uuid == table_uuid)
            {
                c.evidence_cleaned = true;
            }
        }
        let committed: Vec<&Child> = op
            .children
            .iter()
            .filter(|c| c.committed.is_some())
            .collect();
        let all = if committed.is_empty() {
            op.target_table.as_deref() == Some(table_uuid)
        } else {
            committed.iter().all(|c| c.evidence_cleaned)
        };
        if all {
            op.evidence_cleaned = true;
        }
    }

    /// 子要求を持たない操作（空のデータベース・スキーマのCLONE）を公開待ちにする。送るものがないので、
    /// 公開の時点の再認可だけで決着させる。
    pub fn ready_without_children(
        &mut self,
        id: OperationId,
        epoch: u32,
        now: Timestamp,
    ) -> Result<OperationState> {
        let op = self.op_epoch_mut(id, epoch)?;
        if op.state != OperationState::Running || !op.children.is_empty() {
            return Err(invalid_state(
                "Only a running operation without child requests can be published directly.",
            ));
        }
        op.state = OperationState::PublishPending;
        op.updated_at = now;
        // テーブルを作らないので、消す証跡もない（掃除を待たずに、保持の期間が過ぎれば記録を消せる）。
        op.evidence_cleaned = true;
        Ok(op.state)
    }

    /// 証跡の掃除を終えた操作を記録する（その後は、保持の期間が過ぎれば終端の記録を消してよい）。
    pub fn mark_evidence_cleaned(&mut self, ids: &[OperationId]) {
        for id in ids {
            if let Some(op) = self.operations.get_mut(id) {
                op.evidence_cleaned = true;
            }
        }
    }

    /// 確定した証跡を消してよいか（§3.6.3の掃除）。確定を永続化した操作の証跡だけ。
    pub fn evidence_removable(&self, id: OperationId) -> bool {
        self.operations
            .get(&id)
            .is_some_and(|op| op.state.is_decided())
    }
}

/// 終わった操作の小さな終端の記録（§3.6.7）。決着の後に残す内容だけを、固定の形で並べる。
/// 保存量の見積もり（計画05a）に、この大きさを使う。
pub fn encode_terminal_record(op: &Operation) -> Vec<u8> {
    let mut out = Vec::with_capacity(96);
    out.extend_from_slice(&op.id.0.to_be_bytes());
    out.extend_from_slice(&op.request_hash.to_be_bytes());
    let principal = op.principal.as_bytes();
    out.extend_from_slice(&(principal.len() as u16).to_be_bytes());
    out.extend_from_slice(principal);
    out.push(op.kind as u8);
    out.push(op.state as u8);
    out.extend_from_slice(&op.accepted_at.0.to_be_bytes());
    out.extend_from_slice(&op.decided_at.map_or(0, |t| t.0).to_be_bytes());
    // テーブルUUIDは16バイトで持つ（文字列から16進の桁だけを取る）。
    let mut uuid = [0u8; 16];
    if let Some(t) = &op.target_table {
        let hex: Vec<u8> = t.bytes().filter(u8::is_ascii_hexdigit).collect();
        for (i, pair) in hex.chunks(2).take(16).enumerate() {
            let v = pair.iter().fold(0u8, |acc, b| {
                acc * 16 + (*b as char).to_digit(16).unwrap_or(0) as u8
            });
            uuid[i] = v;
        }
    }
    out.extend_from_slice(&uuid);
    let result = op.result.as_deref().unwrap_or("").as_bytes();
    out.extend_from_slice(&(result.len() as u16).to_be_bytes());
    out.extend_from_slice(result);
    out.push(op.children.len() as u8);
    for c in &op.children {
        out.extend_from_slice(&c.id.to_be_bytes());
        out.push(c.state as u8);
        let (snapshot, schema) = c
            .committed
            .as_ref()
            .map_or((0, 0), |v| (v.snapshot_id.unwrap_or(0), v.schema_id));
        out.extend_from_slice(&snapshot.to_be_bytes());
        out.extend_from_slice(&schema.to_be_bytes());
    }
    out
}

/// テーブルの作成の公開の結果。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum CreatePublication {
    Published(crate::catalog::PublishOutcome),
    /// `IF NOT EXISTS` で、公開の時点で見える同名のものがあった（SQLとしては成功）。作った物理的なテーブルは
    /// 使わないので、操作を「未公開で終了」にして回収の手順に渡す。
    Existing(ObjectId),
    /// 再認可や名前の照合に失敗し、公開をあきらめた（未公開で終了）。作ったオブジェクトのIDを返す。
    Abandoned(Vec<ObjectId>),
}

/// テーブルの作成を公開する。カタログでの公開と、台帳での操作の確定を、同じ変更として行う
/// （Account DOの同じトランザクション。公開済みのテーブルを、未公開の残骸として回収しないため。§3.6.4）。
/// 公開の時点の再認可に失敗したら、カタログの公開前のオブジェクトを捨て、操作を「未公開で終了」にして、
/// 作ったテーブルを回収の手順に渡す。
pub fn publish_create(
    catalog: &mut crate::catalog::Catalog,
    ledger: &mut Ledger,
    op: OperationId,
    now: Timestamp,
) -> Result<CreatePublication> {
    match ledger.operation(op) {
        Some(o) if o.kind == OperationKind::CreateTable => {}
        _ => return Err(invalid_state("The operation is not a table creation.")),
    }
    let mut published = ledger.clone();
    published.publish(op, now)?;
    match catalog.publish(op, now) {
        Ok(crate::catalog::PublishOutcome::Existing(existing)) => {
            // カタログは公開前のオブジェクトをすでに捨てた。物理的なテーブルだけを回収の手順に渡す。
            let mut abandoned = ledger.clone();
            abandoned.abandon_publish(op, now)?;
            *ledger = abandoned;
            Ok(CreatePublication::Existing(existing))
        }
        Ok(outcome) => {
            *ledger = published;
            Ok(CreatePublication::Published(outcome))
        }
        Err(_) => {
            let mut abandoned = ledger.clone();
            abandoned.abandon_publish(op, now)?;
            let ids = catalog.abandon(op)?;
            *ledger = abandoned;
            Ok(CreatePublication::Abandoned(ids))
        }
    }
}
