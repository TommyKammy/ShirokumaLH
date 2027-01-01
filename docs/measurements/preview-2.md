# v0.1.0-preview.2 の配布判定

2027-01-01 JST に [Pre-release](https://github.com/TommyKammy/ShirokumaLH/releases/tag/v0.1.0-preview.2) 公開。対象は ac10e6cb068ba90b7a9e215e990f12dfa05b8044。[main CI](https://github.com/TommyKammy/ShirokumaLH/actions/runs/52945983982) は14件合格。

- scripts/preview-pack.sh で1,496ファイルを検査。ShirokumaLH-ac10e6cb068b.tar.gz の SHA-256 は `7ed6648fd0d255e747c84e4910f75cdb60b2224ff7acb2afdc254c5c54aefa17`。
- 新規ディレクトリで照合・展開し、make preview-check が終了コード0。demo-test、demo-python、demo-dbt、demo-bi が全て合格。公開後に tar.gz、sha256、files を再取得し全て生成物とバイト一致。タグも対象SHAと一致。
- Apple Silicon Mac、合成売上、単一Native。既存のツール・依存キャッシュとDockerを利用。組織運用・他OS・TLC追加デモは判定外。専用マートの再開は固定原表と直列書込みが前提。
- 同梱 README に旧リリースの記述が残る。リリースページのファイル名を優先する。段階6の変更は含まない。
