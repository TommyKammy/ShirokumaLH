# 1B-07 シーケンスと SQL UDF

2026-12-21（日本時間）。[段階1の計画](../plans/stage-1.md#1bの計画)と[互換仕様](../spec/snowflake-compat.md) §9.7、§9.9 に基づく。

## 判定

**ローカルで受け入れ条件3項目に合格。** Wrangler のローカル Workers と Node をそれぞれ別のアカウント状態で動かし、Rust エンジン、Lakekeeper、SeaweedFS に接続した。Cloudflare 本番での実行、費用測定、画面の受け入れは今回の対象外。

| 条件 | 観測結果 |
|---|---|
| NEXTVAL が一意で増加する | 開始値5、増分3で最初の3行は5、8、11。同じ文の2列、直接参照・関数・ビューを併用した3列、ウェアハウス2つにまたがる並行6件でそれぞれ重複なし。増分を2に変更し改名した後も、予約済みの範囲より大きい値を取得した。 |
| 本体の参照権限は関数の所有者で判定する | 表の読取権限がない READER が、DEFINER の所有する関数で8以下の最大値7を取得した。DEFINER の SELECT を取り消して READER に SELECT を与えると直接読取は成功し、関数は失敗した。DEFINER への再付与で同じ関数が再び7を返した。 |
| 所有者以外に Secure Function の定義を見せない | 所有者の DESCRIBE で本体を確認した。READER の SHOW、DESCRIBE、別名を付けていない結果列名に定義は出なかった。失敗する式のエラーは保護対象の共通メッセージになり、EXPLAIN も拒否した。 |

## 値の確保と復旧

- [制御プレーン](../../crates/core/src/catalog/ddl.rs)が文ごとに各シーケンスの範囲を一括で予約し、アカウントの記録に追加してからエンジンへ渡す。開始値・増分を文字列で渡し、JavaScript の数値変換で桁が失われるのを防ぐ。エンジンの同一実行内ではビューや関数も同じ範囲のカウンターを使う。
- 一意性の単位は同一シーケンス。並行実行の値は範囲の確保順に増える。応答が返る順序や連番は保証しない。中断・失敗・未使用の値を再利用しない。SHOW の next_value は次の予約の先頭を表す。
- [記録再生試験](../../crates/adapters/cloudflare/tests/replica.rs)では、開始値−4、増分2で65,536個を確保し、シリアライズした記録から正本を再構築した。次の先頭は131,068。枯渇したシーケンスを含む一括予約で他のシーケンスは進まず、ALTER 前に束縛した古い版での予約も拒否した。
- [結合試験](../../apps/edge/test/routines-contract.mjs)では、同じ操作IDで INSERT SELECT を再送しても保存は3行だけ。CTAS でも別範囲を使った。INSERT VALUES で関数経由と直接の2件を追加し、重複がないことを確認した。別のシーケンスの残り2個で3行を挿入すると文が失敗し、既存の5行が保たれた。最大値 9223372036854775807 は文字列化して全桁を確認し、次の採番が失敗した。
- 読取専用スコープでは関数やビューを通した NEXTVAL も拒否した。関数に対する直接の USAGE を取り消すと直接呼び出せず、その関数の使用権限を持つ所有者のビューは引き続き読めた。

## SQL UDF の実行と制限

独立レビュー R-03 への対応として、採番を伴う実引数は束縛時に `FEATURE_NOT_SUPPORTED` で拒否する。式を代入すると、仮引数の参照回数だけ採番されるため。採番する別の SQL UDF を引数にした場合も含む。引数を取らず本体で採番する関数は引き続き単独で使える。

[束縛処理](../../crates/sql/src/bind/routine.rs)は引数を呼び出し側で、関数本体を定義先のスキーマと所有ロールで解決する。表を読む関数は内部ビューに閉じ込め、呼び出し側に渡すのはスカラー結果だけ。[エンジン](../../crates/engine/src/routine.rs)は式の構文木に型変換した引数を代入し、実行計画を作る前に展開する。元の実行者のロールは変えない。行アクセスを10未満に限定したところ、同じ関数の最大値は READER で7、ACCOUNTADMIN で11になった。行制限を外して列マスキングを適用すると、同じ関数で READER は0、ACCOUNTADMIN は11を取得した。

- 増分は正の整数。1文につき各シーケンス最大65,536個で、超過時は文を失敗させる。末尾は符号付き64ビット整数の上限で切り詰める。
- SQL UDF はスキーマ内で同名1定義、位置引数に対応する。表を読む関数の引数はリテラルに限定する。呼び出し側の列を所有者の表の列として解釈することを防ぐため、相関引数およびポリシーからの表参照関数の呼び出しは拒否する。
- 定義の展開は深さ16、展開量の上限は256 KiB。表関数、JavaScript、Python は対象外。GET_DDL とメタデータビューの拡張は 1B-08。

## 回帰試験

- Rust は435件合格、7件は通常実行の対象外。依存関係の検査、整形、Clippy に合格した。
- TypeScript の型検査に合格し、通常の試験は356件合格、10件スキップ、1件未実装。監査の9件には、関数定義を含むSQLの非公開も含めた。
- 共通契約試験は Workers と Node それぞれ7件に合格。通常530ステップ、OIDC 19ステップ、管理操作19ステップの比較結果が一致した。ローカルのブラウザ試験、CLI、MCP、再起動を含む復旧試験も合格した。

## 再実行

ローカルの Lakekeeper と SeaweedFS を起動した状態で、リポジトリのルートから実行する。専用結合試験と共通契約試験はビルド先を共有するため順に実行する。

```sh
LH_TEST=routines bash scripts/gc-contracts.sh
source deploy/native/env.sh
scripts/check-zero-deps.sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace -j 4
pnpm typecheck
pnpm test
SHIROKUMA_BROWSER_TEST=1 CHROME_PATH="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" bash scripts/contracts.sh
```
