# 3L-03　行ID索引、Native自動更新、4表同時公開

単一Nativeでの限定範囲に合格。実装はa834f16、34e3b62、33f242c、bfebea0。以下は別々の試験。4表確定の障害注入と1,000万件の並行試験は同時には行っていない。00a正式採取と段階3Eは含まない。

## 変更ファイルからの復元

[Stream](../../crates/engine/src/stream.rs)はポリシーと時差変換のない標準Streamで、変更ファイルの両端のArrowバッチから行IDとバッチ・行位置の一時索引を作る。ID順に照合し、BIGINTはNULLも含めて列の値を直接比較する。出力行だけを行形式へ変換する。その他の型の比較ではScalarValueを使う。ファイル再配置による行順の一致は仮定しない。永続索引や書込み時の変更ログを使った部分読取りは未実装。

[3L-02](stage-3l-02.md)と同じ1,000万件で測定。3L-03の下表は索引変更直後、4表読取りの変更前。単独COUNTはStreamを消費しない。各条件1回で他試験と一部並走しており、比較は参考値。

| 更新件数 | 単独COUNT秒 3L-02→03 | MERGE内の復元ms 3L-02→03 | dbt増分秒 3L-02→03 | 全再構築秒 03 |
|---:|---:|---:|---:|---:|
| 1 | 0.562→0.303 | 563→274 | 1.183→0.926 | 0.842 |
| 50,000 | 0.571→0.313 | 558→300 | 1.183→0.990 | 0.822 |
| 500,000 | 0.721→0.590 | 648→529 | 1.293→1.262 | 0.769 |

削除・移動・金額訂正と上記3条件の計5回、増分・空差分再実行・全再構築の全190行5列と列記述が一致。ファイル復元は短縮したが全条件で全再構築の方が速い。

## SQLサーバー統合

[互換仕様 §9.13.2](../spec/snowflake-compat.md) と [Native SQL試験](../../scripts/stage3l_native.py) を参照。通常のDB-APIから作成し接続を閉じ、別の接続から自動更新、手動更新、削除とNULLへの移動を確認。試験時だけ1分を1秒に短縮した。既存のTaskワーカーが実行し、Pythonの常駐処理は不要。独立レビューの指摘を受けて登録したTaskのIDも検査し、既存表との競合時には作成したStreamを取り除いて再作成できることを確認した。

## 売上・返金・在庫・進捗

[公開例](../../scripts/stage3l_publish.py)は既存の複数表トランザクションで売上を10減額、返金を10増額、在庫と進捗を各1増加する。進捗は業務版番号。Streamの消費位置を4表と原子的に更新する機能は含まない。[読取り](../../crates/engine/src/time_travel.rs)は通常の複数表・ビューも各依存先の版を再確認し、不一致時は集合を取り直す。単一SQL内の整合性が対象。

確定直前・直後にクライアント、エンジン、Edgeを停止。独立レビューを受け、再送前のJOINで直前は版0、直後は版1を確認した。同一操作IDでCOMMITを2回再送して版1を維持。続く8確定と並行したJOINはそれぞれ22回・20回。各試験で版1〜9を観測し、4表の新旧混在と逆行は0件。

## dbt・自動更新・Superset

[dbt試験](../../scripts/stage3l_mart.py)と[BI試験](../../scripts/stage3l_bi.py)で、1,000万件のうち50万件を更新。dbtの期間別・商品別集計とNativeのカテゴリ別集計は同じ原本から独立のStreamで更新。両方とも未消費0件。dbtは1.353秒、全再構築0.715秒、全件一致。Supersetの2利用者がキャッシュを強制更新して各28回参照し、10カテゴリの結果は更新前か更新後の期待値に一致。両者とも最終的に新版を確認し、要求時間の最大は各78ms。

独立レビューを受け、dbt MERGEのDB-API要求とTaskの書込み開始・終了を照合した。共通区間は約375msで、両利用者のチャート要求がそれぞれ4回・3回重なった。エンジン内部の並列度は未測定。静的再レビューで4件の解消を確認した。

## 再現

3L-02と同じrelease設定でNode Edgeも再ビルドする。BI試験にはSuperset導入済みの別Pythonを指定する。

```bash
LH_DELTA_COST=1 bash scripts/stage3f-native.sh --isolated --3l-mart
bash scripts/stage3f-native.sh --isolated --3l-native
bash scripts/stage3f-native.sh --isolated --3l-publish before
bash scripts/stage3f-native.sh --isolated --3l-publish after
LH_BI_PYTHON=/path/to/bi-env/bin/python bash scripts/stage3f-native.sh --isolated --3l-live
```

回帰はSQL 440式一致、Rust単体255件・DML 24件・Stream 8件合格、既定除外4件。EdgeはDynamic Table・トランザクション・Task計26件合格。型検査・Clippy・Rust書式・3LスクリプトのRuff・計画照合器も確認。
