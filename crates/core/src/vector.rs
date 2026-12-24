//! `VECTOR(FLOAT, n)` の型と値の検査（仕様書 §9.14.2、§10.1）。
//!
//! 2-20 では型と検証だけを置く。演算の実行は 2-23 で扱う。

use alloc::format;
use alloc::vec::Vec;

use crate::error::{Error, ErrorCode, Result};

/// `VECTOR` の最大次元（仕様書 §10.1）。
pub const VECTOR_MAX_DIMENSION: u32 = 4096;
/// `VECTOR` の最小次元。
pub const VECTOR_MIN_DIMENSION: u32 = 1;
/// 初版が受け付ける要素型。
pub const VECTOR_ELEMENT_TYPE: &str = "FLOAT";

fn mismatch(message: impl Into<alloc::string::String>) -> Error {
    Error::new(ErrorCode::VectorDimensionMismatch, message)
}

/// `VECTOR(FLOAT, n)` の論理型。次元は 1〜4096。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct VectorType {
    dimension: u32,
}

impl VectorType {
    /// 次元を検査して型を作る。
    pub fn new(dimension: u32) -> Result<Self> {
        if !(VECTOR_MIN_DIMENSION..=VECTOR_MAX_DIMENSION).contains(&dimension) {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                format!(
                    "VECTOR dimension must be between {VECTOR_MIN_DIMENSION} and {VECTOR_MAX_DIMENSION}."
                ),
            ));
        }
        Ok(VectorType { dimension })
    }

    pub const fn dimension(self) -> u32 {
        self.dimension
    }

    /// 値の長さと、すべての要素が有限の単精度値であることを検査する。
    pub fn validate(self, values: &[f32]) -> Result<()> {
        if values.len() != self.dimension as usize {
            return Err(mismatch(format!(
                "VECTOR(FLOAT, {}) expects {} elements, got {}.",
                self.dimension,
                self.dimension,
                values.len()
            )));
        }
        validate_finite(values)
    }
}

/// 有限の単精度値だけかを確かめる。NULL は型で表せない。
pub fn validate_finite(values: &[f32]) -> Result<()> {
    if values.iter().any(|v| !v.is_finite()) {
        return Err(Error::new(
            ErrorCode::InvalidValueForType,
            "VECTOR elements must be finite FLOAT values; NULL is not allowed.",
        ));
    }
    Ok(())
}

/// 検査済みの `VECTOR(FLOAT, n)` の値。
#[derive(Clone, PartialEq, Debug)]
pub struct Vector {
    dimension: u32,
    values: Vec<f32>,
}

impl Vector {
    /// 次元と値を検査して作る。
    pub fn new(dimension: u32, values: Vec<f32>) -> Result<Self> {
        VectorType::new(dimension)?.validate(&values)?;
        Ok(Vector { dimension, values })
    }

    pub const fn dimension(&self) -> u32 {
        self.dimension
    }

    pub fn values(&self) -> &[f32] {
        &self.values
    }
}

/// 仕様書 §9.14.2 のベクトル関数の識別子。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum VectorFunction {
    CosineSimilarity,
    L2Distance,
    InnerProduct,
}

impl VectorFunction {
    pub const ALL: &'static [VectorFunction] = &[
        VectorFunction::CosineSimilarity,
        VectorFunction::L2Distance,
        VectorFunction::InnerProduct,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            VectorFunction::CosineSimilarity => "VECTOR_COSINE_SIMILARITY",
            VectorFunction::L2Distance => "VECTOR_L2_DISTANCE",
            VectorFunction::InnerProduct => "VECTOR_INNER_PRODUCT",
        }
    }

    pub fn from_name(name: &str) -> Option<VectorFunction> {
        VectorFunction::ALL
            .iter()
            .copied()
            .find(|f| f.name().eq_ignore_ascii_case(name))
    }

    pub const fn arity(self) -> usize {
        2
    }
}
