//! 権限の一覧（仕様書 §4.2）。

use crate::kind::ObjectKind;

/// 権限。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Privilege {
    Ownership,
    Usage,
    Operate,
    Modify,
    Monitor,
    Select,
    Insert,
    Update,
    Delete,
    Truncate,
    References,
    Read,
    Write,
    Apply,
    // アカウントの権限
    CreateUser,
    CreateRole,
    CreateWarehouse,
    CreateDatabase,
    ManageGrants,
    ApplyMaskingPolicy,
    ApplyRowAccessPolicy,
    ApplyTag,
    ExecuteTask,
    MonitorExecution,
    MonitorUsage,
    // データベース・スキーマの作成の権限
    CreateSchema,
    CreateTable,
    CreateView,
    CreateStage,
    CreateFileFormat,
    CreateSequence,
    CreateFunction,
    CreateMaskingPolicy,
    CreateRowAccessPolicy,
    CreateTag,
    CreateStream,
    CreateTask,
    CreatePipe,
    CreateAiModel,
    CreateMlModel,
}

use Privilege as P;

const ACCOUNT: &[Privilege] = &[
    P::CreateUser,
    P::CreateRole,
    P::CreateWarehouse,
    P::CreateDatabase,
    P::ManageGrants,
    P::ApplyMaskingPolicy,
    P::ApplyRowAccessPolicy,
    P::ApplyTag,
    P::ExecuteTask,
    P::MonitorExecution,
    P::MonitorUsage,
    P::CreateAiModel,
];
const USER: &[Privilege] = &[P::Ownership, P::Monitor];
const ROLE: &[Privilege] = &[P::Ownership, P::Usage];
const WAREHOUSE: &[Privilege] = &[P::Ownership, P::Usage, P::Operate, P::Modify, P::Monitor];
const DATABASE: &[Privilege] = &[
    P::Ownership,
    P::Usage,
    P::CreateSchema,
    P::Modify,
    P::Monitor,
];
const SCHEMA: &[Privilege] = &[
    P::Ownership,
    P::Usage,
    P::Modify,
    P::Monitor,
    P::CreateTable,
    P::CreateView,
    P::CreateStage,
    P::CreateFileFormat,
    P::CreateSequence,
    P::CreateFunction,
    P::CreateMaskingPolicy,
    P::CreateRowAccessPolicy,
    P::CreateTag,
    P::CreateStream,
    P::CreateTask,
    P::CreatePipe,
    P::CreateMlModel,
];
const TABLE: &[Privilege] = &[
    P::Ownership,
    P::Select,
    P::Insert,
    P::Update,
    P::Delete,
    P::Truncate,
    P::References,
];
const VIEW: &[Privilege] = &[P::Ownership, P::Select, P::References];
const INTERNAL_STAGE: &[Privilege] = &[P::Ownership, P::Read, P::Write];
const EXTERNAL_STAGE: &[Privilege] = &[P::Ownership, P::Usage];
const USAGE_ONLY: &[Privilege] = &[P::Ownership, P::Usage];
const APPLY_ONLY: &[Privilege] = &[P::Ownership, P::Apply];
const STREAM: &[Privilege] = &[P::Ownership, P::Select];
const TASK: &[Privilege] = &[P::Ownership, P::Operate, P::Monitor];
const PIPE: &[Privilege] = &[P::Ownership, P::Operate, P::Monitor];
const INTEGRATION: &[Privilege] = &[P::Ownership, P::Usage];
const RESOURCE_MONITOR: &[Privilege] = &[P::Ownership, P::Monitor, P::Modify];

