# 計画06a【本番】Basin Catalog での CLONE の手順書

段階0の計画06aの本番の確認（`docs/plans/stage-0.md` の06a、`docs/measurements/06a-catalog-clone.md`）。
ローカル（Lakekeeper）で通した手順を、Cloudflareの **Basin Catalog**（旧R2 Data Catalog）に対して流し、
CLONEの方式（ゼロコピーかコピーか）を決める。Containersは使わない。

## 0. 了承が要る操作（実行の前に、開発者に確かめる）

| 操作 | 内容 | 費用 |
|---|---|---|
| R2を有効にする | アカウントでR2を使えるようにする（ダッシュボード、またはコネクタでの `r2_paid` の契約。基本料はない） | 無料枠: 保存 10 GB-月、Class A 100万回、Class B 1,000万回／月 |
| バケットを作り、Basin Catalogを有効にする | バケット `shirokumalh-stage0`（場所のヒントは開発者が決める） | カタログの操作は無料枠 100万回／月。compaction は有効にしない（有効にしたときだけ課金） |
| R2のAPIトークンを作る | R2とカタログの権限（Admin Read & Write）、対象はこのバケットだけ。**IPの制限は付けない**（カタログのサーバーがこのトークンでR2を操作するので、付けると `424` になる）。有効期限を短くする | なし |

R2の有効化（契約）はコネクタからは送れない（お金が動く操作として断られる）。ダッシュボードでバケットを作ると、そこで有効になった（2026-12-01）。

06aで作るテーブルは数行ずつで、操作は数百回の見込み。費用は無料枠に収まる。予算の通知（5.5ドル、7ドル）は `docs/ops/cloudflare-cost-guard.md` のとおり。

## 1. 資格情報の置き場所

トークンの値はチャットにもリポジトリにも書かない。手元のファイルに置く。

```bash
mkdir -p ~/.config/shirokumalh && chmod 700 ~/.config/shirokumalh
cat > ~/.config/shirokumalh/basin.env <<'EOF'
SHIROKUMA_CATALOG_URI=<カタログを有効にしたときに表示される Catalog URI>
SHIROKUMA_WAREHOUSE=<同じく Warehouse>
SHIROKUMA_CATALOG_TOKEN=<R2のAPIトークン>
SHIROKUMA_CATALOG_VENDED_CREDENTIALS=true
SHIROKUMA_S3_REGION=auto
EOF
chmod 600 ~/.config/shirokumalh/basin.env
```

エンジン（`crates/engine` の `EngineConfig::from_env`）は、`SHIROKUMA_CATALOG_TOKEN` をBearerで送り、`SHIROKUMA_CATALOG_VENDED_CREDENTIALS=true` のとき `X-Iceberg-Access-Delegation: vended-credentials` を付けて、ストレージの資格情報をカタログに払い出させる（PyIcebergの公式の例も、トークンだけでつなぐ）。払い出しが使えない場合は、R2のS3互換のアクセスキー（同じトークンから作るアクセスキーIDと秘密）と `SHIROKUMA_S3_ENDPOINT=https://<アカウントID>.r2.cloudflarestorage.com` を足す。

## 2. 読むだけの確認

```bash
set -a; source ~/.config/shirokumalh/basin.env; set +a
scripts/basin-probe.sh
```

`/v1/config` から、`idempotency-key-lifetime`（計画05bの入力）と、広告されたエンドポイント（`register` の有無）を記録する。自動の保守（compaction・snapshot expiration）を確かめ、有効なら無効にする（`GET`／`POST /accounts/{id}/r2-catalog/{bucket}/maintenance-configs`、または `npx wrangler basin catalog` のサブコマンド）。**2026-12-01に有効にしたカタログでは、compactionが既定で有効だった**（文書の記述と違う）。

## 3. CLONEの3方式と台帳を流す

ローカルと同じテストを、環境変数だけ変えて流す（テストは `EngineConfig::from_env` で接続する）。1本ずつ流し、失敗した手順をそのまま記録する。

```bash
set -a; source ~/.config/shirokumalh/basin.env; set +a
started="$(date -u +%FT%TZ)"   # 後片付けの起点（4.）
cargo test -p shirokuma-engine --test clone -- --test-threads=1 --nocapture
cargo test -p shirokuma-engine --test clone_ledger -- --test-threads=1 --nocapture
cargo test -p shirokuma-engine --test recovery -- --test-threads=1 --nocapture
```

| 見ること | 合格の目安 | 不合格の場合 |
|---|---|---|
| 登録（registerTable）の方式 | 元と複製先の結果が一致し、独立に更新でき、元を回収した後も読める | 登録がなければ、AddFiles か Copy に移る |
| AddFiles の方式 | `add-schema`・`add-spec` がIDを保ち、削除ファイルを含むマニフェストを受け付ける | Copy を採り、仕様書 §11 に差異として書く |
| Copy の方式 | 結果が一致する（ローカルと同じ） | （最後の手段） |
| 冪等キー | `/v1/config` の有効期間と、再送の応答の種類を記録する | 冪等キーがなければ、計画05bで「自動で決着できない」として扱う |
| 台帳を通したCLONE | `clone_ledger` が通る（確定・結果不明・未送信の混在が公開されない、など） | 失敗した組み合わせを記録する |
| 自動の保守 | 前後で、未照合の証跡（スナップショットと `shirokuma.op.*`）が残る | 保守を無効にできなければ、ゼロコピーをやめる |

## 4. 記録と後片付け

- 結果は `docs/measurements/06a-catalog-clone.md` の【本番】の節に書き、採る方式を決める（ADR-0001 と仕様書 §7.2・§11 も合わせて更新する）。
- **後片付けは自分で行う**。テストは成功しても作ったものをすべては消さない（`clone` は複製先や元を残し、`recovery` にはnamespaceの後片付けがない）。namespaceの名前は `d_<UUIDv7>` で、名前から作った時刻が分かるので、3.の開始時刻以降のものを一覧にしてから消す。Basin Catalog は `purgeRequested=true` でもR2のファイルを消さないので、スクリプトが、残るテーブルのないディレクトリ（`__r2_data_catalog/<namespaceのUUID>/`）のファイルを Cloudflare の API で消す（CLONE の複製先が共有するファイルは残る）。

  ```bash
  scripts/catalog-cleanup.py --since "$started"         # 一覧だけ（何も消さない）。名前と数を記録する
  scripts/catalog-cleanup.py --since "$started" --yes   # 消す
  scripts/catalog-cleanup.py --since "$started"         # 0件になったことを確かめる
  scripts/catalog-cleanup.py --orphans                  # どのテーブルにも使われていないファイルが残っていないか
  ```

  バケットとカタログは06b・06cでも使うので残す。
- 月末までの請求の見込みを、ダッシュボードの請求の画面で確かめる。
