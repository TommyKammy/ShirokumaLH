# 3I-02 スキーマ変更と履歴参照

2026-12-30、実装 55bc0fb。個人開発向けのローカル検証を完了。3Fの正式採取・3Eの実環境検証は行っていない。

## 履歴の読み方

[Snowflake AT / BEFORE](https://docs.snowflake.com/en/sql-reference/constructs/at-before) に合わせ、管理表の過去照会は現在の公開定義で過去の行を読む。改名後は新しい名前で値を参照できる。削除して同名の列を作り直した場合、旧列の値は新列に現れない。追加列は過去行でNULLになり、DEFAULT補完は未対応。現行マスクを列IDで追跡し、過去に存在しないポリシー入力は拒否する。

[CLONE](https://docs.snowflake.com/en/sql-reference/sql/create-clone) は当時の定義で復元するローカル仕様。時刻指定ではデータ更新のない改名も反映する。DMLのBEFOREでは行を親版、定義をそのDMLから取る。精度拡大後に同じ過去データを読むと、SQLではNUMBER(38,2)、拡大前の複製ではNUMBER(12,2)となる。

小規模の合成表で空表、列名の異型再利用、精度縮小の拒否、COMPACT前後の行と列、原表と複製の独立更新を照合。独立レビューで、現在のNOT NULL制約により過去のNULL行がフィルターから消える問題を再現・修正し、IS NULLとIS NOT NULLの両方を確認した。長時間の読取りを伴うGCの検証は次の3I-03で扱う。

## 第十三次SQL Gap

追加16式のうち修正前は6式一致、修正後は16式一致。既存254式を含め270式がローカル期待値と一致した。Snowflake実機との比較は行っていない。

[互換仕様](../spec/snowflake-compat.md) のBITAND、BITOR、BITXOR、BITNOTは数値の結果がBIGINTからNUMBER(38,0)に変わる。Python利用者はintを仮定せずDecimalを扱う必要がある。Arrowはdecimal128(38,0)。BINARY入力は未対応で、ビット集計は従来の整数範囲。レビュー後に不正な文字列と桁あふれを区別し、極端な指数のゼロ値、UNIFORMやREGEXP_SUBSTRへの整数引渡しを追加検証。最終静的レビューでは再指摘なし。

## 再現

Nativeエンジン・Edgeをビルドし、Dockerとdbt入りのPython環境を用意する。LH_DBT_PYTHONにそのPythonのパスを設定する。

```sh
bash scripts/stage3f-native.sh --isolated --3i-history
bash scripts/stage3f-native.sh --isolated --compat78 "$(mktemp -d)/gap.json"
bash scripts/stage3f-native.sh --isolated --type-contract
```

RustのSQL 203件、エンジン247件（別途1件ignore）、数値26件、CLONE 9件、複製台帳13件、Stream 8件が合格。Node Edge契約は初回の共用エンジン構成で2件失敗し、標準のウェアハウス別プロセスとCIの制限値で5件合格。共用構成での同等性は未確認。
