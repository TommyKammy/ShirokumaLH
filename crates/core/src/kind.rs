//! オブジェクトの種類（仕様書 §3.1）。

use crate::privilege::Privilege;

/// オブジェクトの種類。アカウントはオブジェクトではなく、権限の対象としてだけ現れる。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum ObjectKind {
    User,
    Role,
    Warehouse,
    ResourceMonitor,
    Database,
    Schema,
    Table,
    View,
    Stage,
    FileFormat,
    Sequence,
    Function,
    MaskingPolicy,
    RowAccessPolicy,
    Tag,
    Stream,
    Task,
    StorageIntegration,
    Pipe,
    AiModel,
    MlModel,
}

/// オブジェクトが属する場所。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scope {
    /// アカウント直下（ユーザー、ロール、ウェアハウス、Resource Monitor、データベース）。
    Account,
    /// データベースの中（スキーマ）。
    Database,
    /// スキーマの中。
    Schema,
}

/// 名前の空間。同じ空間・同じ親の中で、名前は一意。テーブルとビューは同じ空間を共有する。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Namespace {
    Users,
    Roles,
    Warehouses,
    ResourceMonitors,
    Databases,
    Schemas,
    Relations,
    Stages,
    FileFormats,
    Sequences,
    Functions,
    MaskingPolicies,
    RowAccessPolicies,
    Tags,
    Streams,
    Tasks,
    Integrations,
    Pipes,
    AiModels,
    MlModels,
}

/// 機能を提供する段階（仕様書 §9）。コアは段階にかかわらずすべての種類を持つ（仕様書 §1の2）。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum StageLevel {
    Stage0,
    Stage1A,
    Stage1B,
    Stage2,
}

