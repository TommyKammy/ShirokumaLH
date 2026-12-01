//! TPC-Hの測定で共有する道具（`tpch.rs` と `tpch_replay.rs`）。結果の比べ方は計画06cのローカルの記録のとおり。
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use datafusion::arrow::array::RecordBatch;
use datafusion::arrow::util::display::array_value_to_string;

pub fn queries_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/tpch/queries")
}

/// 結果の行（各セルを文字列にしたもの）。
pub fn rows_of(batches: &[RecordBatch]) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for b in batches {
        for i in 0..b.num_rows() {
            out.push(
                (0..b.num_columns())
                    .map(|c| {
                        let a = b.column(c);
                        if a.is_null(i) {
                            String::new()
                        } else {
                            array_value_to_string(a, i).unwrap()
                        }
                    })
                    .collect(),
            );
        }
    }
    out
}

/// 参照のCSV（DuckDBの出力。引用符は値にカンマを含むときだけ）。
pub fn read_csv(path: &Path) -> Vec<Vec<String>> {
    let text = std::fs::read_to_string(path).unwrap();
    text.lines()
        .map(|line| {
            let mut cells = Vec::new();
            let mut cur = String::new();
            let mut quoted = false;
            let mut chars = line.chars().peekable();
            while let Some(ch) = chars.next() {
                match ch {
                    '"' if quoted && chars.peek() == Some(&'"') => {
                        cur.push('"');
                        chars.next();
                    }
                    '"' => quoted = !quoted,
                    ',' if !quoted => cells.push(std::mem::take(&mut cur)),
                    _ => cur.push(ch),
                }
            }
            cells.push(cur);
            cells
        })
        .collect()
}

/// 2つのセルが一致するか。数値は、TPC-Hの答え合わせと同じく、1セント（0.01）または相対1e-9の誤差を許す。
pub fn same_cell(got: &str, want: &str) -> bool {
    if got.trim() == want.trim() {
        return true;
    }
    match (got.trim().parse::<f64>(), want.trim().parse::<f64>()) {
        (Ok(a), Ok(b)) => (a - b).abs() <= 0.01_f64.max(1e-9 * b.abs()),
        _ => false,
    }
}

pub fn same_rows(got: &[Vec<String>], want: &[Vec<String>]) -> Result<(), String> {
    if got.len() != want.len() {
        return Err(format!("{} rows, expected {}", got.len(), want.len()));
    }
    for (i, (g, w)) in got.iter().zip(want).enumerate() {
        if g.len() != w.len() || !g.iter().zip(w).all(|(a, b)| same_cell(a, b)) {
            return Err(format!("row {i}: got {g:?}, expected {w:?}"));
        }
    }
    Ok(())
}
