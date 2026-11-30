#!/usr/bin/env bash
# TPC-Hの参照の結果を作る（段階0の計画06c）。ShirokumaLHとは別のエンジン（DuckDB）で、同じParquetに
# 同じクエリ（tools/tpch/queries）を流し、<dir>/answers/qNN.csv に書く。
#
#   tpchgen-cli parquet -s 1 -o target/tpch/sf1
#   tools/tpch/reference.sh target/tpch/sf1
set -euo pipefail
DIR="$(cd "$1" && pwd)"
Q="$(cd "$(dirname "$0")/queries" && pwd)"
mkdir -p "$DIR/answers"
for f in "$Q"/q*.sql; do
  n="$(basename "$f" .sql)"
  {
    for t in region nation supplier customer part partsupp orders lineitem; do
      echo "CREATE VIEW $t AS SELECT * FROM read_parquet('$DIR/$t.parquet');"
    done
    echo "COPY ($(sed -e 's/;[[:space:]]*$//' "$f")) TO '$DIR/answers/$n.csv' (HEADER false);"
  } | duckdb -no-agent >/dev/null
done
echo "reference answers written to $DIR/answers"
