# GitHub Actions の実行時間とジョブ分割

2026-12-23 UTC に [CI](../../.github/workflows/ci.yml) を見直した。基点は `c88a084`。ローカル検証には段階 2 の作業中の変更も含めた。

## 変更前の実測

直近の成功 5 回はいずれも Container が最後に終了した。全体は作成から完了まで、各ジョブとステップは GitHub Actions の開始から終了まで。時刻の差を分・秒で示す。

| 実行（2026-12-21 UTC） | 全体 | Container | うち musl ビルド | 契約テスト | Rust |
|---|---:|---:|---:|---:|---:|
| [main c88a084](https://github.com/TommyKammy/ShirokumaLH/actions/runs/50903082679) | 23:45 | 23:37 | 18:33 | 14:30 | 10:32 |
| [PR c38ed68](https://github.com/TommyKammy/ShirokumaLH/actions/runs/50810194114) | 19:42 | 19:34 | 14:55 | 8:03 | 4:38 |
| [PR 7649384](https://github.com/TommyKammy/ShirokumaLH/actions/runs/50807021908) | 16:59 | 16:36 | 11:58 | 9:46 | 4:48 |
| [PR 5ffef5c](https://github.com/TommyKammy/ShirokumaLH/actions/runs/50804158893) | 14:57 | 14:52 | 10:42 | 7:23 | 5:20 |
| [PR b10af8e](https://github.com/TommyKammy/ShirokumaLH/actions/runs/50798213602) | 20:32 | 20:23 | 15:39 | 9:19 | 9:08 |
| 中央値 | 19:42 | 19:34 | 14:55 | 9:19 | 5:20 |

この 5 回は段階 1B の測定値。段階 2 で加わった Stream・Task・Resource Monitor の実行時間は含まない。

## 変更後の経路

| ジョブ | 待つジョブ | 処理 |
|---|---|---|
| `rust` | なし | 整形、依存境界、Clippy、ネイティブ結合試験。テストで生成したサーバーを保存 |
| `wasm` | なし | wasm32 のビルドと WASI の試験 |
| `typescript` | なし | 型検査とテストに使った `core.wasm` を保存 |
| `contracts-base` | なし | ブラウザ、CLI、両環境の結果比較、障害復旧、MCP |
| `contracts-automation` | Rust、TypeScript | 実行ファイルと Wasm を受け取り、Node 版を 1 回ビルド。独立した Compose 環境で Stream、Task、Resource Monitor を順に検証 |
| `contracts` | 上の契約試験 2 ジョブ | 両方の成功を確認する既存の必須チェック |
| `musl` | なし | 静的エンジンを取得またはビルド。毎回、静的リンク、Docker イメージの大きさ、起動と終了を検査 |
| `container` | musl、TypeScript | 両方の成功を確認し、静的エンジンと Wasm で配布物を作成。Iceberg 復元、Workers のドライラン、Compose の起動・復元を検証 |

保護ブランチの必須チェック名 5 件を維持する。Rust と契約試験の開発・テスト用ビルドだけでデバッグシンボルを省き、リリース用の最適化とパニック時の動作は維持した。ジョブ間の成果物は同一実行のものを名前で指定し、保持期間は 7 日。期限後の部分再実行では、成果物を作るジョブも再実行する。

## 再利用の条件

[静的エンジンのキー](../../scripts/ci-engine-key.sh) は、OS、アーキテクチャ、ランナーのイメージ系統、Rust と Cargo の版、Git の対象ファイルのパスと内容を含む。対象は Cargo の定義とロックファイル、Rust ツールチェーン、`.cargo`、`crates` 全体、ビルドとキー生成のスクリプト、CI 定義。完全一致時だけビルドを省く。手元の未コミット変更を反映するビルドにはこのキーを使わない。

PR 内の `b10af8e` → `5ffef5c` → `7649384` ではキーが一致し、Rust に変更のある `c38ed68` では変化した。前者の 2 回で省略できる可能性があるビルドはそれぞれ 10 分 42 秒と 11 分 58 秒。全体の短縮幅は他のジョブ、転送時間、ランナー待ちにも左右される。キャッシュが消えた場合や利用可能な範囲に一致するキーがない場合には再ビルドする。PR 用キャッシュは main へのマージ時に引き継がれない。[GitHub のキャッシュの参照範囲](https://docs.github.com/en/actions/reference/workflows-and-actions/dependency-caching#restrictions-for-accessing-a-cache)

## 検証と再計測

ローカルの [contracts.sh](../../scripts/contracts.sh) は、オプションを指定しなければ従来どおり全件を実行する。分割時は `SHIROKUMA_CONTRACT_SUITE=base` を使い、後半 3 件を [gc-contracts.sh](../../scripts/gc-contracts.sh) で実行する。`SHIROKUMA_GC_PREBUILT=1` は成果物を準備した場合だけ指定する。実行ファイル、Wasm、Node 版のいずれかが欠けていれば失敗する。

変更後の GitHub 上の所要時間は未測定。初回、同じ PR で Rust 入力が変わらない場合、入力が変わる場合を別々に記録する。各回でワークフロー全体の時間、最後に終了したジョブ、静的エンジンのキャッシュ一致、成果物の転送時間、全ジョブの実行時間合計を確認する。並列度を上げたため、待ち時間が減っても合計実行時間が増える場合がある。

### ローカル確認（Apple Silicon、Colima）

- `actionlint` と `bash -n` が成功。main の必須チェック名 5 件と一致した。2 つの判定ステップのシェル処理で、それぞれ依存先の成功・失敗・スキップ・キャンセルの組み合わせ 16 通りを確認した。
- `SHIROKUMA_BROWSER_TEST=1 SHIROKUMA_CONTRACT_SUITE=base bash scripts/contracts.sh` が 4 分 57 秒で完了。指定版の Chromium を用意し、ブラウザ、CLI、通常 532・OIDC 19・管理者 19 ステップの一致、復旧と MCP を確認した。
- 新しいデバッグ設定で `cargo test --workspace --offline --no-run` を行い、生成したデバッグ版サーバーと Wasm だけを別のチェックアウト相当のディレクトリに渡した。Node 版のビルド後、Stream 72 秒、Task 61 秒、Resource Monitor 16 秒で両環境に合格。ローカルでは同じ依存サービスを使うため、基本試験と順に実行した。
- 静的ビルドは依存のローカルキャッシュありで 10 分 11 秒。CI と同じ Docker の `.Size` は 42,595,587 バイト。静的リンク、起動、ヘルスチェック、5 秒後の正常終了を確認した。実行ファイル単体は 110,924,544 バイトで、Docker の報告値と異なる。
- 別ディレクトリに渡した静的エンジンと Wasm で配布イメージを作成。Iceberg 復元 6 件、Workers のオフライン検証、Compose の新規起動・再起動・バックアップ・別環境への復元に合格。Compose のバインドマウントには Colima で共有済みの作業ディレクトリを使用した。
