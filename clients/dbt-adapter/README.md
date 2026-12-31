# dbt-shirokumalh

ローカルの使い捨て環境を対象にした dbt Core 1.12.8 用アダプター。ブリッジの差し替え処理は不要です。モデルと検査、メタデータ取得に ShirokumaLH の DB-API を使います。

## 試す

[Quickstart](../../samples/quickstart/README.md) の `make demo-dbt` が環境を準備し、以下の操作と照合を行います。単体で導入する場合はリポジトリ直下の Python 3.11 仮想環境で実行します。

```sh
python -m pip install ./clients/python ./clients/dbt-adapter
dbt --version
```

[プロファイル例](../../samples/quickstart/dbt/profiles.yml) はローカル Edge のポートを LH_PORT、セッション用トークンを DBT_ENV_SECRET_LH_TOKEN から取得します。既存の WH、GD.S、sales(id,category,cents) と空きのモデル名を用意した一時環境でのみ使ってください。seed、table、全再構築は同名の表を削除して作成します。view は同名のビューを置換します。

```sh
cd samples/quickstart/dbt
dbt seed --profiles-dir .
dbt run --profiles-dir . --full-refresh
dbt test --profiles-dir .
# 更新された ID と、移動前後の全区分が分かっている場合の例
dbt run --profiles-dir . --select fact+ --vars '{"ids":[1,2],"categories":[1,2,3]}'
```

## 制約

- 単一スキーマ、引用不要の識別子、単一スレッド、文ごとの自動コミット。対象のモデル名、列名、マクロは信頼できるローカルプロジェクトに限ります。実行中はモデル間の新旧混在があり得ます。
- seed は最大250行の整数と文字列を想定し、型は入力から推定します。table は CTAS、view は CREATE OR REPLACE VIEW を使います。
- incremental は一意かつ非NULLの整数キー1列に限定します。`unique_key`、更新対象列の配列 `value_columns`、対象キー配列を渡す変数名 `change_var` をモデルに設定します。変更キーごとの最新状態を一意に返す SQL が必要です。結果から消えた対象キーは削除します。キー漏れがあると更新されません。自動抽出は Quickstart の Stream 処理が担当します。
- 既存の [ブリッジ](../dbt/README.md) は段階3の再現用に残しています。既存の全プロジェクトの移行、dbt docs generate、複数表の原子的公開は未検証です。
