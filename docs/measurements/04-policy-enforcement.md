# 04 エンジン内のポリシー強制

| 項目 | 内容 |
|---|---|
| 計画 | 段階0の計画04 |
| 日時 | 2026-11-29 |
| 版 | ブランチ `feat/stage0-04-policy-enforcement`。DataFusion 54.2.0、iceberg-rust 0.11.0 |
| 環境 | ローカル。契約テストはメモリ上の表（`crates/engine/tests/policy.rs`）、Icebergの表での確認は `deploy/native/compose.yaml`（`crates/engine/tests/catalog.rs`） |

## 受け入れ条件

すべて合格。

| 条件 | 結果 | テスト（`crates/engine/tests/`） |
|---|---|---|
| ビュー・secure view・CTE・サブクエリ経由の迂回が拒否またはマスクされる | 合格。どの経路でも見える行とマスク後の値だけ。生の表とマッピングテーブルは利用者のSQLから名前で読めない | `policy.rs` の `views_ctes_and_subqueries_cannot_bypass_policies` |
| マスク列への `WHERE`／`GROUP BY` がマスク後の値に対して評価される | 合格（結合の条件も同じ） | `where_and_group_by_on_masked_columns_see_masked_values` |
| ゼロ除算とキャストエラーによる推測ができない | 合格。見えない行とマスク前の値では、利用者の式を評価しない | `errors_cannot_be_used_to_probe_hidden_rows` |
| Optimizer通過後のプランで、押し下げられた条件が生のマスク列を参照しない | 合格（barrierより下に利用者の条件がなく、barrierより下の条件がマスク列を参照しない） | `pushed_down_predicates_never_reference_raw_masked_columns` |
| マスク列で統計によるプルーニングが起きない | 合格。スキャンへ条件を押し下げない（スキャンのフィルタが空）うえ、barrierは統計を外へ出さない | 同上 |
| 許可と不許可の地域が混ざるテーブルで、許可した行だけが返る | 合格（仕様書 §8.2 の正本のテスト例） | `only_allowed_regions_are_returned_from_a_mixed_table` |
| 非所有者のプロファイルにbarrierの内側の行数が出ない | 合格（`EXPLAIN ANALYZE` で、barrierより下の演算子と行数を出さない） | `profiles_do_not_show_row_counts_inside_the_barrier_to_non_owners` |

このほか、ビューのdefiner/invoker、ビューに割り当てた行アクセスポリシー、マッピングテーブル自身のポリシーの入れ子、Secure ViewのEXPLAIN、Icebergの表（`PinnedTable`）での動作を確かめた。

## 実装

- **包み方**（`crates/engine/src/policy.rs`）: 保護する表ごとに、ポリシー専用のセッションを作る。生の表はその中だけに隠れた名前で登録し、「行アクセスの条件 → 列ごとのマスク」を1つのSQLの問い合わせとして計画して、barrierのノードで包む。包んだプランは、利用者のセッションに元の名前のビューとして登録する。DataFusionはSQLの計画の時点でビューをそのプランに展開するので、ビュー・CTE・副問い合わせ・INSERTの元の行のどこから参照しても同じ包みを通る（ADR-0001 §8 の「すべての `TableScan` を包む」を、展開の仕組みで実現した）。
- **ポリシー本体**は1つの式として読み直し、正規の形に書き戻してから埋め込む（埋め込んだSQLの構造を壊させない）。マスク式の型は元の列の型に揃える（`NULL` や `'***'` を返すポリシーでも列の型を変えない）。
- **barrier**（`crates/engine/src/barrier.rs`）: 論理ノードは既定のとおり、すべての列で条件の押し下げを止める。物理ノードは入力を素通しにし、物理段階のフィルタの押し下げ（動的フィルタを含む）を通さず、統計を外へ出さない。列の刈り込みだけは通す。
- **invoker**（`crates/engine/src/context.rs`）: `CURRENT_ROLE()`・`CURRENT_USER()`・`IS_ROLE_IN_SESSION()` を実行者の値を持つ関数として、同じ文のすべてのセッション（利用者・ポリシー・ビューの定義）に登録する。入れ子になっても実行者は変わらない。
- **definer**: ビューの定義は、ビューの所有者向けに解決した束縛だけを持つセッションで計画する。利用者のセッションには、ビューの中の表の名前がない。
- **表示**（`crates/engine/src/explain.rs`）: `EXPLAIN` と `EXPLAIN ANALYZE` はDataFusionに渡さず自前で描く。境界の所有者でなければ、境界の行に「policy applied」とだけ書き、内側を出さない。入れ子の境界は、外側から見てよい間だけ内側へ進む。
- **書き込み**: 行アクセスポリシーのある表への `INSERT` は、書き込み後の検査（計画05a）が入るまで `FEATURE_NOT_SUPPORTED` にする。

## 計画との違い・残したこと

- **leakproofな比較の押し下げはしない**: ADR-0001 §8 は、エラーを出さない組み込み比較に限ってbarrierを越えて押し下げてよいとしている。段階0ではbarrierを越える押し下げを一切しない（安全側）。性能への影響は計画06cのTPC-Hで測り、必要なら許す比較の一覧を入れる。
- **`information_schema`**: エンジンのセッションでは無効にした（読めない）。中身は制御プレーンがGRANTで絞って渡す（仕様書 §9.12、段階1A）。
- **プロファイルの計測値**: barrier自身は行数を計測しない（素通し）。barrierの外側の演算子の行数は、実行者が受け取る結果の行数なので見せてよい。
- **所有者のプラン**: 所有者は `IS_ROLE_IN_SESSION('OWNER_ROLE')` が定数の真になるので、Optimizerが行アクセスの条件そのものを取り除く（文ごとに値が決まる関数なので正しい最適化）。
- **エラーメッセージ**: ポリシー本体の評価で起きたエラーのメッセージから内側が推測できるかは、まだ確かめていない（仕様書 §8.5 の表示の比較テストとして段階1Aで行う）。