impl ObjectKind {
    pub const ALL: &'static [ObjectKind] = &[
        ObjectKind::User,
        ObjectKind::Role,
        ObjectKind::Warehouse,
        ObjectKind::ResourceMonitor,
        ObjectKind::Database,
        ObjectKind::Schema,
        ObjectKind::Table,
        ObjectKind::View,
        ObjectKind::Stage,
        ObjectKind::FileFormat,
        ObjectKind::Sequence,
        ObjectKind::Function,
        ObjectKind::MaskingPolicy,
        ObjectKind::RowAccessPolicy,
        ObjectKind::Tag,
        ObjectKind::Stream,
        ObjectKind::Task,
        ObjectKind::StorageIntegration,
        ObjectKind::Pipe,
        ObjectKind::AiModel,
        ObjectKind::MlModel,
    ];

    pub const fn scope(self) -> Scope {
        match self {
            ObjectKind::User
            | ObjectKind::Role
            | ObjectKind::Warehouse
            | ObjectKind::ResourceMonitor
            | ObjectKind::Database
            | ObjectKind::StorageIntegration
            | ObjectKind::AiModel => Scope::Account,
            ObjectKind::Schema => Scope::Database,
            _ => Scope::Schema,
        }
    }

    pub const fn namespace(self) -> Namespace {
        match self {
            ObjectKind::User => Namespace::Users,
            ObjectKind::Role => Namespace::Roles,
            ObjectKind::Warehouse => Namespace::Warehouses,
            ObjectKind::ResourceMonitor => Namespace::ResourceMonitors,
            ObjectKind::Database => Namespace::Databases,
            ObjectKind::Schema => Namespace::Schemas,
            ObjectKind::Table | ObjectKind::View => Namespace::Relations,
            ObjectKind::Stage => Namespace::Stages,
            ObjectKind::FileFormat => Namespace::FileFormats,
            ObjectKind::Sequence => Namespace::Sequences,
            ObjectKind::Function => Namespace::Functions,
            ObjectKind::MaskingPolicy => Namespace::MaskingPolicies,
            ObjectKind::RowAccessPolicy => Namespace::RowAccessPolicies,
            ObjectKind::Tag => Namespace::Tags,
            ObjectKind::Stream => Namespace::Streams,
            ObjectKind::Task => Namespace::Tasks,
            ObjectKind::StorageIntegration => Namespace::Integrations,
            ObjectKind::Pipe => Namespace::Pipes,
            ObjectKind::AiModel => Namespace::AiModels,
            ObjectKind::MlModel => Namespace::MlModels,
        }
    }

    /// `DROP` の後も保持期間のあいだ残り、`UNDROP` で戻せるか（仕様書 §7.3）。
    pub const fn retained_on_drop(self) -> bool {
        matches!(
            self,
            ObjectKind::Database | ObjectKind::Schema | ObjectKind::Table
        )
    }

    /// ポリシーか。
    pub const fn is_policy(self) -> bool {
        matches!(
            self,
            ObjectKind::MaskingPolicy | ObjectKind::RowAccessPolicy
        )
    }

    /// SQLの中での種類の名前。
    pub const fn keyword(self) -> &'static str {
        match self {
            ObjectKind::User => "USER",
            ObjectKind::Role => "ROLE",
            ObjectKind::Warehouse => "WAREHOUSE",
            ObjectKind::ResourceMonitor => "RESOURCE MONITOR",
            ObjectKind::Database => "DATABASE",
            ObjectKind::Schema => "SCHEMA",
            ObjectKind::Table => "TABLE",
            ObjectKind::View => "VIEW",
            ObjectKind::Stage => "STAGE",
            ObjectKind::FileFormat => "FILE FORMAT",
            ObjectKind::Sequence => "SEQUENCE",
            ObjectKind::Function => "FUNCTION",
            ObjectKind::MaskingPolicy => "MASKING POLICY",
            ObjectKind::RowAccessPolicy => "ROW ACCESS POLICY",
            ObjectKind::Tag => "TAG",
            ObjectKind::Stream => "STREAM",
            ObjectKind::Task => "TASK",
            ObjectKind::StorageIntegration => "INTEGRATION",
            ObjectKind::Pipe => "PIPE",
            ObjectKind::AiModel => "AI MODEL",
            ObjectKind::MlModel => "ML MODEL",
        }
    }

    /// 作成に必要な権限（アカウントか、親のデータベース・スキーマに付く）。
    /// Resource Monitorは `ACCOUNTADMIN` だけが作れるので `None`。
    pub const fn create_privilege(self) -> Option<Privilege> {
        match self {
            ObjectKind::User => Some(Privilege::CreateUser),
            ObjectKind::Role => Some(Privilege::CreateRole),
            ObjectKind::Warehouse => Some(Privilege::CreateWarehouse),
            ObjectKind::ResourceMonitor => None,
            ObjectKind::Database => Some(Privilege::CreateDatabase),
            ObjectKind::Schema => Some(Privilege::CreateSchema),
            ObjectKind::Table => Some(Privilege::CreateTable),
            ObjectKind::View => Some(Privilege::CreateView),
            ObjectKind::Stage => Some(Privilege::CreateStage),
            ObjectKind::FileFormat => Some(Privilege::CreateFileFormat),
            ObjectKind::Sequence => Some(Privilege::CreateSequence),
            ObjectKind::Function => Some(Privilege::CreateFunction),
            ObjectKind::MaskingPolicy => Some(Privilege::CreateMaskingPolicy),
            ObjectKind::RowAccessPolicy => Some(Privilege::CreateRowAccessPolicy),
            ObjectKind::Tag => Some(Privilege::CreateTag),
            ObjectKind::Stream => Some(Privilege::CreateStream),
            ObjectKind::Task => Some(Privilege::CreateTask),
            ObjectKind::StorageIntegration => None,
            ObjectKind::Pipe => Some(Privilege::CreatePipe),
            ObjectKind::AiModel => Some(Privilege::CreateAiModel),
            ObjectKind::MlModel => Some(Privilege::CreateMlModel),
        }
    }

    /// 文を提供する段階（作成の文の段階。仕様書 §9）。
    pub const fn introduced_in(self) -> StageLevel {
        match self {
            ObjectKind::Role
            | ObjectKind::Warehouse
            | ObjectKind::Database
            | ObjectKind::Schema
            | ObjectKind::Table
            | ObjectKind::View
            | ObjectKind::MaskingPolicy
            | ObjectKind::RowAccessPolicy => StageLevel::Stage0,
            ObjectKind::User => StageLevel::Stage1A,
            ObjectKind::Stage
            | ObjectKind::FileFormat
            | ObjectKind::Sequence
            | ObjectKind::Function => StageLevel::Stage1B,
            ObjectKind::ResourceMonitor
            | ObjectKind::Tag
            | ObjectKind::Stream
            | ObjectKind::Task
            | ObjectKind::StorageIntegration
            | ObjectKind::Pipe
            | ObjectKind::AiModel
            | ObjectKind::MlModel => StageLevel::Stage2,
        }
    }
}
