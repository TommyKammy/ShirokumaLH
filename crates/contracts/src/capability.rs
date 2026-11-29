//! 文の必要な能力と振り分け先（仕様書 §9）。
//!
//! 能力は「読取」「書込」「管理」「外部送信」の組み合わせ。実行時は、ロールの権限に加えて、
//! トークンのスコープ（MCP・CLI）が文の必要な能力をすべて含むかで判定する（計画08）。

use alloc::vec::Vec;
use core::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// 能力。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// データやメタデータを読む。
    Read,
    /// データを変える（`INSERT`・`UPDATE`・`DELETE`・`NEXTVAL` など）。
    Write,
    /// オブジェクト・権限・ウェアハウス・ほかの人のクエリを管理する（DDL・DCL・`SYSTEM$CANCEL_QUERY` など）。
    Admin,
    /// データを外部へ送る（AIの関数、外部ステージへの書き出しなど）。
    Egress,
}

impl Capability {
    pub const ALL: [Capability; 4] = [
        Capability::Read,
        Capability::Write,
        Capability::Admin,
        Capability::Egress,
    ];

    const fn bit(self) -> u8 {
        match self {
            Capability::Read => 1,
            Capability::Write => 2,
            Capability::Admin => 4,
            Capability::Egress => 8,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Capability::Read => "read",
            Capability::Write => "write",
            Capability::Admin => "admin",
            Capability::Egress => "egress",
        }
    }
}

/// 能力の集合。JSONでは能力の名前の配列（例: `["read","write"]`）。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Capabilities(u8);

impl Capabilities {
    /// 能力を何も要しない（`COMMIT` など）。
    pub const NONE: Capabilities = Capabilities(0);
    pub const READ: Capabilities = Capabilities(1);
    pub const WRITE: Capabilities = Capabilities(2);
    pub const ADMIN: Capabilities = Capabilities(4);
    pub const EGRESS: Capabilities = Capabilities(8);

    pub const fn of(c: Capability) -> Capabilities {
        Capabilities(c.bit())
    }

    pub const fn union(self, other: Capabilities) -> Capabilities {
        Capabilities(self.0 | other.0)
    }

    pub fn insert(&mut self, other: Capabilities) {
        self.0 |= other.0;
    }

    pub const fn contains(self, c: Capability) -> bool {
        self.0 & c.bit() != 0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// `self` のすべてを `allowed` が含むか。
    pub const fn is_subset_of(self, allowed: Capabilities) -> bool {
        self.0 & !allowed.0 == 0
    }

    /// `allowed` に含まれない能力。
    pub const fn missing(self, allowed: Capabilities) -> Capabilities {
        Capabilities(self.0 & !allowed.0)
    }

    pub fn iter(self) -> impl Iterator<Item = Capability> {
        Capability::ALL
            .into_iter()
            .filter(move |c| self.contains(*c))
    }

    pub fn to_vec(self) -> Vec<Capability> {
        self.iter().collect()
    }
}

impl FromIterator<Capability> for Capabilities {
    fn from_iter<I: IntoIterator<Item = Capability>>(iter: I) -> Self {
        let mut out = Capabilities::NONE;
        for c in iter {
            out.insert(Capabilities::of(c));
        }
        out
    }
}

impl fmt::Debug for Capabilities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

impl fmt::Display for Capabilities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return f.write_str("none");
        }
        for (i, c) in self.iter().enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            f.write_str(c.as_str())?;
        }
        Ok(())
    }
}

impl Serialize for Capabilities {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.iter())
    }
}

impl<'de> Deserialize<'de> for Capabilities {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let list = Vec::<Capability>::deserialize(d)?;
        Ok(list.into_iter().collect())
    }
}

/// 振り分け先（仕様書 §9「振り分け」）。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    /// 制御プレーンで処理し、ウェアハウスを起こさない。
    Control,
    /// ウェアハウスで実行する。
    Warehouse,
}

impl Route {
    pub const fn as_str(self) -> &'static str {
        match self {
            Route::Control => "control",
            Route::Warehouse => "warehouse",
        }
    }
}
