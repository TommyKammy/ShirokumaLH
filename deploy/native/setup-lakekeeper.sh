#!/bin/sh
# Lakekeeperを初期化し、ウェアハウス `shirokuma` を作る。すでにあれば何もしない。
set -eu
BASE=http://lakekeeper:8181
curl -sf -X POST "$BASE/management/v1/bootstrap" -H 'Content-Type: application/json' \
  -d '{"accept-terms-of-use": true}' || echo "bootstrap: already done"
if curl -sf "$BASE/management/v1/warehouse" | grep -q '"name":"shirokuma"'; then
  echo "warehouse: exists"
  exit 0
fi
curl -sf -X POST "$BASE/management/v1/warehouse" -H 'Content-Type: application/json' -d '{
  "warehouse-name": "shirokuma",
  "storage-profile": {
    "type": "s3",
    "bucket": "warehouse",
    "region": "us-east-1",
    "endpoint": "http://seaweedfs:8333",
    "path-style-access": true,
    "flavor": "s3-compat",
    "sts-enabled": false
  },
  "storage-credential": {
    "type": "s3",
    "credential-type": "access-key",
    "aws-access-key-id": "shirokuma-dev",
    "aws-secret-access-key": "shirokuma-dev-secret"
  }
}'
echo
echo "warehouse: created"
