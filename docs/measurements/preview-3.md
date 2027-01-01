# 段階6完了と preview.3 公開記録

[GitHub Pre-release](https://github.com/TommyKammy/ShirokumaLH/releases/tag/v0.1.0-preview.3) の対象は [PR #154](https://github.com/TommyKammy/ShirokumaLH/pull/154) のマージコミット 4b16f9623df08b0ddce0b5df6cea4c72c3b0c39f。[PR](https://github.com/TommyKammy/ShirokumaLH/actions/runs/53110312152) と [main](https://github.com/TommyKammy/ShirokumaLH/actions/runs/53112810972) のCIは各15件合格。6-02の最終修正2件も独立確認で承認された。

Assets の ShirokumaLH-4b16f9623df0.tar.gz は1,527項目。Mac と Linux CI の SHA-256 はともに `b0557c242716c3b29719e09cd6133db9faf6b702b7c4e70c1ec2a5c768a1c896`。公開後に取得したアーカイブ、チェックサム、目録の3点をローカルとバイト単位で照合した。

新規展開先でSQLと再送、Python Notebook、dbt、Supersetと再起動の全工程が合格。macOS arm64とUbuntu x86_64はソースからビルド。Linux ARM64はMacでクロスビルドしたサーバーとWASMを使用し、実行環境を確認した。開発用の単一Nativeが対象。既存のツール、依存キャッシュとDockerを利用した。導入時は[手順](../../samples/quickstart/PREVIEW.md)を参照。

## 段階7の着手順

1. Pythonで応答のNULL許容属性を維持する。公開後の開発版でJSONの明示フラグをArrowとDB-APIへ反映した。省略時は従来通り許容する。空結果を含む追加5件と既存試験で計118件合格。サーバーによる属性の生成は別途確認する。
2. [VIEW列推論](../../crates/sql/src/viewcols.rs)で直接参照と式の扱いを分け、NOT NULL列が外部結合でNULLになる場合を含めてSELECT・VIEW・CTAS・JOINのメタデータを照合する。
3. [ROUNDのモード指定](../../crates/engine/src/numeric.rs)は固定小数かつ定数桁の制約が残る。動的な丸め桁の型、桁あふれ、現地時刻の重複・欠落を個別に検証する。
4. [残存Gap](stage-3f-gap-refresh.md)に沿い複数表の世代指定、Dynamic Tablesの更新費用、単一ノードの限界を順に確認する。

Snowflake実機との完全互換は未判定。00a正式採取は保留、段階3Eは凍結を継続。