impl Privilege {
    pub const ALL: &'static [Privilege] = &[
        P::Ownership,
        P::Usage,
        P::Operate,
        P::Modify,
        P::Monitor,
        P::Select,
        P::Insert,
        P::Update,
        P::Delete,
        P::Truncate,
        P::References,
        P::Read,
        P::Write,
        P::Apply,
        P::CreateUser,
        P::CreateRole,
        P::CreateWarehouse,
        P::CreateDatabase,
        P::ManageGrants,
        P::ApplyMaskingPolicy,
        P::ApplyRowAccessPolicy,
        P::ApplyTag,
        P::ExecuteTask,
        P::MonitorExecution,
        P::MonitorUsage,
        P::CreateSchema,
        P::CreateTable,
        P::CreateView,
        P::CreateStage,
        P::CreateFileFormat,
        P::CreateSequence,
        P::CreateFunction,
        P::CreateMaskingPolicy,
        P::CreateRowAccessPolicy,
        P::CreateTag,
        P::CreateStream,
        P::CreateTask,
        P::CreatePipe,
        P::CreateAiModel,
        P::CreateMlModel,
    ];

    /// 順序の最小と最大（範囲の検索に使う）。
    pub const FIRST: Privilege = P::Ownership;
    pub const LAST: Privilege = P::CreateMlModel;

    pub const fn name(self) -> &'static str {
        match self {
            P::Ownership => "OWNERSHIP",
            P::Usage => "USAGE",
            P::Operate => "OPERATE",
            P::Modify => "MODIFY",
            P::Monitor => "MONITOR",
            P::Select => "SELECT",
            P::Insert => "INSERT",
            P::Update => "UPDATE",
            P::Delete => "DELETE",
            P::Truncate => "TRUNCATE",
            P::References => "REFERENCES",
            P::Read => "READ",
            P::Write => "WRITE",
            P::Apply => "APPLY",
            P::CreateUser => "CREATE USER",
            P::CreateRole => "CREATE ROLE",
            P::CreateWarehouse => "CREATE WAREHOUSE",
            P::CreateDatabase => "CREATE DATABASE",
            P::ManageGrants => "MANAGE GRANTS",
            P::ApplyMaskingPolicy => "APPLY MASKING POLICY",
            P::ApplyRowAccessPolicy => "APPLY ROW ACCESS POLICY",
            P::ApplyTag => "APPLY TAG",
            P::ExecuteTask => "EXECUTE TASK",
            P::MonitorExecution => "MONITOR EXECUTION",
            P::MonitorUsage => "MONITOR USAGE",
            P::CreateSchema => "CREATE SCHEMA",
            P::CreateTable => "CREATE TABLE",
            P::CreateView => "CREATE VIEW",
            P::CreateStage => "CREATE STAGE",
            P::CreateFileFormat => "CREATE FILE FORMAT",
            P::CreateSequence => "CREATE SEQUENCE",
            P::CreateFunction => "CREATE FUNCTION",
            P::CreateMaskingPolicy => "CREATE MASKING POLICY",
            P::CreateRowAccessPolicy => "CREATE ROW ACCESS POLICY",
            P::CreateTag => "CREATE TAG",
            P::CreateStream => "CREATE STREAM",
            P::CreateTask => "CREATE TASK",
            P::CreatePipe => "CREATE PIPE",
            P::CreateAiModel => "CREATE AI MODEL",
            P::CreateMlModel => "CREATE ML MODEL",
        }
    }

    /// 名前から権限を引く。大文字・小文字と、語の間の空白の数を区別しない。
    pub fn from_name(name: &str) -> Option<Privilege> {
        Privilege::ALL.iter().copied().find(|p| {
            let mut expected = p.name().split(' ');
            let mut given = name.split_whitespace();
            loop {
                match (expected.next(), given.next()) {
                    (None, None) => return true,
                    (Some(e), Some(g)) if e.eq_ignore_ascii_case(g) => {}
                    _ => return false,
                }
            }
        })
    }
}

/// アカウントに付けられる権限。
pub fn account_privileges() -> &'static [Privilege] {
    ACCOUNT
}

/// オブジェクトに付けられる権限（`OWNERSHIP` を含む）。ステージは内部と外部で違う。
pub fn object_privileges(kind: ObjectKind, external_stage: bool) -> &'static [Privilege] {
    match kind {
        ObjectKind::User => USER,
        ObjectKind::Role => ROLE,
        ObjectKind::Warehouse => WAREHOUSE,
        ObjectKind::ResourceMonitor => RESOURCE_MONITOR,
        ObjectKind::Database => DATABASE,
        ObjectKind::Schema => SCHEMA,
        ObjectKind::Table => TABLE,
        ObjectKind::View => VIEW,
        ObjectKind::Stage => {
            if external_stage {
                EXTERNAL_STAGE
            } else {
                INTERNAL_STAGE
            }
        }
        ObjectKind::FileFormat | ObjectKind::Sequence | ObjectKind::Function => USAGE_ONLY,
        ObjectKind::MaskingPolicy | ObjectKind::RowAccessPolicy | ObjectKind::Tag => APPLY_ONLY,
        ObjectKind::Stream => STREAM,
        ObjectKind::Task => TASK,
        ObjectKind::Pipe => PIPE,
        ObjectKind::StorageIntegration => INTEGRATION,
        ObjectKind::AiModel | ObjectKind::MlModel => USAGE_ONLY,
    }
}

/// CLONEで子オブジェクトを複製するために必要な「読む」権限（仕様書 §4.3の14）。
pub fn read_privilege(kind: ObjectKind, external_stage: bool) -> Privilege {
    match kind {
        ObjectKind::Table | ObjectKind::View | ObjectKind::Stream => P::Select,
        ObjectKind::Stage if !external_stage => P::Read,
        ObjectKind::Task | ObjectKind::User | ObjectKind::ResourceMonitor | ObjectKind::Pipe => {
            P::Monitor
        }
        ObjectKind::AiModel | ObjectKind::MlModel => P::Usage,
        ObjectKind::MaskingPolicy | ObjectKind::RowAccessPolicy | ObjectKind::Tag => P::Apply,
        _ => P::Usage,
    }
}
