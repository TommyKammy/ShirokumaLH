# 02 コアの権限判定の時間

| 項目 | 内容 |
|---|---|
| 計画 | 段階0の計画02（受け入れ条件「1回の判定時間を記録する」） |
| 日時 | 2026-11-29 |
| 版 | ShirokumaLHのブランチ `feat/stage0-02-core-domain`、rustc 1.97.1、wasmtime 51.0.0 |
| 環境 | ローカル。Apple M3 Ultra。ネイティブは `aarch64-apple-darwin`、wasmは `wasm32-wasip1` をwasmtimeで実行（どちらも `--release`） |
| 条件 | 共通の条件の「繰り返し」は使わず、1つの値を2万回（暖機2千回）実行した平均 |

## 測定したもの

`crates/core/tests/decision_timing.rs`（通常のテストでは実行しない）。

- カタログ: 1,038個のオブジェクト（10スキーマ×100テーブルなど）、2,022件の権限の付与。
- ロール: 20段の継承の鎖。判定する主体は鎖の最上位のロールを主ロールにし、最下位のロールに付いた `USAGE` と途中のロールに付いた `SELECT` を通って許可される。

```bash
cargo test -p shirokuma-core --release --test decision_timing -- --ignored --nocapture
cargo test -p shirokuma-core --release --target wasm32-wasip1 --test decision_timing -- --ignored --nocapture
```

## 結果

| 処理 | ネイティブ | wasm（wasmtime） |
|---|---:|---:|
| `check_privilege`（文ごとに有効なロールの集合を作り直す。許可） | 2.32 µs | 3.08 µs |
| `check_privilege`（同。拒否） | 1.12 µs | 1.34 µs |
| `check_privilege_with`（有効なロールの集合を使い回す。許可） | 0.39 µs | 0.55 µs |
| `role_set`（セッションから有効なロールの集合を作る） | 1.84 µs | 2.56 µs |
| 名前の解決＋判定（`DB.S9.T99` を引いて `SELECT` を判定） | 4.90 µs | 6.35 µs |
| 1回の変更（`GRANT` か `REVOKE`。カタログ全体を複製して適用） | 218.67 µs | 260.77 µs |

## 分かったこと

- 判定は1回数µsで、ネイティブとwasmの差は1.3〜1.4倍。計画07の目標（認可が加えるp95 ≤ 10 ms）に対して、コアの判定そのものは無視できる大きさ。計画07では、Account DOとの往復と版の照合の時間が支配的になる見込み。
- 有効なロールの集合を作る時間が判定の大半を占める。1つの文で何度も判定する場合は、文の開始時に作った集合を使い回す（`check_privilege_with`）。
- 変更は、途中でエラーになれば何も変えないように、作業用の複製に対して行う。そのため、1回の変更の時間はカタログの大きさに比例する（1,000オブジェクトで約0.2 ms）。Account DOの永続化を入れる計画07で、カタログが大きくなったときの時間を測り、必要なら複製をやめて変更の記録と巻き戻しに置き換える。
- ローカルの値なので、合否には使わない（[測定条件](README.md)）。
