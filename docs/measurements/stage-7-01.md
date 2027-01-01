# 7-01　型と日時の整合性

preview.3 公開後の開発ブランチで、ローカルの単一Nativeを対象にした。[仕様追補](../spec/snowflake-native.md)と[追加試験](../../scripts/stage7_types.py)を参照。

## 観測と是正

- LEFT JOINで結合先のIDがNOT NULLの場合、結果とCTASがNULL許容でもDESC VIEWだけがNを返した。結合の左右とカンマ区切りのFROM項目を区別してNULL許容属性を更新した。直接列、INNER、LEFT、RIGHT、FULL OUTERの5形で行の値、Arrow、DB-APIの属性、DESC VIEWとDESC TABLEを照合した。任意の式や全てのUSING・NATURALの列併合を保証する試験ではない。
- 動的ROUNDは固定小数の整数表現で余りを比較し、丸めた後の桁を検査する。例として125.00を−1桁で丸めるとHALF_TO_EVENでは120.00、既定では130.00。符号、38桁精度、2の53乗を超える値、NULLと空結果を検査。動的桁の−38、38を受け付け、−39、39は拒否する。より広い桁指定への対応は残る。
- America/New_Yorkの2024年11月3日01時30分は指定なしならUTC−04:00、明示のUTC−05:00なら1時間後の瞬間になる。文字列とNTZからの変換で先の瞬間を選択する。3月10日02時30分は存在しないため通常変換で拒否、TRY変換でNULL。旧試験の秋のエラー期待を[段階5の規則](stage-5-02.md)に合わせた。
- LTZのCTASは論理型とタイムゾーン付きマイクロ秒型の両方を確認して受け入れる。タイムゾーン情報だけでLTZを推定しない。VIEWとCTASを経た実データで夏時間の2つの瞬間、欠落時刻、不正文字列、NULLを確認した。

## 再現

releaseサーバー、WASM、Node Edgeをビルドし、Pythonクライアント、dbtアダプター、SQLAlchemy、BIクライアントを導入した環境で、LH_RELEASE=1、SHIROKUMA_SESSION_TX=1、QUICKSTART_LOCKED=1を指定する。[6-06の起動例](stage-6-06.md)を参照。

- scripts/stage3f-native.sh --isolated --5-sql は第24次に続けて上記の3試験と既存のdbt・SQLAlchemy経路を検査する。
- --type-contract はdbt-duckdbも追加し、既存の型、日時、Iceberg保存の回帰を検査する。
- --compat78、--4-sql gap、--6-sql は既存の他のラウンドに使用する。第20〜22次の重複実行は件数に加えない。

## 判定

単一Nativeで今回の対象範囲を合格とした。Rustはエンジン275件とSQL 24件が合格、速度試験1件は既定除外。Pythonクライアント118件、dbt・DB-API型契約、SQLAlchemy、Clippy、Ruffが合格した。既存SQLは518＋32＋90＋21の661式を再測定。第1〜22次の保存結果は6-06と比較し、UUID_STRING、GETDATE、SYSDATE以外に差分なし。Snowflake実機比較や全方言の互換率を示す数字ではない。

独立レビューはAntigravity（Gemini 4 Neon xHigh）による静的確認。初回の4件を採用し、整数以外の動的桁の型推論、NULL列を桁指定に使う場合、実行時の桁の照合、境界・結合・日時の試験を是正した。LTZのCTASとTRY変換を含む再レビューはAPPROVE。実行試験はCodexが担当した。

00a正式採取は保留、段階3Eは凍結継続。
