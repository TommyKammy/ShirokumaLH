//! ID・時刻・外部ID（仕様書 §3.5、§4.1）。
//!
//! IDと時刻はコアの外で生成して渡す（ADR-0001 §3）。コアは比較と保存だけを行う。

use alloc::string::String;

/// オブジェクトの不変のID。改名・`SWAP WITH`・`UNDROP` では変わらず、`CLONE` で新しく作る。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ObjectId(pub u128);

impl ObjectId {
    pub const MIN: ObjectId = ObjectId(0);
    pub const MAX: ObjectId = ObjectId(u128::MAX);
}

/// 操作ID（仕様書 §3.6.1）。クライアントが生成するUUIDv7。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct OperationId(pub u128);

/// 登録待ちのID（仕様書 §4.1）。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct RegistrationId(pub u128);

/// UTCのマイクロ秒。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Timestamp(pub i64);

impl Timestamp {
    pub const MICROS_PER_SECOND: i64 = 1_000_000;
    pub const MICROS_PER_DAY: i64 = 86_400 * Self::MICROS_PER_SECOND;

    pub const fn plus_days(self, days: i64) -> Timestamp {
        Timestamp(
            self.0
                .saturating_add(days.saturating_mul(Self::MICROS_PER_DAY)),
        )
    }

    pub const fn plus_seconds(self, seconds: i64) -> Timestamp {
        Timestamp(
            self.0
                .saturating_add(seconds.saturating_mul(Self::MICROS_PER_SECOND)),
        )
    }

    pub const fn saturating_add(self, micros: i64) -> Timestamp {
        Timestamp(self.0.saturating_add(micros))
    }
}

/// IDプロバイダが発行する検証済みの `(iss, sub)` の組。組に一意の制約を掛ける（仕様書 §4.1）。
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ExternalId {
    pub issuer: String,
    pub subject: String,
}

impl ExternalId {
    pub fn new(issuer: impl Into<String>, subject: impl Into<String>) -> Self {
        ExternalId {
            issuer: issuer.into(),
            subject: subject.into(),
        }
    }
}

/// 新しいオブジェクトIDを外から受け取るためのポート。CLONEのように、作るIDの数が文の中で決まる場合に使う。
pub trait IdAllocator {
    fn allocate(&mut self) -> ObjectId;
}
