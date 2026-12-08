# 計画09【本番】共通の契約テストを Cloudflare で流す手順書

段階0の計画09の本番の確認（`docs/plans/stage-0.md` の計画09、[ローカルの記録](../measurements/09-native-edge-contracts.md)）。
ローカルでは、同じ契約テスト（`tests/contracts/edge.test.ts`、29手順）が `wrangler dev` とネイティブ版で同じ結果になる。
本番では、**Cloudflare上のWorkers版のエッジが、ContainerのエンジンとBasin Catalog・R2を通して、ネイティブ版と同じ結果を返す**ことを確かめる。

| 受け入れ条件（【本番】） | 確かめ方 |
|---|---|
| Cloudflare上でも同じ結果になる | `scripts/contracts-prod.sh` が、本番のエッジに契約テストを流し、手順ごとの結果（HTTPステータス・エラーコード・振り分け先・行）を、ローカルのネイティブ版の結果（`target/contracts/native.json`）と `diff` で突き合わせる |

## 本番とローカルの違い

| | ローカル（`scripts/contracts.sh`） | 本番（`scripts/contracts-prod.sh`） |
|---|---|---|
| エッジ | `wrangler dev`（workerd）とNode | Cloudflare の Workers（`shirokumalh-edge`）。Account DO は新しいインスタンス（`account-<tag>-apac`） |
| エンジンへの経路 | `ENGINE_URL` で手元のエンジンへ直接 | 門のDO → `apps/warehouse` の ContainerのDO（`ENGINE`、lite）→ エンジン。**この経路を本番で通すのは初めて** |
| カタログと保存先 | Lakekeeper と SeaweedFS | Basin Catalog と R2（計画06cの secret） |
| 認証のDB | ローカルのD1・`node:sqlite` | D1 `shirokumalh-auth`（計画07・08と共有） |

**ログインの段は開発用の設定で流す**（`ALLOW_DEV_SESSIONS=1`・`FIRST_ADMIN=dev`・`ALLOW_SIGNUP=1`。Accessの後ろ）。

- 段階0の契約テストは、登録した人をSQLの利用者に結び付けるのに、開発用の入口（`POST /v1/dev/users`）を使った。
- 段階1Aの1A-01から、契約テストは本番と同じ文（登録待ち → `SHOW REGISTRATIONS` → `CREATE USER ... FROM REGISTRATION`）で結び付ける。開発用のセッション（管理者）は引き続き使う。
- 本番の設定でのログイン（セットアップ用の資格情報・OAuth・MCP）は、計画08【本番】で確かめた。
- OIDCでのログイン（1A-01、`tests/contracts/oidc.test.ts`）と管理者の復旧（`tests/contracts/admin.test.ts`。一度だけ使える資格情報を実行ごとに作る）は、ローカルの両ターゲット（`scripts/contracts.sh`）でだけ流す。本番の結果との突き合わせは `native.json`（OIDCを含まない）で行う。実在のIdPでの確認は1A-11。

## 0. 了承が要る操作（実行の前に、開発者に確かめる）

| 操作 | 内容 | 費用の見込み |
|---|---|---|
| ウェアハウスのデプロイし直し | `apps/warehouse/scripts/deploy-measure.sh --close`。今のエンジン（計画05bの修正を含む）のイメージを上げる。workers.dev は閉じたまま。カタログの secret は残る | なし（イメージの保存はContainersの含まれる量の内） |
| エッジのデプロイ | `contracts-prod.sh` が `deploy-measure.sh --placement near --tag <T> --signup` で開け、終わったら `--close` で閉じる | なし |
| Containerの稼働 | 契約テストの間、lite のContainerが1つ動く（数分。最後の文から60秒で止まる）。Budget DO の上限が効く | Workers Paid の含まれる量の内 |
| カタログへの書き込み | 契約テストが Basin Catalog に namespace とテーブル（2行）を作る | R2・Basin Catalog の操作が数十回。無料枠の内 |
| 後片付け | `scripts/catalog-cleanup.py --namespace <名前> ... --yes` で、その回が作った namespace・テーブル・R2のファイルを消す（**消すと戻せない**） | なし |

