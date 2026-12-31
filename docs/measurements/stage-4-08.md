# 4-08　初回ソースプレビュー

[PR #152](https://github.com/TommyKammy/ShirokumaLH/pull/152) の統合コミット `a43aba21d96e28d08c352ee61b9811e68012f037` を対象にした。[main の CI](https://github.com/TommyKammy/ShirokumaLH/actions/runs/52896814048) は14件成功。4-07の候補から復元試験のPython導入順、DATEADDの型推論とFLATTENの契約試験が変わったため、配布物を作り直した。

## 再現と結果

1. 対象を独立した worktree に固定し `make preview-pack` を実行。1,482項目の一覧、パッケージ検査と SHA-256 照合に合格。
2. Apple Silicon Mac の別ディレクトリへ展開。`.git`、`node_modules`、`target` のない状態から `python3 -B scripts/check_stage3f.py` と `make preview-check` を実行。ホストのツール、依存取得キャッシュ、Docker イメージは再利用した。
3. 合成売上で4工程とも PASS、終了コード0。応答喪失後の同一ID再送で加算1回、売上 Notebook 実行、dbt の削除後998行と DuckDB の一致、Superset でのエンジン再起動後の両表表示を確認。画面表示745 ms は単発の観測。NYC TLC の再測定は今回の対象外。

## 公開物

[v0.1.0-preview.1](https://github.com/TommyKammy/ShirokumaLH/releases/tag/v0.1.0-preview.1) の Assets から `ShirokumaLH-a43aba21d96e.tar.gz`、`.files`、`.sha256` を取得する。検証したアーカイブの SHA-256 は `9e5b811c801f6e180e0725c7819ab91ba39733b1e687041df6c538c500c12971`。GitHub 自動生成のソースとは内容が異なる。

[導入条件](../../samples/quickstart/PREVIEW.md)に従い単一 Native の実験に限定する。明細と集計の同時公開は今後の課題。00a正式採取は承認待ち。段階3E・本番検証・課金は凍結。
