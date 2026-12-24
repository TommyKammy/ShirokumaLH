# ベクトルと類似検索（2-23）

[実装計画](../plans/stage-2.md) と [ADR-0002 §4](../adr/0002-ai-and-ml.md) に従い、最初は全件走査で正確な上位を返す。近似索引は性能測定後に判断する。外部接続と課金を伴う処理は [AI ガバナンス](ai-governance.md) の管理下に置く。

## 1. 型と保存

- `VECTOR(FLOAT,n)` の n は整数 1〜4096。要素は有限の単精度浮動小数点。要素の NULL、非数、無限大、単精度変換によるオーバーフローは INVALID_VALUE_FOR_TYPE。列全体の SQL NULL は列の NULL 制約に従う。次元不一致は VECTOR_DIMENSION_MISMATCH（22023、HTTP 400）。不正な宣言は構文または引数エラーとする。
- カタログの論理型に次元を保持する。Iceberg は一意な要素フィールド ID を持つ list<float>、要素は必須。読み書きの両方で型、長さ、有限性を照合する。Arrow の結果は FixedSizeList<Float32>。失敗時に不正な行を部分的にコミットしない。
- SQL では数値の JSON 配列を文字列として渡し、`CAST('[1,0,0]' AS VECTOR(FLOAT,3))` または `'[1,0,0]'::VECTOR(FLOAT,3)` で型を明示する。暗黙の切り捨てやゼロ埋めはしない。INSERT VALUES と INSERT SELECT で型の一致する値を保存できる。
- 埋め込みの生成と保存は2段階。クライアントは SELECT が返した Arrow のベクトルを数値配列として取り出し、通常の INSERT で保存する。2-22 と同様、外部送信を伴う関数を DML で直接呼ばない。再実行やトランザクションの復旧で AI を再送しない。

## 2. 演算

同じ次元のベクトルを2つ受け取り FLOAT（倍精度）を返す。内積と二乗和は倍精度で累積する。片方が SQL NULL なら結果は NULL。次元の異なる演算は拒否する。外部送信はなく、AI 無効時にも利用できる。

| 関数 | 計算 |
| --- | --- |
| VECTOR_INNER_PRODUCT(a,b) | 成分ごとの積の和 |
| VECTOR_L2_DISTANCE(a,b) | 差の二乗和の平方根 |
| VECTOR_COSINE_SIMILARITY(a,b) | 内積を両ノルムの積で割る。ゼロベクトルは INVALID_VALUE_FOR_TYPE |

```sql
CREATE TABLE docs (id BIGINT, embedding VECTOR(FLOAT,3));
SELECT AI_EMBED('EMB', '検索する文章') AS embedding;
-- 返った値が [1,0,0] の場合
INSERT INTO docs VALUES (1, CAST('[1,0,0]' AS VECTOR(FLOAT,3)));
SELECT id, VECTOR_COSINE_SIMILARITY(embedding, '[1,0,0]'::VECTOR(FLOAT,3)) AS score
FROM docs WHERE embedding IS NOT NULL ORDER BY score DESC, id LIMIT 5;
```

## 3. AI_EMBED

- [AI SQL](ai-sql.md) の最外層 SELECT に `AI_EMBED('モデル名', 文字列式)` を追加する。モデル指定は AI_COMPLETE と同規則。計画は kind=ai、purpose=EMBED、model は正規化した SQL 名、args は本文の内部列番号1個。次元は登録済みモデルから取得し、経路と照合する。0行と全行 NULL でも出力型は既知。SQL NULL は無送信。
- USAGE、read と egress、MASKED_DATA と text の許可、行アクセス、マスキング、再認可、文内重複排除、予算予約、期限、キャンセル、監査を既存経路に統一する。結果キャッシュは使わない。モデル入力とベクトルは利用台帳やエラーに含めない。
- OpenAI 互換の embeddings エンドポイントに `{"model":"配備名","input":["文字列",...]}` を送る。チャットの messages は使わない。返る data の index（0始まり）で embedding を元の入力へ対応付ける。順不同、重複、欠落、不正値を検査し、別の入力に結果を流用しない。usage の入力トークン数を用い、生成トークンは 0。使用量不明なら予算予約を保持する。
- AI_ROW_ERROR_MODE は既存の行エラー規則に従う。次元違反、認可、通信、課金、上限、キャンセルは NULL モードでも文全体を失敗させる。応答本文 1 MiB、出力 16 MiB、最大 128 行/バッチ等の上限を維持し、次元に応じて分割する。大量の出力が事前に上限を超えると分かる場合は送信前に拒否する。

## 4. 受け入れ

1. ローカルの Workers とネイティブ版で合成テキストをモックで埋め込み、Iceberg に保存し、再読込後の上位とスコアが期待値に一致する。権限と送信範囲、NULL、失敗時の挙動も検証する。
2. 合成ベクトル100万件を全件走査し、次元、環境、計測範囲、上位の正しさ、経過時間を記録する。キャッシュされた結果を計測しない。
3. 宣言と値、演算の次元不一致を拒否する。ゼロノルム、不正な要素、NULL、複数列の保存を検査する。

実モデルでの検索品質（正解文書が上位5件に入る割合90%以上）は段階2の公開判定で別途評価する。モックの合格で代替しない。
