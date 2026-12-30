# 3N-04　小口INSERTと単一dbt MERGEの再開

[3N-03](stage-3n-03.md)の隔離Nativeで合成イベントを使用。00a正式採取は承認待ち、段階3Eは凍結。ローカル実験のための任意機能。既存の自動コミット単位は変更していない。

## 再現

3N-03と同じビルド、環境変数、dbt用Pythonを使用する。TLCとBIは不要。

```sh
for mode in before after; do
  bash scripts/stage3f-native.sh --isolated --3n-batch "$mode" || exit 1
  bash scripts/stage3f-native.sh --isolated --3n-resume "$mode" || exit 1
done
PYTHONPATH=clients/python:clients/dbt python3 -B -m pytest -q clients/python/tests clients/dbt/tests
PYTHONPATH=scripts python3 -B -m unittest test_stage3n_fault
```

## 判定

クライアント・SQLエンジン・Node Edgeをカタログ確定前と確定直後に強制停止。カタログ、ローカルSQLite、ストアは維持。

- [Python](../../clients/python/README.md) は32件の送信中に停止。再開時に上限を8件へ変更しても元の32件で再送。確定前だけ操作IDが変わった。入力を先頭から再配信し、末尾1件をflush。両試行とも表とStreamの全65件が入力に一致。
- [dbt](../../clients/dbt/README.md) は同じジョブキーで再起動。照合前の（金額、未消費件数）は確定前停止で（10、1）、確定後停止で（12、1）。初回の確定後試験で（12、0）を期待した検査は失敗。カタログへの反映とStream消費の確定の間に観測可能なずれがある。再送前の件数を記録し、再送後は（12、0）を必須とした。追加後に旧ジョブを再実行すると（12、1）、新ジョブで（15、0）。復旧前の外部消費者に対する原子性は未解決。dbt強制終了時はPythonのセマフォ回収警告を引き続き観測。

## SQLite保存を含む64件の書込み

|1回の行数|確定回数|確定前試験後 秒|確定後試験後 秒|
|---:|---:|---:|---:|
|1|64|1.8463|1.9719|
|8|8|0.2348|0.2121|
|32|2|0.0717|0.0739|

各条件1回ずつ。各行のaddから最後のflushまで。表・キューの初期化と結果照合は除外。全64行を照合。待ち上限60秒で連続投入し、件数で送信。低頻度時の遅延保証や長時間のディスク使用量は未評価。別の隔離試験と一部並行。再開試験後に既存トランザクションでの登録を保存前に拒否する検査を追加し、単体試験で確認。

Python・dbt 109件と障害注入1件（6条件）が通過。次は再送前のStream消費制御と、低頻度の待ち時間・長時間の台帳増加を優先する。