計画07の測定と同じ Worker（`shirokumalh-edge`）をデプロイするので、07の測定の回と重ならない時間に行う。

## 1. ローカルで確かめる（費用なし）

```bash
deploy/native/up.sh
SHIROKUMA_CONTRACT_SAVE=$PWD/target/contracts scripts/contracts.sh   # 両ターゲットが同じ結果。native.json を残す
apps/edge/scripts/deploy-measure.sh --placement near --tag c<日付> --signup --dry-run   # 生成する設定を見るだけ
```

## 2. デプロイして流す

**計画1A-03のステップ5より前のエッジが動いていたら**、デプロイの前にウェアハウスをすべて止める（`SHOW WAREHOUSES` で `STARTED`・`RESUMING`・`RESIZING` のものに `ALTER WAREHOUSE <名前> SUSPEND`）。ステップ5から、門とContainerのDOをウェアハウスの名前ではなくオブジェクトIDで引くので、前の名前の門とContainerのDOは移行しない（前の門は alarm で自分の実体を止め、ContainerのDOはアイドル停止で止まるが、止めておけばその間の二重の稼働がない）。

```bash
wrangler whoami                                         # ログインしていなければ wrangler login
apps/edge/scripts/build-core.sh
apps/warehouse/scripts/build-engine.sh                  # 今のエンジンを Linux 向けに作る（約8分）
export DOCKER_HOST="unix://$HOME/.colima/shirokumalh/docker.sock"
apps/warehouse/scripts/deploy-measure.sh --close        # イメージを上げる（workers.dev は閉じたまま）
cloudflared access login "$(sed -n 's/^SHIROKUMA_EDGE_URL=//p' ~/.config/shirokumalh/edge.env)"   # エッジを開けた後でもよい
scripts/contracts-prod.sh                               # デプロイ → 契約テスト → 突き合わせ → 閉じる → Containerの停止を見届ける
```

- Accessのトークンは、エッジを開けた後に `cloudflared` から取る。閉じた workers.dev を開け直した直後はしばらく空なので、空でなくなるまで待つ（計画07・08【本番】で分かった）。
- 結果は `target/contracts/<時刻>-production.json`。その回が作った namespace は `<時刻>-namespaces.txt`（実行の前後の一覧の差）。最後に `catalog cleanup (after approval): ...` の行で、消すコマンドを表示する。
  - エッジが作る namespace（`d_<データベースのID>`）は、名前から作った時刻が分からないので、`--since` では選ばれない。
- 閉じるデプロイが失敗したときは `ERROR: closing the edge failed` と表示して0以外で終わる。`deploy-measure.sh --close` をやり直す。
- `WAREHOUSE_SUSPENDED` で止まったときは、Budget DO の停止スイッチか月の上限を疑う（`docs/ops/production-06b-containers.md`）。

## 3. 記録と後片付け

- 結果は `docs/measurements/09-native-edge-contracts.md` に【本番】の節として足す。
  - 突き合わせの合否と、違った手順。
  - かかった時間（Containerの起動を含む）、Containerの稼働の時間。
- 了承を得てから、`set -a; source ~/.config/shirokumalh/basin.env; set +a` の後に、表示されたコマンド（`scripts/catalog-cleanup.py --namespace ...`）で一覧を見て、`--yes` を付けて消す。`--orphans` で残りがないことを確かめる。
- 請求の画面で、Workers・Durable Objects・Containers の要求数と稼働を確かめる。

### 明示的にページングするクエリの保存先

エッジの `RESULTS` には非公開のR2バケットをバインドする。`query-results/` 配下のオブジェクトを作成から1日で削除するライフサイクルルールを設定する。これで途中で失敗した書き込みも回収される。APIは目録の期限（24時間）を過ぎたページを拒否する。ネイティブ版はデータディレクトリの `query-results.sqlite` に保存し、起動時と稼働中に期限切れを削除する。
